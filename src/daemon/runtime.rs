//! Daemon launcher helpers and the hidden --daemon-internal entry point
//! (docs/ymp.md section 3.1).
//!
//! Integration notes for main.rs / cli.rs:
//! - New session: call ensure_daemon_session(paths, session, extra_args,
//!   ready_timeout()) from the UI startup path after a direct
//!   SessionClient::connect fails with ClientError::NoSession.
//! - Hidden entry: parse --daemon-internal and --session NAME, then call
//!   run_daemon_session_with_options(paths, session, restore, library_roots).
//! - Control commands: SessionClient::connect(paths, session, Ctl); a
//!   ClientError::NoSession maps to exit code 3 without spawning anything.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{self, Config, Paths};
use super::backend::SessionBackend;
use super::client::{ClientError, SessionClient};
use super::protocol::*;
use super::server::{ServerError, ServerOptions, SessionServer, ShutdownHandle};

/// Result of ensure_daemon_session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    AlreadyRunning,
    Spawned { pid: u32 },
}

/// Errors from launching or waiting for the daemon process.
#[derive(Debug)]
pub enum SpawnError {
    InvalidSessionName(String),
    Spawn(io::Error),
    ProtocolMismatch(String),
    Client(ClientError),
    Timeout {
        session: String,
        socket: PathBuf,
        timeout: Duration,
        last_error: String,
    },
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSessionName(message) => f.write_str(message),
            Self::Spawn(error) => write!(f, "failed to spawn daemon: {error}"),
            Self::ProtocolMismatch(message) => write!(f, "{message}"),
            Self::Client(error) => write!(f, "{error}"),
            Self::Timeout {
                session,
                socket,
                timeout,
                last_error,
            } => write!(
                f,
                "daemon for session {session:?} did not become ready within {} ms (socket {}): {last_error}",
                timeout.as_millis(),
                socket.display()
            ),
        }
    }
}

impl std::error::Error for SpawnError {}

/// Arguments passed to the re-executed binary:
/// ymp --daemon-internal --session NAME [extra...]
pub fn daemon_args(session: &str, extra_args: &[String]) -> Vec<String> {
    let mut args = vec![
        INTERNAL_DAEMON_FLAG.to_string(),
        SESSION_FLAG.to_string(),
        session.to_string(),
    ];
    args.extend(extra_args.iter().cloned());
    args
}

/// Build the detached daemon Command: current_exe + daemon_args, stdin from
/// /dev/null, stdout/stderr to /dev/null or (YMP_DEBUG=1) the session log file,
/// and setsid() in pre_exec so it has no controlling terminal.
pub fn daemon_command(
    paths: &Paths,
    session: &str,
    extra_args: &[String],
) -> io::Result<Command> {
    let exe = std::env::current_exe()?;
    let mut command = Command::new(exe);
    command.args(daemon_args(session, extra_args));
    command.stdin(Stdio::null());
    let debug = std::env::var("YMP_DEBUG").ok().as_deref() == Some("1");
    if debug {
        let state_dir = paths.state_dir();
        std::fs::create_dir_all(state_dir)?;
        let log_path = state_dir.join(format!("{session}.log"));
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)?;
        let log_err = log.try_clone()?;
        command.stdout(Stdio::from(log));
        command.stderr(Stdio::from(log_err));
    } else {
        command.stdout(Stdio::null());
        command.stderr(Stdio::null());
    }
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(command)
}

/// Spawn a detached daemon process and return its pid. Does not wait for
/// readiness; use ensure_daemon_session for that.
pub fn spawn_daemon_session(
    paths: &Paths,
    session: &str,
    extra_args: &[String],
) -> Result<u32, SpawnError> {
    validate_session_name(session).map_err(SpawnError::InvalidSessionName)?;
    let mut command =
        daemon_command(paths, session, extra_args).map_err(SpawnError::Spawn)?;
    let child = command.spawn().map_err(SpawnError::Spawn)?;
    let pid = child.id();
    // Dropping Child does not wait for or kill the detached process.
    drop(child);
    Ok(pid)
}

/// Ensure a session daemon is running: return AlreadyRunning when the socket
/// answers a ctl handshake (including a protocol mismatch error, which is
/// reported instead of spawning); otherwise spawn the daemon and wait up to
/// ready_timeout for it to accept connections.
pub fn ensure_daemon_session(
    paths: &Paths,
    session: &str,
    extra_args: &[String],
    ready_timeout: Duration,
) -> Result<EnsureOutcome, SpawnError> {
    validate_session_name(session).map_err(SpawnError::InvalidSessionName)?;
    match SessionClient::connect_timeout(paths, session, ClientRole::Ctl, Duration::from_millis(500)) {
        Ok(_client) => return Ok(EnsureOutcome::AlreadyRunning),
        Err(ClientError::ProtocolMismatch { message, .. }) => {
            return Err(SpawnError::ProtocolMismatch(message))
        }
        Err(ClientError::NoSession { .. }) => {}
        Err(ClientError::Protocol(message)) => return Err(SpawnError::ProtocolMismatch(message)),
        Err(other) => return Err(SpawnError::Client(other)),
    }
    let pid = spawn_daemon_session(paths, session, extra_args)?;
    let deadline = Instant::now() + ready_timeout;
    let mut last_error: String;
    loop {
        match SessionClient::connect_timeout(paths, session, ClientRole::Ctl, Duration::from_millis(400)) {
            Ok(_client) => return Ok(EnsureOutcome::Spawned { pid }),
            Err(ClientError::ProtocolMismatch { message, .. }) => {
                return Err(SpawnError::ProtocolMismatch(message))
            }
            Err(ClientError::NoSession { .. }) => {
                last_error = "socket not ready".to_string();
            }
            Err(other) => last_error = other.to_string(),
        }
        if Instant::now() >= deadline {
            return Err(SpawnError::Timeout {
                session: session.to_string(),
                socket: paths.session_socket(session),
                timeout: ready_timeout,
                last_error,
            });
        }
        thread::sleep(Duration::from_millis(25));
    }
}

