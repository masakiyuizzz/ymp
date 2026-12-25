//! Client side of the session protocol: connect + handshake, typed requests
//! and an event subscription queue (docs/ymp.md section 3.1-3.2).
//!
//! A background reader thread feeds an mpsc channel; events that arrive while
//! a request is waiting are buffered so callers never lose broadcast updates.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::Paths;
use super::protocol::*;
use super::server::{read_line_limited, send_message};

/// Client-side failures. exit_code() maps them to CLI exit codes:
/// 0 success, 1 runtime/protocol, 2 usage (RPC invalid_argument), 3 no session.
#[derive(Debug)]
pub enum ClientError {
    /// Socket missing or connection refused: no running session (exit 3).
    NoSession { session: String, socket: PathBuf },
    /// Handshake rejected because the server speaks another protocol (exit 1).
    ProtocolMismatch {
        client: u32,
        server: u32,
        server_version: Option<String>,
        message: String,
    },
    Protocol(String),
    Io(io::Error),
    Timeout(Duration),
    Disconnected { session: String, reason: String },
    /// Server returned ok=false (exit code from the RPC error code).
    Rpc(RpcError),
}

impl ClientError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::NoSession { .. } => exit_code::NO_SESSION,
            Self::Rpc(error) => error.exit_code(),
            _ => exit_code::RUNTIME,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::NoSession { .. } => ErrorCode::NoSession.as_str(),
            Self::ProtocolMismatch { .. } => ErrorCode::ProtocolMismatch.as_str(),
            Self::Protocol(_) => ErrorCode::ProtocolError.as_str(),
            Self::Io(_) | Self::Timeout(_) | Self::Disconnected { .. } => "io",
            Self::Rpc(error) => error.code.as_str(),
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NoSession { session, socket } => format!(
                "no running session {session:?} (socket {}); start ymp to create it",
                socket.display()
            ),
            Self::ProtocolMismatch {
                client,
                server,
                server_version,
                message,
            } => {
                let version = server_version
                    .as_deref()
                    .map(|v| format!(" (ymp {v})"))
                    .unwrap_or_default();
                format!(
                    "protocol mismatch: client protocol {client}, server protocol {server}{version}: {message}"
                )
            }
            Self::Protocol(message) => message.clone(),
            Self::Io(error) => error.to_string(),
            Self::Timeout(duration) => {
                format!("request timed out after {} ms", duration.as_millis())
            }
            Self::Disconnected { session, reason } => {
                format!("session {session:?} connection closed: {reason}")
            }
            Self::Rpc(error) => error.to_string(),
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

enum Incoming {
    Message(ServerMessage),
    Closed(Option<String>),
}

/// Connected and handshaked session client. Drop closes the connection.
pub struct SessionClient {
    session: String,
    writer: UnixStream,
    inbox: Receiver<Incoming>,
    reader_thread: Option<JoinHandle<()>>,
    hello: ServerHello,
    next_id: u64,
    pending: VecDeque<SessionEvent>,
    closed: Option<String>,
}

impl SessionClient {
    /// Connect to the named session with the default handshake timeout.
    pub fn connect(paths: &Paths, session: &str, role: ClientRole) -> Result<Self, ClientError> {
        let socket = paths.session_socket(session);
        Self::connect_to_socket(&socket, session, role, handshake_timeout())
    }

    /// Connect with an explicit handshake timeout (used by launchers and
    /// session discovery to avoid stalling on wedged sockets).
    pub fn connect_timeout(
        paths: &Paths,
        session: &str,
        role: ClientRole,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let socket = paths.session_socket(session);
        Self::connect_to_socket(&socket, session, role, timeout)
    }

    pub fn connect_ui(paths: &Paths, session: &str) -> Result<Self, ClientError> {
        Self::connect(paths, session, ClientRole::Ui)
    }

    pub fn connect_ctl(paths: &Paths, session: &str) -> Result<Self, ClientError> {
        Self::connect(paths, session, ClientRole::Ctl)
    }

