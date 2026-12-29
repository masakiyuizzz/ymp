//! Unix socket server, single-instance lock, client registry and lifecycle
//! coordination for one session (docs/ymp.md sections 3.1-3.2).

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{Config, Paths};
use super::actor::{ActorMsg, SessionActor};
use super::backend::{BackendEventTx, SessionBackend};
use super::client::SessionClient;
use super::fsutil::ensure_private_dir;
use super::protocol::*;

/// Options for starting one session server.
pub struct ServerOptions {
    pub paths: Paths,
    pub session: String,
    pub config: Config,
    pub backend: Arc<dyn SessionBackend>,
    /// false corresponds to --no-restore: do not load the snapshot.
    pub restore: bool,
    /// Browsing library roots for a new session (persisted in snapshots).
    pub library_roots: Vec<PathBuf>,
    /// Test-only offline fake online worker factory (never set in production).
    #[cfg(test)]
    pub(crate) online_fake: Option<super::online::FakeOnlineFactory>,
}

impl ServerOptions {
    /// Options with the placeholder backend and restore enabled.
    pub fn new(paths: Paths, session: impl Into<String>, config: Config) -> Self {
        Self {
            paths,
            session: session.into(),
            config,
            backend: Arc::new(super::backend::PlaceholderBackend),
            restore: true,
            library_roots: Vec::new(),
            #[cfg(test)]
            online_fake: None,
        }
    }

    /// Inject the audio/library backend (T3/T5 integration or tests).
    pub fn with_backend(mut self, backend: Arc<dyn SessionBackend>) -> Self {
        self.backend = backend;
        self
    }

    pub fn with_restore(mut self, restore: bool) -> Self {
        self.restore = restore;
        self
    }

    pub fn with_library_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.library_roots = roots;
        self
    }

    /// Test hook: inject an offline fake online worker factory.
    #[cfg(test)]
    pub(crate) fn with_fake_online(mut self, factory: super::online::FakeOnlineFactory) -> Self {
        self.online_fake = Some(factory);
        self
    }
}

/// Errors from starting a server.
#[derive(Debug)]
pub enum ServerError {
    InvalidSessionName(String),
    AlreadyRunning { session: String },
    Io { context: String, source: io::Error },
}

impl ServerError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSessionName(message) => f.write_str(message),
            Self::AlreadyRunning { session } => {
                write!(f, "session {session:?} is already running")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for ServerError {}

/// Result of delivering an OS signal to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalOutcome {
    ShutdownRequested,
    Ignored,
    Unknown,
}

// ---------------------------------------------------------------------------
// Shared lifecycle state
// ---------------------------------------------------------------------------

pub(crate) struct SharedState {
    pub(crate) stop_accept: bool,
    pub(crate) actor_done: bool,
    pub(crate) stopped: bool,
    pub(crate) exit_reason: Option<ShutdownReason>,
    pub(crate) status: Option<StatusSnapshot>,
    pub(crate) notices: Vec<Notice>,
}

pub(crate) struct ServerShared {
    pub(crate) session: String,
    pub(crate) paths: Paths,
    pub(crate) socket_path: PathBuf,
    state: Mutex<SharedState>,
    cv: Condvar,
}