static SIGNAL_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn daemon_signal_handler(signal: libc::c_int) {
    let fd = SIGNAL_PIPE_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// Install daemon signal policy: SIGTERM -> graceful save + exit,
/// SIGINT/SIGHUP/SIGPIPE ignored. Signals are forwarded to the server through
/// ShutdownHandle::handle_signal.
fn install_daemon_signal_handlers(handle: ShutdownHandle) -> io::Result<()> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    SIGNAL_PIPE_WRITE_FD.store(fds[1], Ordering::Relaxed);
    let handler = daemon_signal_handler as extern "C" fn(libc::c_int) as usize
        as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let read_fd = fds[0];
    thread::Builder::new()
        .name("ymp-signals".to_string())
        .spawn(move || {
            let mut buf = [0u8; 1];
            loop {
                let n = unsafe {
                    libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, 1)
                };
                if n <= 0 {
                    let interrupted = n < 0
                        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
                    if interrupted {
                        continue;
                    }
                    break;
                }
                let signal = buf[0] as i32;
                let _ = handle.handle_signal(signal);
            }
        })?;
    Ok(())
}

/// Hidden --daemon-internal entry using default restore behaviour.
pub fn run_daemon_session(paths: &Paths, session: &str) -> i32 {
    run_daemon_session_with_options(paths, session, true, Vec::new())
}

/// Startup Play request issued once the daemon accepts connections (CLI paths
/// with --play / --replace-queue).
#[derive(Debug, Clone, Default)]
pub struct StartupPlay {
    pub autoplay: bool,
    pub paths: Vec<PathBuf>,
}

/// Hidden --daemon-internal entry. Loads config from paths, builds the real
/// audio/library backend, starts the session server, installs signal handlers
/// and blocks until the session stops. Returns the process exit code.
pub fn run_daemon_session_with_options(
    paths: &Paths,
    session: &str,
    restore: bool,
    library_roots: Vec<PathBuf>,
) -> i32 {
    if let Err(message) = validate_session_name(session) {
        eprintln!("ymp daemon: {message}");
        return exit_code::USAGE;
    }
    let loaded = match config::load_from_paths(paths) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("ymp daemon: {error}");
            return exit_code::USAGE;
        }
    };
    for warning in &loaded.warnings {
        eprintln!("ymp daemon: warning: {warning}");
    }
    let backend = crate::backend::RealSessionBackend::from_config(
        loaded.config.clone(),
        paths.clone(),
        session,
        library_roots.clone(),
    );
    run_daemon_session_with_backend(
        paths,
        session,
        loaded.config,
        restore,
        library_roots,
        backend,
        None,
    )
}

/// Hidden --daemon-internal entry with an injected config + backend. Main
/// builds RealSessionBackend here (after applying CLI overrides) so tests can
/// inject a virtual-output backend as well.
#[allow(clippy::too_many_arguments)]
pub fn run_daemon_session_with_backend(
    paths: &Paths,
    session: &str,
    config: Config,
    restore: bool,
    library_roots: Vec<PathBuf>,
    backend: Arc<dyn SessionBackend>,
    startup_play: Option<StartupPlay>,
) -> i32 {
    if let Err(message) = validate_session_name(session) {
        eprintln!("ymp daemon: {message}");
        return exit_code::USAGE;
    }
    let options = ServerOptions::new(paths.clone(), session, config)
        .with_backend(backend)
        .with_restore(restore)
        .with_library_roots(library_roots);
    let server = match SessionServer::start(options) {
        Ok(server) => server,
        Err(ServerError::AlreadyRunning { .. }) => return exit_code::SUCCESS,
        Err(error) => {
            eprintln!("ymp daemon: {error}");
            return exit_code::RUNTIME;
        }
    };
    if let Err(error) = install_daemon_signal_handlers(server.shutdown_handle()) {
        eprintln!("ymp daemon: warning: cannot install signal handlers: {error}");
    }
    if let Some(startup) = startup_play {
        if !startup.paths.is_empty() {
            let startup_paths = paths.clone();
            let startup_session = session.to_string();
            let _ = thread::Builder::new()
                .name("ymp-startup-play".to_string())
                .spawn(move || {
                    if let Ok(mut client) = SessionClient::connect_timeout(
                        &startup_paths,
                        &startup_session,
                        ClientRole::Ctl,
                        Duration::from_millis(800),
                    ) {
                        let list = startup
                            .paths
                            .iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect();
                        let _ = client.request_timeout(
                            RpcCommand::Play {
                                paths: list,
                                autoplay: startup.autoplay,
                            },
                            Duration::from_secs(30),
                        );
                    }
                });
        }
    }
    server.wait_stopped(None);
    drop(server);
    exit_code::SUCCESS
}