    /// Connect directly to a Unix socket path (session discovery scans the
    /// run directory and may know the socket path already).
    pub fn connect_to_socket(
        socket: &Path,
        session: &str,
        role: ClientRole,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ClientError::NoSession {
                session: session.to_string(),
                socket: socket.to_path_buf(),
            },
            _ => ClientError::Io(e),
        })?;
        let mut writer = stream.try_clone().map_err(ClientError::Io)?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(ClientError::Io)?;
        let hello = ClientMessage::Hello(ClientHello {
            v: PROTOCOL_VERSION,
            protocol: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_string(),
            role,
        });
        send_message(&mut writer, &hello).map_err(|e| {
            ClientError::Disconnected {
                session: session.to_string(),
                reason: format!("handshake write failed: {e}"),
            }
        })?;
        let mut reader = BufReader::new(stream);
        let line = match read_line_limited(&mut reader, MAX_MESSAGE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => {
                return Err(ClientError::Protocol(
                    "connection closed during handshake".to_string(),
                ))
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(ClientError::Protocol(format!(
                    "handshake timed out after {} ms",
                    timeout.as_millis()
                )))
            }
            Err(e) => return Err(ClientError::Io(e)),
        };
        let reply: ServerMessage = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("invalid handshake reply: {e}")))?;
        let hello_reply = match reply {
            ServerMessage::HelloOk(hello) => {
                if hello.v != PROTOCOL_VERSION || hello.protocol != PROTOCOL_VERSION {
                    return Err(ClientError::ProtocolMismatch {
                        client: PROTOCOL_VERSION,
                        server: hello.protocol,
                        server_version: Some(hello.app_version.clone()),
                        message: format!(
                            "server speaks protocol {} (v {}); this client speaks protocol {}",
                            hello.protocol, hello.v, PROTOCOL_VERSION
                        ),
                    });
                }
                hello
            }
            ServerMessage::HelloError(error) => {
                if error.error.code == ErrorCode::ProtocolMismatch {
                    return Err(ClientError::ProtocolMismatch {
                        client: PROTOCOL_VERSION,
                        server: error.protocol,
                        server_version: Some(error.app_version),
                        message: error.error.message,
                    });
                }
                return Err(ClientError::Protocol(error.error.message));
            }
            other => {
                return Err(ClientError::Protocol(format!(
                    "unexpected handshake reply: {other:?}"
                )))
            }
        };
        reader
            .get_ref()
            .set_read_timeout(None)
            .map_err(ClientError::Io)?;
        let (inbox_tx, inbox_rx) = mpsc::channel::<Incoming>();
        let reader_session = session.to_string();
        let reader_thread = thread::Builder::new()
            .name(format!("ymp-client-{session}"))
            .spawn(move || client_reader_loop(reader, inbox_tx, reader_session))
            .map_err(ClientError::Io)?;
        Ok(Self {
            session: session.to_string(),
            writer,
            inbox: inbox_rx,
            reader_thread: Some(reader_thread),
            hello: hello_reply,
            next_id: 1,
            pending: VecDeque::new(),
            closed: None,
        })
    }

    /// Handshake acceptance returned by the server (includes initial status).
    pub fn hello(&self) -> &ServerHello {
        &self.hello
    }

    pub fn session_name(&self) -> &str {
        &self.session
    }

    pub fn role(&self) -> ClientRole {
        self.hello.role
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    /// Send a request and wait up to REQUEST_TIMEOUT_SECS for its response.
    pub fn request(&mut self, command: RpcCommand) -> Result<RpcResult, ClientError> {
        self.request_timeout(command, request_timeout())
    }

    /// Send a request with an explicit response timeout.
    pub fn request_timeout(
        &mut self,
        command: RpcCommand,
        timeout: Duration,
    ) -> Result<RpcResult, ClientError> {
        if let Some(reason) = &self.closed {
            return Err(ClientError::Disconnected {
                session: self.session.clone(),
                reason: reason.clone(),
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        let message = ClientMessage::Request(SessionRequest::new(Some(id), command));
        send_message(&mut self.writer, &message).map_err(|e| ClientError::Disconnected {
            session: self.session.clone(),
            reason: format!("write failed: {e}"),
        })?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ClientError::Timeout(timeout));
            }
            match self.inbox.recv_timeout(remaining) {
                Ok(Incoming::Message(ServerMessage::Response(response))) => {
                    if response.id != Some(id) {
                        continue;
                    }
                    if response.v != PROTOCOL_VERSION {
                        return Err(ClientError::ProtocolMismatch {
                            client: PROTOCOL_VERSION,
                            server: response.v,
                            server_version: None,
                            message: "response carries a different protocol version".to_string(),
                        });
                    }
                    if response.ok {
                        return response.result.ok_or_else(|| {
                            ClientError::Protocol(
                                "ok response without a result payload".to_string(),
                            )
                        });
                    }
                    return Err(ClientError::Rpc(response.error.unwrap_or_else(|| {
                        RpcError::new(ErrorCode::Internal, "server error without details")
                    })));
                }
                Ok(Incoming::Message(ServerMessage::Event(event))) => {
                    self.pending.push_back(event);
                }
                Ok(Incoming::Message(_)) => {}
                Ok(Incoming::Closed(reason)) => {
                    let reason = reason.unwrap_or_else(|| "connection closed".to_string());
                    self.closed = Some(reason.clone());
                    return Err(ClientError::Disconnected {
                        session: self.session.clone(),
                        reason,
                    });
                }
                Err(RecvTimeoutError::Timeout) => return Err(ClientError::Timeout(timeout)),
                Err(RecvTimeoutError::Disconnected) => {
                    let reason = "connection closed".to_string();
                    self.closed = Some(reason.clone());
                    return Err(ClientError::Disconnected {
                        session: self.session.clone(),
                        reason,
                    });
                }
            }
        }
    }

    /// Request and expect an Ack result, returning its optional message.
    pub fn request_ack(&mut self, command: RpcCommand) -> Result<Option<String>, ClientError> {
        match self.request(command)? {
            RpcResult::Ack { message } => Ok(message),
            other => Err(ClientError::Protocol(format!(
                "expected ack result, got {other:?}"
            ))),
        }
    }

    /// status --json equivalent: returns the typed StatusSnapshot.
    pub fn status(&mut self) -> Result<StatusSnapshot, ClientError> {
        match self.request(RpcCommand::Status { json: true })? {
            RpcResult::Status(status) => Ok(status),
            other => Err(ClientError::Protocol(format!(
                "expected status result, got {other:?}"
            ))),
        }
    }

    /// queue list equivalent: returns the typed QueueSnapshot.
    pub fn queue_snapshot(&mut self) -> Result<QueueSnapshot, ClientError> {
        match self.request(RpcCommand::Queue {
            action: QueueAction::List,
        })? {
            RpcResult::Queue(queue) => Ok(queue),
            other => Err(ClientError::Protocol(format!(
                "expected queue result, got {other:?}"
            ))),
        }
    }

    /// library equivalent: full browsing-library snapshot (read-only).
    pub fn library(&mut self) -> Result<LibraryView, ClientError> {
        match self.request(RpcCommand::Library)? {
            RpcResult::Library(view) => Ok(view),
            other => Err(ClientError::Protocol(format!(
                "expected library result, got {other:?}"
            ))),
        }
    }

    /// Wait for the next `library_updated` event (scan finished or roots
    /// changed). Ok(None) means the timeout elapsed. Other broadcast events
    /// received while waiting are discarded; callers that also need status
    /// events should drive `next_event` themselves and match
    /// `SessionEventKind::Library`.
    pub fn wait_for_library_update(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<LibraryUpdate>, ClientError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let remaining = match deadline {
                Some(limit) => {
                    let left = limit.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    Some(left)
                }
                None => None,
            };
            match self.next_event(remaining)? {
                Some(event) => {
                    if let SessionEventKind::Library(update) = event.kind {
                        return Ok(Some(update));
                    }
                }
                None => return Ok(None),
            }
        }
    }

    /// Wait for the next broadcast event. Ok(None) means the timeout elapsed;
    /// Err(Disconnected) means the server closed the connection.
    pub fn next_event(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<SessionEvent>, ClientError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            if let Some(reason) = &self.closed {
                return Err(ClientError::Disconnected {
                    session: self.session.clone(),
                    reason: reason.clone(),
                });
            }
            let incoming = match deadline {
                None => match self.inbox.recv() {
                    Ok(incoming) => incoming,
                    Err(_) => {
                        let reason = "connection closed".to_string();
                        self.closed = Some(reason.clone());
                        return Err(ClientError::Disconnected {
                            session: self.session.clone(),
                            reason,
                        });
                    }
                },
                Some(limit) => {
                    let remaining = limit.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        match self.inbox.try_recv() {
                            Ok(incoming) => incoming,
                            Err(TryRecvError::Empty) => return Ok(None),
                            Err(TryRecvError::Disconnected) => {
                                let reason = "connection closed".to_string();
                                self.closed = Some(reason.clone());
                                return Err(ClientError::Disconnected {
                                    session: self.session.clone(),
                                    reason,
                                });
                            }
                        }
                    } else {
                        match self.inbox.recv_timeout(remaining) {
                            Ok(incoming) => incoming,
                            Err(RecvTimeoutError::Timeout) => return Ok(None),
                            Err(RecvTimeoutError::Disconnected) => {
                                let reason = "connection closed".to_string();
                                self.closed = Some(reason.clone());
                                return Err(ClientError::Disconnected {
                                    session: self.session.clone(),
                                    reason,
                                });
                            }
                        }
                    }
                }
            };
            match incoming {
                Incoming::Message(ServerMessage::Event(event)) => return Ok(Some(event)),
                Incoming::Message(_) => continue,
                Incoming::Closed(reason) => {
                    let reason = reason.unwrap_or_else(|| "connection closed".to_string());
                    self.closed = Some(reason.clone());
                    return Err(ClientError::Disconnected {
                        session: self.session.clone(),
                        reason,
                    });
                }
            }
        }
    }

    /// Non-blocking event poll: Ok(None) when no event is queued.
    pub fn try_next_event(&mut self) -> Result<Option<SessionEvent>, ClientError> {
        self.next_event(Some(Duration::ZERO))
    }

    /// Collect all events that are immediately available.
    pub fn drain_events(&mut self) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        while let Ok(Some(event)) = self.try_next_event() {
            events.push(event);
        }
        events
    }

    /// Wait for the next spectrum frame. Other broadcast events received
    /// while waiting are preserved and stay queued in their original order.
    /// Ok(None) means the timeout elapsed.
    pub fn next_spectrum(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<Vec<f32>>, ClientError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut stash: Vec<SessionEvent> = Vec::new();
        loop {
            let remaining = match deadline {
                Some(limit) => {
                    let left = limit.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.restore_events(stash);
                        return Ok(None);
                    }
                    Some(left)
                }
                None => None,
            };
            match self.next_event(remaining) {
                Ok(Some(event)) => match event.kind {
                    SessionEventKind::Spectrum { bands } => {
                        self.restore_events(stash);
                        return Ok(Some(bands));
                    }
                    kind => stash.push(SessionEvent {
                        v: PROTOCOL_VERSION,
                        kind,
                    }),
                },
                Ok(None) => {
                    self.restore_events(stash);
                    return Ok(None);
                }
                Err(error) => {
                    self.restore_events(stash);
                    return Err(error);
                }
            }
        }
    }

    /// Collect every spectrum frame that is immediately available, keeping
    /// the other events queued in their original order.
    pub fn drain_spectrum(&mut self) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        let mut stash: Vec<SessionEvent> = Vec::new();
        while let Ok(Some(event)) = self.try_next_event() {
            match event.kind {
                SessionEventKind::Spectrum { bands } => out.push(bands),
                kind => stash.push(SessionEvent {
                    v: PROTOCOL_VERSION,
                    kind,
                }),
            }
        }
        self.restore_events(stash);
        out
    }

    /// Put events back at the front of the pending queue (original order).
    fn restore_events(&mut self, events: Vec<SessionEvent>) {
        for event in events.into_iter().rev() {
            self.pending.push_front(event);
        }
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn client_reader_loop(
    mut reader: BufReader<UnixStream>,
    inbox: Sender<Incoming>,
    session: String,
) {
    loop {
        match read_line_limited(&mut reader, MAX_MESSAGE_BYTES) {
            Ok(Some(line)) => match serde_json::from_str::<ServerMessage>(&line) {
                Ok(message) => {
                    if inbox.send(Incoming::Message(message)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = inbox.send(Incoming::Closed(Some(format!(
                        "invalid server message in session {session:?}: {e}"
                    ))));
                    break;
                }
            },
            Ok(None) => {
                let _ = inbox.send(Incoming::Closed(None));
                break;
            }
            Err(e) => {
                let _ = inbox.send(Incoming::Closed(Some(e.to_string())));
                break;
            }
        }
    }
}