impl ServerShared {
    fn new(
        session: String,
        paths: Paths,
        socket_path: PathBuf,
        notices: Vec<Notice>,
    ) -> Arc<Self> {
        Arc::new(Self {
            session,
            paths,
            socket_path,
            state: Mutex::new(SharedState {
                stop_accept: false,
                actor_done: false,
                stopped: false,
                exit_reason: None,
                status: None,
                notices,
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn set_exit_reason(&self, reason: ShutdownReason) {
        let mut guard = self.lock();
        if guard.exit_reason.is_none() {
            guard.exit_reason = Some(reason);
        }
    }

    pub(crate) fn set_status(&self, status: StatusSnapshot) {
        self.lock().status = Some(status);
    }

    pub(crate) fn status(&self) -> Option<StatusSnapshot> {
        self.lock().status.clone()
    }

    pub(crate) fn notices(&self) -> Vec<Notice> {
        self.lock().notices.clone()
    }

    pub(crate) fn is_stop_accept(&self) -> bool {
        self.lock().stop_accept
    }

    pub(crate) fn is_actor_done(&self) -> bool {
        self.lock().actor_done
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    pub(crate) fn exit_reason(&self) -> Option<ShutdownReason> {
        self.lock().exit_reason
    }

    /// Wake the accept loop's poll() with a throw-away connection.
    pub(crate) fn wake_accept(&self) {
        let _ = UnixStream::connect(&self.socket_path);
    }

    /// Called by the actor thread as its very last step.
    pub(crate) fn mark_actor_done(&self) {
        let mut guard = self.lock();
        guard.actor_done = true;
        guard.stop_accept = true;
        self.cv.notify_all();
        drop(guard);
        self.wake_accept();
    }

    /// Force the accept loop to stop even if the actor is unresponsive.
    pub(crate) fn request_stop_accept(&self) {
        let mut guard = self.lock();
        guard.stop_accept = true;
        self.cv.notify_all();
        drop(guard);
        self.wake_accept();
    }

    /// Called by the accept thread after unlinking socket and lock.
    pub(crate) fn mark_stopped(&self) {
        let mut guard = self.lock();
        guard.stopped = true;
        guard.stop_accept = true;
        guard.actor_done = true;
        self.cv.notify_all();
    }

    pub(crate) fn wait_stopped(&self, timeout: Option<Duration>) -> bool {
        let mut guard = self.lock();
        if guard.stopped {
            return true;
        }
        match timeout {
            None => {
                while !guard.stopped {
                    guard = self.cv.wait(guard).unwrap_or_else(|p| p.into_inner());
                }
                true
            }
            Some(limit) => {
                let deadline = Instant::now() + limit;
                loop {
                    if guard.stopped {
                        return true;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return guard.stopped;
                    }
                    let (next, _) = self
                        .cv
                        .wait_timeout(guard, deadline - now)
                        .unwrap_or_else(|p| p.into_inner());
                    guard = next;
                }
            }
        }
    }
}

/// Cloneable handle for triggering or observing session shutdown from other
/// threads (used by signal handlers, embedded callers and tests).
#[derive(Clone)]
pub struct ShutdownHandle {
    shared: Arc<ServerShared>,
    msg_tx: Sender<ActorMsg>,
}

impl ShutdownHandle {
    /// Ask the actor to save state, broadcast Shutdown and exit.
    pub fn request_shutdown(&self, reason: ShutdownReason) {
        if self.shared.is_stopped() {
            return;
        }
        if self.shared.is_actor_done() {
            self.shared.request_stop_accept();
            return;
        }
        if self.msg_tx.send(ActorMsg::Shutdown { reason }).is_err() {
            self.shared.request_stop_accept();
        }
    }

    /// Signal policy (docs/ymp.md section 3.1):
    /// SIGTERM saves and exits gracefully; SIGINT and SIGHUP are ignored so
    /// closing the terminal never stops the daemon.
    pub fn handle_signal(&self, signal: i32) -> SignalOutcome {
        match signal {
            libc::SIGTERM => {
                self.request_shutdown(ShutdownReason::Signal);
                SignalOutcome::ShutdownRequested
            }
            libc::SIGINT => SignalOutcome::Ignored,
            libc::SIGHUP => SignalOutcome::Ignored,
            _ => SignalOutcome::Unknown,
        }
    }

    pub fn wait_stopped(&self, timeout: Option<Duration>) -> bool {
        self.shared.wait_stopped(timeout)
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.is_stopped()
    }

    pub fn exit_reason(&self) -> Option<ShutdownReason> {
        self.shared.exit_reason()
    }

    pub fn status(&self) -> Option<StatusSnapshot> {
        self.shared.status()
    }
}

// ---------------------------------------------------------------------------
// SessionServer
// ---------------------------------------------------------------------------

/// Running session server. Dropping it stops the session gracefully.
pub struct SessionServer {
    shared: Arc<ServerShared>,
    shutdown: ShutdownHandle,
    accept_thread: Option<JoinHandle<()>>,
    actor_thread: Option<JoinHandle<()>>,
    session: String,
    socket_path: PathBuf,
    lock_path: PathBuf,
    pid: u32,
    event_tx: BackendEventTx,
    startup_notices: Vec<Notice>,
}

impl SessionServer {
    /// Acquire the single-instance lock, clean a stale socket, bind the Unix
    /// socket (0600 in a 0700 run dir), restore the snapshot and start the
    /// actor + accept threads.
    pub fn start(options: ServerOptions) -> Result<SessionServer, ServerError> {
        validate_session_name(&options.session).map_err(ServerError::InvalidSessionName)?;
        let session = options.session.clone();
        let paths = options.paths.clone();
        let socket_path = paths.session_socket(&session);
        let lock_path = paths.session_lock(&session);

        ensure_private_dir(paths.state_dir())
            .map_err(|e| ServerError::io(format!("create {}", paths.state_dir().display()), e))?;
        ensure_private_dir(&paths.sessions_dir())
            .map_err(|e| ServerError::io(format!("create {}", paths.sessions_dir().display()), e))?;
        ensure_private_dir(&paths.run_dir())
            .map_err(|e| ServerError::io(format!("create {}", paths.run_dir().display()), e))?;
        if let Some(parent) = socket_path.parent() {
            ensure_private_dir(parent)
                .map_err(|e| ServerError::io(format!("create {}", parent.display()), e))?;
            // Long-path fallback lives under /tmp/ym-<uid>/ymp; keep the
            // per-user parent directory private as well.
            if parent != paths.run_dir() {
                if let Some(grand) = parent.parent() {
                    if grand.parent() == Some(Path::new("/tmp")) {
                        ensure_private_dir(grand).map_err(|e| {
                            ServerError::io(format!("create {}", grand.display()), e)
                        })?;
                    }
                }
            }
        }

        let lock_file = acquire_lock(&lock_path, &session)?;

        let prepared = (|| -> Result<
            (
                UnixListener,
                Arc<ServerShared>,
                Receiver<ActorMsg>,
                Sender<ActorMsg>,
                BackendEventTx,
                SessionActor,
            ),
            ServerError,
        > {
            // Stale socket cleanup: only when nothing is listening on it.
            if socket_path.exists() {
                match UnixStream::connect(&socket_path) {
                    Ok(_) => {
                        return Err(ServerError::AlreadyRunning {
                            session: session.clone(),
                        })
                    }
                    Err(_) => {
                        let _ = fs::remove_file(&socket_path);
                    }
                }
            }
            let listener = UnixListener::bind(&socket_path)
                .map_err(|e| ServerError::io(format!("bind {}", socket_path.display()), e))?;
            if let Err(e) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&socket_path);
                return Err(ServerError::io(
                    format!("chmod {}", socket_path.display()),
                    e,
                ));
            }
            if let Err(e) = listener.set_nonblocking(true) {
                let _ = fs::remove_file(&socket_path);
                return Err(ServerError::io("set listener nonblocking", e));
            }
            let actor = SessionActor::new(&options);
            let startup_notices = actor.startup_notices();
            let shared = ServerShared::new(
                session.clone(),
                paths.clone(),
                socket_path.clone(),
                startup_notices,
            );
            let (msg_tx, msg_rx) = mpsc::channel::<ActorMsg>();
            let event_tx = BackendEventTx::new(msg_tx.clone());
            Ok((listener, shared, msg_rx, msg_tx, event_tx, actor))
        })();

        let (listener, shared, msg_rx, msg_tx, event_tx, actor) = match prepared {
            Ok(value) => value,
            Err(error) => {
                let _ = fs::remove_file(&lock_path);
                drop(lock_file);
                return Err(error);
            }
        };

        let actor_shared = shared.clone();
        let actor_thread = match thread::Builder::new()
            .name(format!("ymp-actor-{session}"))
            .spawn(move || {
                actor.run(msg_rx, actor_shared);
            }) {
            Ok(handle) => handle,
            Err(e) => {
                let _ = fs::remove_file(&socket_path);
                let _ = fs::remove_file(&lock_path);
                drop(lock_file);
                return Err(ServerError::io("spawn actor thread", e));
            }
        };

        options.backend.start(event_tx.clone());

        let accept_shared = shared.clone();
        let accept_msg_tx = msg_tx.clone();
        let accept_socket = socket_path.clone();
        let accept_lock_path = lock_path.clone();
        let accept_session = session.clone();
        let accept_app = APP_VERSION.to_string();
        let accept_result = thread::Builder::new()
            .name(format!("ymp-accept-{session}"))
            .spawn(move || {
                accept_loop(
                    listener,
                    accept_shared,
                    accept_msg_tx,
                    lock_path,
                    lock_file,
                    socket_path,
                    session,
                    accept_app,
                );
            });
        let accept_thread = match accept_result {
            Ok(handle) => handle,
            Err(e) => {
                let _ = msg_tx.send(ActorMsg::Shutdown {
                    reason: ShutdownReason::StopRequested,
                });
                let _ = actor_thread.join();
                let _ = fs::remove_file(&accept_socket);
                let _ = fs::remove_file(&accept_lock_path);
                return Err(ServerError::io("spawn accept thread", e));
            }
        };

        let startup_notices = shared.notices();
        let pid = std::process::id();
        let shutdown = ShutdownHandle {
            shared: shared.clone(),
            msg_tx: msg_tx.clone(),
        };
        // Keep the session name used by the diagnostics methods.
        let session_name = accept_session;
        Ok(SessionServer {
            shared,
            shutdown,
            accept_thread: Some(accept_thread),
            actor_thread: Some(actor_thread),
            session: session_name,
            socket_path: accept_socket,
            lock_path: accept_lock_path,
            pid,
            event_tx,
            startup_notices,
        })
    }

    pub fn session_name(&self) -> &str {
        &self.session
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Sender for synthetic backend events (useful for tests and for adapters
    /// around the audio engine).
    pub fn backend_events(&self) -> BackendEventTx {
        self.event_tx.clone()
    }

    /// Startup notices produced while restoring the snapshot.
    pub fn startup_notices(&self) -> &[Notice] {
        &self.startup_notices
    }

    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    pub fn exit_reason(&self) -> Option<ShutdownReason> {
        self.shared.exit_reason()
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.is_stopped()
    }

    pub fn status(&self) -> Option<StatusSnapshot> {
        self.shared.status()
    }

    pub fn wait_stopped(&self, timeout: Option<Duration>) -> bool {
        self.shared.wait_stopped(timeout)
    }

    pub fn request_shutdown(&self, reason: ShutdownReason) {
        self.shutdown.request_shutdown(reason);
    }

    pub fn handle_signal(&self, signal: i32) -> SignalOutcome {
        self.shutdown.handle_signal(signal)
    }

    /// Graceful stop: asks the actor to save + broadcast Shutdown, waits for
    /// the accept loop to unlink socket and lock, then joins both threads.
    /// Idempotent.
    pub fn stop(&mut self) {
        if !self.shared.is_stopped() {
            self.shutdown.request_shutdown(ShutdownReason::StopRequested);
            if !self.shared.wait_stopped(Some(Duration::from_secs(5))) {
                self.shared.request_stop_accept();
                let _ = self.shared.wait_stopped(Some(Duration::from_secs(2)));
            }
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.actor_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SessionServer {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Locking, accept loop, per-connection handling
// ---------------------------------------------------------------------------

fn acquire_lock(lock_path: &Path, session: &str) -> Result<File, ServerError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(lock_path)
        .map_err(|e| ServerError::io(format!("open lock {}", lock_path.display()), e))?;
    let _ = fs::set_permissions(lock_path, fs::Permissions::from_mode(0o600));
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        let would_block = err.raw_os_error() == Some(libc::EWOULDBLOCK)
            || err.raw_os_error() == Some(libc::EAGAIN);
        if would_block {
            return Err(ServerError::AlreadyRunning {
                session: session.to_string(),
            });
        }
        return Err(ServerError::io(
            format!("flock {}", lock_path.display()),
            err,
        ));
    }
    let mut writer: &File = &file;
    let _ = writer.set_len(0);
    let _ = writeln!(writer, "{}", std::process::id());
    Ok(file)
}

#[allow(clippy::too_many_arguments)]
fn accept_loop(
    listener: UnixListener,
    shared: Arc<ServerShared>,
    msg_tx: Sender<ActorMsg>,
    lock_path: PathBuf,
    lock_file: File,
    socket_path: PathBuf,
    session: String,
    app_version: String,
) {
    'outer: loop {
        if shared.is_stop_accept() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
        }
        if shared.is_stop_accept() {
            break;
        }
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if shared.is_stop_accept() {
                        drop(stream);
                        break 'outer;
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(handshake_timeout()));
                    let conn_shared = shared.clone();
                    let conn_tx = msg_tx.clone();
                    let conn_session = session.clone();
                    let conn_app = app_version.clone();
                    let _ = thread::Builder::new()
                        .name(format!("ymp-conn-{session}"))
                        .spawn(move || {
                            connection_thread(stream, conn_shared, conn_tx, conn_session, conn_app);
                        });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break 'outer,
            }
        }
    }
    // Cleanup: remove socket and lock files, then release the flock.
    let _ = fs::remove_file(&socket_path);
    let _ = fs::remove_file(&lock_path);
    drop(lock_file);
    drop(listener);
    shared.mark_stopped();
}

/// Read one newline-terminated line, refusing lines over limit bytes.
pub(crate) fn read_line_limited<R: BufRead>(
    reader: &mut R,
    limit: usize,
) -> io::Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let take = match newline {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        if buf.len() + take > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message exceeds maximum size",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub(crate) fn encode_line(message: &ServerMessage) -> String {
    let mut line = serde_json::to_string(message).unwrap_or_else(|_| {
        "{\"type\":\"event\",\"v\":2,\"event\":\"notice\",\"kind\":\"error\",\"message\":\"encoding failure\"}"
            .to_string()
    });
    line.push('\n');
    line
}

pub(crate) fn send_message<T: serde::Serialize>(
    stream: &mut UnixStream,
    message: &T,
) -> io::Result<()> {
    let mut line = serde_json::to_string(message)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    stream.write_all(line.as_bytes())
}

fn writer_loop(mut stream: UnixStream, rx: Receiver<String>) {
    while let Ok(line) = rx.recv() {
        if stream.write_all(line.as_bytes()).is_err() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn connection_thread(
    stream: UnixStream,
    shared: Arc<ServerShared>,
    msg_tx: Sender<ActorMsg>,
    session: String,
    app_version: String,
) {
    let mut write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);

    // ---- handshake ------------------------------------------------------
    let first = match read_line_limited(&mut reader, MAX_MESSAGE_BYTES) {
        Ok(Some(line)) => line,
        _ => return,
    };
    let hello = match serde_json::from_str::<ClientMessage>(&first) {
        Ok(ClientMessage::Hello(hello)) => hello,
        Ok(_) => {
            let reply = ServerMessage::hello_error(
                ErrorCode::ProtocolError,
                "expected hello as the first message",
                &app_version,
            );
            let _ = send_message(&mut write_stream, &reply);
            return;
        }
        Err(e) => {
            let reply = ServerMessage::hello_error(
                ErrorCode::ProtocolError,
                format!("invalid handshake message: {e}"),
                &app_version,
            );
            let _ = send_message(&mut write_stream, &reply);
            return;
        }
    };
    if hello.v != PROTOCOL_VERSION || hello.protocol != PROTOCOL_VERSION {
        let message = format!(
            "protocol mismatch: client requested protocol {} (v {}), server speaks protocol {} (ymp {}); refusing connection, running session left untouched",
            hello.protocol, hello.v, PROTOCOL_VERSION, app_version
        );
        let reply =
            ServerMessage::hello_error(ErrorCode::ProtocolMismatch, message, &app_version);
        let _ = send_message(&mut write_stream, &reply);
        let _ = write_stream.shutdown(std::net::Shutdown::Write);
        return;
    }

    let shutdown_stream = match reader.get_ref().try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let (tx, rx) = mpsc::channel::<String>();
    if thread::Builder::new()
        .name(format!("ymp-writer-{session}"))
        .spawn(move || writer_loop(write_stream, rx))
        .is_err()
    {
        return;
    }

    let (reply_tx, reply_rx) = mpsc::sync_channel::<Option<u64>>(1);
    let attach = ActorMsg::Attach {
        role: hello.role,
        tx: tx.clone(),
        stream: shutdown_stream,
        reply: reply_tx,
    };
    if msg_tx.send(attach).is_err() {
        return;
    }
    let client_id = match reply_rx.recv_timeout(handshake_timeout()) {
        Ok(Some(id)) => id,
        _ => return,
    };
    let _ = reader.get_ref().set_read_timeout(None);

    // ---- requests -------------------------------------------------------
    loop {
        match read_line_limited(&mut reader, MAX_MESSAGE_BYTES) {
            Ok(Some(line)) => {
                let message = match serde_json::from_str::<ClientMessage>(&line) {
                    Ok(message) => message,
                    Err(e) => {
                        let response = SessionResponse::error(
                            None,
                            RpcError::new(ErrorCode::ProtocolError, format!("invalid request: {e}")),
                        );
                        let _ = tx.send(encode_line(&ServerMessage::Response(response)));
                        continue;
                    }
                };
                match message {
                    ClientMessage::Hello(_) => {
                        let response = SessionResponse::error(
                            None,
                            RpcError::new(ErrorCode::ProtocolError, "duplicate hello"),
                        );
                        let _ = tx.send(encode_line(&ServerMessage::Response(response)));
                    }
                    ClientMessage::Request(request) => {
                        if request.v != PROTOCOL_VERSION {
                            let response = SessionResponse::error(
                                request.id,
                                RpcError::new(
                                    ErrorCode::ProtocolMismatch,
                                    format!(
                                        "protocol mismatch: request v {} != server protocol {}",
                                        request.v, PROTOCOL_VERSION
                                    ),
                                ),
                            );
                            let _ = tx.send(encode_line(&ServerMessage::Response(response)));
                            continue;
                        }
                        match &request.command {
                            RpcCommand::Sessions { .. } => {
                                let sessions = list_sessions(&shared.paths);
                                let response = SessionResponse::ok(
                                    request.id,
                                    RpcResult::Sessions { sessions },
                                );
                                let _ = tx.send(encode_line(&ServerMessage::Response(response)));
                                continue;
                            }
                            RpcCommand::Quit { all: true } => {
                                quit_other_sessions(&shared.paths, &shared.socket_path);
                                let forwarded = SessionRequest {
                                    v: request.v,
                                    id: request.id,
                                    command: RpcCommand::Quit { all: false },
                                };
                                if msg_tx
                                    .send(ActorMsg::Request {
                                        client_id,
                                        request: forwarded,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        if msg_tx
                            .send(ActorMsg::Request { client_id, request })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let _ = msg_tx.send(ActorMsg::Detach { client_id });
}

// ---------------------------------------------------------------------------
// Session discovery helpers
// ---------------------------------------------------------------------------

fn fallback_socket_dir() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/ym-{uid}/ymp"))
}

fn scan_socket_files(paths: &Paths) -> Vec<PathBuf> {
    let mut dirs = vec![paths.run_dir()];
    let fallback = fallback_socket_dir();
    if fallback != paths.run_dir() {
        dirs.push(fallback);
    }
    let mut sockets = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_socket = entry
                .file_type()
                .map(|t| t.is_socket())
                .unwrap_or(false);
            let is_sock_name = path.extension().and_then(|e| e.to_str()) == Some("sock");
            if is_socket || (is_sock_name && path.exists()) {
                sockets.push(path);
            }
        }
    }
    sockets.sort();
    sockets.dedup();
    sockets
}

/// Probe every running session socket and return their status summaries
/// (name, pid, state, now, position_ms, queue_len, ui_clients), sorted by
/// name. Stale sockets are skipped silently.
pub fn list_sessions(paths: &Paths) -> Vec<SessionInfo> {
    let mut sessions = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for socket in scan_socket_files(paths) {
        let Some(name) = socket
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            continue;
        };
        if validate_session_name(&name).is_err() || !seen.insert(name.clone()) {
            continue;
        }
        let Ok(mut client) = SessionClient::connect_to_socket(
            &socket,
            &name,
            ClientRole::Ctl,
            Duration::from_millis(500),
        ) else {
            continue;
        };
        let session_name = client.hello().session.clone();
        if let Ok(RpcResult::Status(status)) = client.request_timeout(
            RpcCommand::Status { json: true },
            Duration::from_millis(800),
        ) {
            sessions.push(SessionInfo::from_status(&session_name, &status));
        }
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    sessions
}

fn quit_other_sessions(paths: &Paths, own_socket: &Path) {
    for socket in scan_socket_files(paths) {
        if socket == own_socket {
            continue;
        }
        let Some(name) = socket
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            continue;
        };
        let Ok(mut client) = SessionClient::connect_to_socket(
            &socket,
            &name,
            ClientRole::Ctl,
            Duration::from_millis(400),
        ) else {
            continue;
        };
        let _ = client.request_timeout(
            RpcCommand::Quit { all: false },
            Duration::from_millis(800),
        );
    }
}
