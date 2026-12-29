//! Integration-style tests for the session daemon. Every test uses a
//! temporary home directory and temporary Unix sockets; nothing touches the
//! real HOME/state and no sound card is needed.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{Config, Paths};
use crate::core::{PlaybackOrder, Repeat, Track};
use crate::online::{
    self as worker, AuthSnapshot, AuthState, CachedAudio, Command as WorkerCommand, DownloadResult,
    Progress, ProviderError as WorkerError, Quality as WorkerQuality, Response as WorkerResponse,
    TransferKind, TransferStage,
};

use super::backend::{absolutize, BackendCommand, BackendEvent, BackendEventTx, SessionBackend};
use super::client::{online_timeout_for, ClientError, SessionClient};
use super::online::{FakeOnlineControl, FakeOnlineFactory};
use super::protocol::*;
use super::runtime::{
    daemon_args, daemon_command, ensure_daemon_session, run_daemon_session_with_options,
    EnsureOutcome, SpawnError,
};
use super::server::{list_sessions, ServerError, ServerOptions, SessionServer, SignalOutcome};
use super::snapshot::{load_snapshot, save_snapshot, SessionSnapshot, SnapshotLoad, SNAPSHOT_VERSION};

// ---------------------------------------------------------------------------
// Test backend
// ---------------------------------------------------------------------------

struct TestBackend {
    tracks: Mutex<HashMap<PathBuf, Track>>,
    commands: Mutex<Vec<BackendCommand>>,
    started_events: Mutex<Option<BackendEventTx>>,
}

impl TestBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            tracks: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            started_events: Mutex::new(None),
        })
    }

    fn add(&self, path: &Path, title: &str, artist: &str, album: &str, duration_ms: u64) -> Track {
        let mut track = Track::new(path)
            .with_title(title)
            .with_duration_ms(duration_ms);
        track.artist = artist.to_string();
        track.album = album.to_string();
        self.tracks
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), track.clone());
        track
    }

    fn commands(&self) -> Vec<BackendCommand> {
        self.commands.lock().unwrap().clone()
    }

    fn clear_commands(&self) {
        self.commands.lock().unwrap().clear();
    }

    fn has_command<F: Fn(&BackendCommand) -> bool>(&self, predicate: F) -> bool {
        self.commands.lock().unwrap().iter().any(predicate)
    }
}

impl SessionBackend for TestBackend {
    fn resolve_tracks(&self, paths: &[PathBuf]) -> Result<Vec<Track>, String> {
        let mut out = Vec::new();
        for raw in paths {
            let path = absolutize(raw);
            if !path.is_file() {
                return Err(format!("path does not exist: {}", path.display()));
            }
            let track = self
                .tracks
                .lock()
                .unwrap()
                .get(&path)
                .cloned()
                .unwrap_or_else(|| Track::new(&path));
            out.push(track);
        }
        Ok(out)
    }

    fn track_for_path(&self, path: &Path) -> Track {
        self.tracks
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .unwrap_or_else(|| Track::new(path))
    }

    fn duration_ms(&self, track: &Track) -> Option<u64> {
        if let Some(known) = self.tracks.lock().unwrap().get(&track.path) {
            if known.duration_ms > 0 {
                return Some(known.duration_ms);
            }
        }
        if track.duration_ms > 0 {
            Some(track.duration_ms)
        } else {
            None
        }
    }

    fn exists(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn command(&self, command: BackendCommand) {
        self.commands.lock().unwrap().push(command);
    }

    fn start(&self, events: BackendEventTx) {
        *self.started_events.lock().unwrap() = Some(events);
    }
}

// ---------------------------------------------------------------------------
// Environment / client helpers
// ---------------------------------------------------------------------------

struct Env {
    dir: tempfile::TempDir,
    paths: Paths,
    backend: Arc<TestBackend>,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(dir.path());
    let backend = TestBackend::new();
    Env {
        dir,
        paths,
        backend,
    }
}

impl Env {
    fn file(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join("music").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"fake audio bytes").unwrap();
        path
    }

    fn track(&self, name: &str, title: &str, duration_ms: u64) -> PathBuf {
        let path = self.file(name);
        self.backend.add(&path, title, "", "", duration_ms);
        path
    }

    fn path_string(&self, path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn strings(&self, paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| self.path_string(p)).collect()
    }

    fn config(&self, idle: u32, background: bool, autosave: u32) -> Config {
        let mut config = Config::default();
        config.session.idle_exit_secs = idle;
        config.session.background = background;
        config.session.autosave_secs = autosave;
        config
    }

    fn start(&self, session: &str, config: Config) -> SessionServer {
        SessionServer::start(
            ServerOptions::new(self.paths.clone(), session, config)
                .with_backend(self.backend.clone()),
        )
        .unwrap()
    }

    fn start_with(&self, options: ServerOptions) -> SessionServer {
        let options = options.with_backend(self.backend.clone());
        SessionServer::start(options).unwrap()
    }

    fn start_with_fake_online(
        &self,
        session: &str,
        config: Config,
        factory: FakeOnlineFactory,
    ) -> SessionServer {
        let options = ServerOptions::new(self.paths.clone(), session, config)
            .with_backend(self.backend.clone())
            .with_fake_online(factory);
        SessionServer::start(options).unwrap()
    }
}

fn ctl(env: &Env, session: &str) -> SessionClient {
    SessionClient::connect_ctl(&env.paths, session).unwrap()
}

fn ui(env: &Env, session: &str) -> SessionClient {
    SessionClient::connect_ui(&env.paths, session).unwrap()
}

fn expect_status(result: Result<RpcResult, ClientError>) -> StatusSnapshot {
    match result {
        Ok(RpcResult::Status(status)) => status,
        other => panic!("expected status result, got {other:?}"),
    }
}

fn expect_rpc_err(result: Result<RpcResult, ClientError>) -> RpcError {
    match result {
        Err(ClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

fn expect_worker_rpc_err<T: std::fmt::Debug>(result: Result<T, ClientError>) -> RpcError {
    match result {
        Err(ClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

fn ack(client: &mut SessionClient, command: RpcCommand) -> Option<String> {
    client.request_ack(command).unwrap()
}

fn play_paths(client: &mut SessionClient, paths: &[PathBuf]) -> Option<String> {
    let paths = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    ack(
        client,
        RpcCommand::Play {
            paths,
            autoplay: true,
        },
    )
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn wait_for_status<F: Fn(&StatusSnapshot) -> bool>(
    client: &mut SessionClient,
    timeout: Duration,
    predicate: F,
) -> Option<StatusSnapshot> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match client.next_event(Some(remaining)) {
            Ok(Some(event)) => {
                if let SessionEventKind::Status(status) = event.kind {
                    if predicate(&status) {
                        return Some(status);
                    }
                }
            }
            _ => return None,
        }
    }
}

fn wait_for_event<F: Fn(&SessionEvent) -> bool>(
    client: &mut SessionClient,
    timeout: Duration,
    predicate: F,
) -> Option<SessionEvent> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match client.next_event(Some(remaining)) {
            Ok(Some(event)) => {
                if predicate(&event) {
                    return Some(event);
                }
            }
            _ => return None,
        }
    }
}

fn snapshot_of(env: &Env, session: &str) -> Option<SessionSnapshot> {
    match load_snapshot(&env.paths.session_state(session)) {
        SnapshotLoad::Loaded(snapshot) => Some(snapshot),
        _ => None,
    }
}

fn write_snapshot(env: &Env, session: &str, snapshot: &SessionSnapshot) {
    save_snapshot(&env.paths.session_state(session), snapshot).unwrap();
}

struct RawClient {
    reader: BufReader<UnixStream>,
}

impl RawClient {
    fn connect(env: &Env, session: &str) -> Self {
        let stream = UnixStream::connect(env.paths.session_socket(session)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        Self {
            reader: BufReader::new(stream),
        }
    }

    fn send_raw(&mut self, line: &str) {
        let stream = self.reader.get_mut();
        stream.write_all(line.as_bytes()).unwrap();
        stream.write_all(b"\n").unwrap();
        stream.flush().unwrap();
    }

    fn send<T: serde::Serialize>(&mut self, message: &T) {
        let line = serde_json::to_string(message).unwrap();
        self.send_raw(&line);
    }

    fn recv(&mut self) -> ServerMessage {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        assert!(n > 0, "server closed the connection unexpectedly");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad server line {line:?}: {e}"))
    }
}

// ---------------------------------------------------------------------------
// Handshake / protocol version
// ---------------------------------------------------------------------------

#[test]
fn handshake_rejects_protocol_mismatch_without_killing_session() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let config = env.config(0, true, 10);
    let _server = env.start("default", config);
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a]);

    // wrong protocol in hello
    let mut raw = RawClient::connect(&env, "default");
    raw.send(&ClientMessage::Hello(ClientHello {
        v: PROTOCOL_VERSION,
        protocol: 99,
        app_version: "0.0.1".into(),
        role: ClientRole::Ui,
    }));
    match raw.recv() {
        ServerMessage::HelloError(error) => {
            assert_eq!(error.error.code, ErrorCode::ProtocolMismatch);
            assert_eq!(error.protocol, PROTOCOL_VERSION);
            assert!(error.error.message.contains("protocol mismatch"), "{}", error.error.message);
        }
        other => panic!("expected hello_error, got {other:?}"),
    }

    // wrong envelope version in hello
    let mut raw = RawClient::connect(&env, "default");
    raw.send(&ClientMessage::Hello(ClientHello {
        v: 77,
        protocol: PROTOCOL_VERSION,
        app_version: "0.0.1".into(),
        role: ClientRole::Ctl,
    }));
    match raw.recv() {
        ServerMessage::HelloError(error) => {
            assert_eq!(error.error.code, ErrorCode::ProtocolMismatch);
        }
        other => panic!("expected hello_error, got {other:?}"),
    }

    // non-hello first message is a protocol error
    let mut raw = RawClient::connect(&env, "default");
    raw.send(&ClientMessage::Request(SessionRequest::new(
        Some(1),
        RpcCommand::Status { json: true },
    )));
    match raw.recv() {
        ServerMessage::HelloError(error) => {
            assert_eq!(error.error.code, ErrorCode::ProtocolError);
        }
        other => panic!("expected hello_error, got {other:?}"),
    }

    // garbage first line
    let mut raw = RawClient::connect(&env, "default");
    raw.send_raw("not json");
    match raw.recv() {
        ServerMessage::HelloError(error) => {
            assert_eq!(error.error.code, ErrorCode::ProtocolError);
        }
        other => panic!("expected hello_error, got {other:?}"),
    }

    // the session survived all rejected handshakes with state untouched
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_len, 1);
    assert_eq!(status.track.unwrap().title, "A");

    // a request with the wrong v after a valid handshake is rejected but the
    // connection/server stay usable
    let mut raw = RawClient::connect(&env, "default");
    raw.send(&ClientMessage::Hello(ClientHello {
        v: PROTOCOL_VERSION,
        protocol: PROTOCOL_VERSION,
        app_version: APP_VERSION.into(),
        role: ClientRole::Ctl,
    }));
    match raw.recv() {
        ServerMessage::HelloOk(hello) => assert_eq!(hello.protocol, PROTOCOL_VERSION),
        other => panic!("expected hello_ok, got {other:?}"),
    }
    let bad_request = serde_json::json!({"type": "request", "v": 99, "id": 5, "cmd": "status", "json": true});
    raw.send(&bad_request);
    match raw.recv() {
        ServerMessage::Response(response) => {
            assert!(!response.ok);
            assert_eq!(response.id, Some(5));
            assert_eq!(response.error.unwrap().code, ErrorCode::ProtocolMismatch);
        }
        other => panic!("expected response, got {other:?}"),
    }
    // still alive after bad request
    raw.send(&ClientMessage::Request(SessionRequest::new(
        Some(6),
        RpcCommand::Status { json: true },
    )));
    match raw.recv() {
        ServerMessage::Response(response) => assert!(response.ok),
        other => panic!("expected response, got {other:?}"),
    }
}

#[test]
fn client_reports_protocol_mismatch_and_no_session() {
    let env = env();

    // missing socket -> NoSession, exit code 3
    match SessionClient::connect(&env.paths, "missing", ClientRole::Ctl) {
        Err(error) => {
            assert!(matches!(error, ClientError::NoSession { .. }));
            assert_eq!(error.exit_code(), exit_code::NO_SESSION);
            assert_eq!(error.code(), "no_session");
        }
        Ok(_) => panic!("expected NoSession"),
    }

    // fake server speaking protocol 99
    let socket = env.paths.session_socket("old");
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let reply = ServerMessage::HelloError(HelloError {
            v: 99,
            protocol: 99,
            app_version: "9.9.9".into(),
            error: RpcError::new(ErrorCode::ProtocolMismatch, "server speaks protocol 99"),
        });
        let mut out = serde_json::to_string(&reply).unwrap();
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
    });
    match SessionClient::connect(&env.paths, "old", ClientRole::Ui) {
        Err(error) => {
            match &error {
                ClientError::ProtocolMismatch {
                    client,
                    server,
                    server_version,
                    message,
                } => {
                    assert_eq!(*client, PROTOCOL_VERSION);
                    assert_eq!(*server, 99);
                    assert_eq!(server_version.as_deref(), Some("9.9.9"));
                    assert!(message.contains("99"), "{message}");
                }
                other => panic!("expected ProtocolMismatch, got {other:?}"),
            }
            assert_eq!(error.exit_code(), exit_code::RUNTIME);
            assert_eq!(error.code(), "protocol_mismatch");
        }
        Ok(_) => panic!("expected ProtocolMismatch, got a connected client"),
    }
    handle.join().unwrap();
}

// ---------------------------------------------------------------------------
// Single instance lock / stale cleanup / permissions
// ---------------------------------------------------------------------------

#[test]
fn single_instance_lock_cleans_stale_socket_and_sets_permissions() {
    let env = env();
    let a = env.track("a.flac", "A", 5000);
    let socket_path = env.paths.session_socket("default");
    let lock_path = env.paths.session_lock("default");
    let run_dir = env.paths.run_dir();
    let sessions_dir = env.paths.sessions_dir();
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&sessions_dir).unwrap();
    // Simulate a crashed daemon: stale socket file with no listener and a
    // stale lock file with a dead pid, directories with loose permissions.
    let stale = UnixListener::bind(&socket_path).unwrap();
    drop(stale);
    assert!(socket_path.exists(), "stale socket file should remain");
    fs::write(&lock_path, "999999\n").unwrap();
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let config = env.config(0, true, 10);
    let mut server = env.start("default", config.clone());

    assert_eq!(
        fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&sessions_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(socket_path.exists());
    assert!(lock_path.exists());
    let pid_text = fs::read_to_string(&lock_path).unwrap();
    assert_eq!(pid_text.trim(), server.pid().to_string());

    // second instance on the same session is refused and does not disturb the first
    let second = SessionServer::start(
        ServerOptions::new(env.paths.clone(), "default", config.clone())
            .with_backend(env.backend.clone()),
    );
    match second {
        Err(ServerError::AlreadyRunning { session }) => assert_eq!(session, "default"),
        Err(other) => panic!("expected AlreadyRunning, got {other:?}"),
        Ok(_) => panic!("expected AlreadyRunning, got a running server"),
    }
    assert!(socket_path.exists());

    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a]);
    assert_eq!(
        expect_status(c.request(RpcCommand::Status { json: true })).state,
        PlaybackState::Playing
    );

    // clean stop removes socket and lock; a new instance can start afterwards
    server.stop();
    assert!(!socket_path.exists(), "socket must be cleaned up");
    assert!(!lock_path.exists(), "lock must be cleaned up");
    assert!(server.is_stopped());
    assert_eq!(server.exit_reason(), Some(ShutdownReason::StopRequested));
    drop(c);

    let mut server2 = env.start("default", config);
    let mut c2 = ctl(&env, "default");
    assert_eq!(
        expect_status(c2.request(RpcCommand::Status { json: true })).state,
        PlaybackState::Paused,
        "restored snapshot should be paused"
    );
    server2.stop();
    assert!(!env.paths.session_socket("default").exists());
    assert!(!env.paths.session_lock("default").exists());
}

// ---------------------------------------------------------------------------
// Multi-client broadcast
// ---------------------------------------------------------------------------

#[test]
fn multi_client_broadcast_and_ui_counts() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let b = env.track("b.flac", "B", 10_000);
    let config = env.config(0, true, 10);
    let mut server = env.start("default", config);

    let mut ui1 = ui(&env, "default");
    assert_eq!(ui1.hello().status.ui_clients, 1);
    assert_eq!(ui1.hello().role, ClientRole::Ui);
    let mut ui2 = ui(&env, "default");
    assert_eq!(ui2.hello().status.ui_clients, 2);
    let mut c = ctl(&env, "default");
    assert_eq!(c.hello().status.ui_clients, 2);
    assert_eq!(c.hello().role, ClientRole::Ctl);

    // ui1 sees ui_clients rise to 2 when ui2 attached
    let status = wait_for_status(&mut ui1, Duration::from_secs(2), |s| s.ui_clients == 2)
        .expect("ui2 attach broadcast");
    assert_eq!(status.ui_clients, 2);

    // a command from the ctl client broadcasts the status to both UIs
    play_paths(&mut c, &[a.clone()]);
    let s1 = wait_for_status(&mut ui1, Duration::from_secs(2), |s| {
        s.state == PlaybackState::Playing && s.track.is_some()
    })
    .expect("ui1 play broadcast");
    let s2 = wait_for_status(&mut ui2, Duration::from_secs(2), |s| {
        s.state == PlaybackState::Playing && s.track.is_some()
    })
    .expect("ui2 play broadcast");
    assert_eq!(s1.queue_len, 1);
    assert_eq!(s2.queue_len, 1);
    assert_eq!(s1.ui_clients, 2);

    // volume + mute broadcasts reach both UIs
    ack(
        &mut c,
        RpcCommand::Volume {
            value: VolumeSpec::set(33),
        },
    );
    assert!(wait_for_status(&mut ui1, Duration::from_secs(2), |s| s.volume == 33).is_some());
    assert!(wait_for_status(&mut ui2, Duration::from_secs(2), |s| s.volume == 33).is_some());
    ack(&mut c, RpcCommand::Mute { state: MuteSpec::On });
    assert!(
        wait_for_status(&mut ui1, Duration::from_secs(2), |s| s.muted && s.volume == 33).is_some()
    );
    assert!(
        wait_for_status(&mut ui2, Duration::from_secs(2), |s| s.muted && s.volume == 33).is_some()
    );

    // queue edits broadcast Queue and Status to both UIs
    ack(
        &mut c,
        RpcCommand::Queue {
            action: QueueAction::Add {
                paths: vec![env.path_string(&b)],
            },
        },
    );
    let q1 = wait_for_event(&mut ui1, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Queue(queue) if queue.queue_len == 2)
    })
    .expect("ui1 queue event");
    if let SessionEventKind::Queue(queue) = q1.kind {
        assert_eq!(queue.items.len(), 2);
        assert!(queue.items[0].current);
        assert_eq!(queue.items[1].track.title, "B");
    }
    assert!(wait_for_event(&mut ui2, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Queue(queue) if queue.queue_len == 2)
    })
    .is_some());
    assert!(wait_for_status(&mut ui2, Duration::from_secs(2), |s| s.queue_len == 2).is_some());

    // a UI client can send commands too (all clients may issue commands)
    ack(&mut ui1, RpcCommand::Pause);
    assert!(wait_for_status(&mut ui2, Duration::from_secs(2), |s| s.state == PlaybackState::Paused).is_some());
    ack(&mut ui1, RpcCommand::Play { paths: vec![], autoplay: true });
    assert!(wait_for_status(&mut ui2, Duration::from_secs(2), |s| s.state == PlaybackState::Playing).is_some());

    // dropping a UI client broadcasts the reduced count
    drop(ui2);
    assert!(wait_for_status(&mut ui1, Duration::from_secs(2), |s| s.ui_clients == 1).is_some());
    drop(ui1);
    drop(c);
    server.stop();
}

// ---------------------------------------------------------------------------
// status --json shape
// ---------------------------------------------------------------------------

#[test]
fn status_json_matches_section_3_2_example() {
    let env = env();
    let a = env.file("a.flac");
    env.backend.add(&a, "A", "X", "Y", 222_000);
    let mut config = env.config(0, true, 10);
    config.playback.volume = 80;
    let server = env.start("default", config);

    let ui_client = ui(&env, "default");
    assert_eq!(ui_client.hello().status.ui_clients, 1);
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a.clone()]);
    ack(
        &mut c,
        RpcCommand::Seek {
            target: SeekSpec::absolute(12_345),
        },
    );
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.session, "default");
    assert_eq!(status.state, PlaybackState::Playing);
    let track = status.track.as_ref().unwrap();
    assert_eq!(track.path, env.path_string(&a));
    assert_eq!(track.title, "A");
    assert_eq!(track.artist, "X");
    assert_eq!(track.album, "Y");
    assert_eq!(track.duration_ms, 222_000);
    assert_eq!(status.position_ms, 12_345);
    assert_eq!(status.volume, 80);
    assert!(!status.muted);
    assert_eq!(status.order, PlaybackOrder::Seq);
    assert_eq!(status.repeat, Repeat::Off);
    assert_eq!(status.queue_len, 1);
    assert_eq!(status.queue_pos, Some(0));
    assert!(!status.shuffle);
    assert_eq!(status.ui_clients, 1);
    assert_eq!(status.pid, server.pid());

    let value = serde_json::to_value(&status).unwrap();
    let expected = serde_json::json!({
        "session": "default",
        "state": "playing",
        "track": {
            "path": env.path_string(&a),
            "title": "A",
            "artist": "X",
            "album": "Y",
            "duration_ms": 222000
        },
        "position_ms": 12345,
        "volume": 80,
        "muted": false,
        "order": "seq",
        "repeat": "off",
        "queue_len": 1,
        "queue_pos": 0,
        "shuffle": false,
        "ui_clients": 1,
        "pid": server.pid(),
        "buffering": false
    });
    assert_eq!(value, expected);
    let keys: Vec<&str> = value.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    assert_eq!(keys.len(), 14);
    for key in [
        "session", "state", "track", "position_ms", "volume", "muted", "order", "repeat",
        "queue_len", "queue_pos", "shuffle", "ui_clients", "pid", "buffering",
    ] {
        assert!(keys.contains(&key), "missing status key {key}");
    }
    // json=false returns the same typed snapshot
    let plain = expect_status(c.request(RpcCommand::Status { json: false }));
    assert_eq!(plain, status);
}

// ---------------------------------------------------------------------------
// Command semantics + exit codes
// ---------------------------------------------------------------------------

#[test]
fn command_semantics_and_exit_codes() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let b = env.track("b.flac", "B", 20_000);
    let c_path = env.track("c.flac", "C", 30_000);
    let config = env.config(0, true, 10);
    let mut server = env.start("default", config);
    let mut c = ctl(&env, "default");

    // another session name -> no session, exit code 3 (control commands never spawn)
    match SessionClient::connect(&env.paths, "other", ClientRole::Ctl) {
        Err(error) => {
            assert!(matches!(error, ClientError::NoSession { .. }));
            assert_eq!(error.exit_code(), exit_code::NO_SESSION);
        }
        Ok(_) => panic!("expected NoSession for unstarted session"),
    }

    // empty-session state and invalid transitions
    let empty = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(empty.state, PlaybackState::Stopped);
    assert!(empty.track.is_none());
    assert_eq!(empty.queue_len, 0);
    assert_eq!(empty.queue_pos, None);
    assert_eq!(empty.volume, 70, "default [playback] volume is 70");
    assert_eq!(empty.order, PlaybackOrder::Seq);
    assert_eq!(empty.repeat, Repeat::Off);
    assert_eq!(empty.ui_clients, 0);
    assert!(!empty.shuffle && !empty.muted);
    assert_eq!(empty.pid, server.pid());

    for command in [
        RpcCommand::Pause,
        RpcCommand::Toggle,
        RpcCommand::Next,
        RpcCommand::Prev,
        RpcCommand::Play { paths: vec![], autoplay: true },
        RpcCommand::Seek { target: SeekSpec::relative(5000) },
    ] {
        let error = expect_rpc_err(c.request(command.clone()));
        assert_eq!(error.code, ErrorCode::InvalidState, "{command:?}");
        assert_eq!(error.exit_code(), exit_code::RUNTIME);
    }
    assert!(ack(&mut c, RpcCommand::Stop).is_some());
    let error = expect_rpc_err(c.request(RpcCommand::Volume {
        value: VolumeSpec::Set { value: 101 },
    }));
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert_eq!(error.exit_code(), exit_code::USAGE);

    // play with paths replaces the queue and starts playing
    env.backend.clear_commands();
    let message = play_paths(&mut c, &[a.clone()]).unwrap();
    assert!(message.contains("playing A"), "{message}");
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    let track = status.track.as_ref().unwrap();
    assert_eq!(track.path, env.path_string(&a));
    assert_eq!(track.title, "A");
    assert_eq!(track.duration_ms, 10_000);
    assert_eq!(status.queue_len, 1);
    assert_eq!(status.queue_pos, Some(0));
    assert_eq!(status.position_ms, 0);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::Load { position_ms: 0, autoplay: true, track } if track.title == "A"
    )));

    // missing path is an invalid argument (exit 2) and leaves the queue alone
    let missing = env.path_string(&env.dir.path().join("nope.flac"));
    let error = expect_rpc_err(c.request(RpcCommand::Play {
        paths: vec![missing],
        autoplay: true,
    }));
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert_eq!(error.exit_code(), exit_code::USAGE);
    assert_eq!(
        expect_status(c.request(RpcCommand::Status { json: true })).queue_len,
        1
    );

    // seek: relative, absolute, clamping at both ends
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::relative(5000) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).position_ms, 5000);
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::relative(-2000) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).position_ms, 3000);
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::parse("0:07").unwrap() });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).position_ms, 7000);
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::relative(600_000) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).position_ms, 10_000);
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::relative(-600_000) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).position_ms, 0);
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Seek { position_ms: 5000 })));
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Seek { position_ms: 0 })));

    // volume set/adjust/clamp and mute
    ack(&mut c, RpcCommand::Volume { value: VolumeSpec::set(55) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).volume, 55);
    ack(&mut c, RpcCommand::Volume { value: VolumeSpec::adjust(60) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).volume, 100);
    ack(&mut c, RpcCommand::Volume { value: VolumeSpec::adjust(-200) });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).volume, 0);
    ack(&mut c, RpcCommand::Volume { value: VolumeSpec::set(80) });
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::SetVolume { volume: 55, muted: false }
    )));
    ack(&mut c, RpcCommand::Mute { state: MuteSpec::Toggle });
    assert!(expect_status(c.request(RpcCommand::Status { json: true })).muted);
    ack(&mut c, RpcCommand::Mute { state: MuteSpec::Off });
    assert!(!expect_status(c.request(RpcCommand::Status { json: true })).muted);
    ack(&mut c, RpcCommand::Mute { state: MuteSpec::On });
    assert!(expect_status(c.request(RpcCommand::Status { json: true })).muted);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::SetVolume { volume: 80, muted: true }
    )));

    // pause keeps position; play resumes it; toggle flips; stop resets to 0
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::absolute(4000) });
    ack(&mut c, RpcCommand::Pause);
    let paused = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(paused.state, PlaybackState::Paused);
    assert_eq!(paused.position_ms, 4000);
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Pause)));
    assert!(ack(&mut c, RpcCommand::Pause).unwrap().contains("already"));
    ack(&mut c, RpcCommand::Play { paths: vec![], autoplay: true });
    let resumed = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(resumed.state, PlaybackState::Playing);
    assert_eq!(resumed.position_ms, 4000);
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Play)));
    ack(&mut c, RpcCommand::Toggle);
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).state, PlaybackState::Paused);
    ack(&mut c, RpcCommand::Toggle);
    let playing = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(playing.state, PlaybackState::Playing);
    assert_eq!(playing.position_ms, 4000);
    ack(&mut c, RpcCommand::Stop);
    let stopped = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(stopped.state, PlaybackState::Stopped);
    assert_eq!(stopped.position_ms, 0);
    assert_eq!(stopped.track.as_ref().unwrap().title, "A");
    assert_eq!(stopped.queue_len, 1);
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Stop)));
    ack(&mut c, RpcCommand::Play { paths: vec![], autoplay: true });
    let restarted = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(restarted.state, PlaybackState::Playing);
    assert_eq!(restarted.track.unwrap().title, "A");
    assert_eq!(restarted.position_ms, 0);

    // queue edits: add, next, remove (non-current, current, not found), move, play, clear
    ack(
        &mut c,
        RpcCommand::Queue {
            action: QueueAction::Add {
                paths: env.strings(&[b.clone(), c_path.clone()]),
            },
        },
    );
    let queue = c.queue_snapshot().unwrap();
    let titles: Vec<&str> = queue.items.iter().map(|i| i.track.title.as_str()).collect();
    assert_eq!(titles, vec!["A", "B", "C"]);
    assert_eq!(queue.queue_pos, Some(0));
    assert!(queue.items[0].current);

    ack(
        &mut c,
        RpcCommand::Queue {
            action: QueueAction::Next {
                paths: vec![env.path_string(&b)],
            },
        },
    );
    let queue = c.queue_snapshot().unwrap();
    let titles: Vec<&str> = queue.items.iter().map(|i| i.track.title.as_str()).collect();
    assert_eq!(titles, vec!["A", "B", "B", "C"]);

    let error = expect_rpc_err(c.request(RpcCommand::Queue {
        action: QueueAction::Add { paths: vec![] },
    }));
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    ack(&mut c, RpcCommand::Queue { action: QueueAction::Remove { index: 1 } });
    let queue = c.queue_snapshot().unwrap();
    let titles: Vec<&str> = queue.items.iter().map(|i| i.track.title.as_str()).collect();
    assert_eq!(titles, vec!["A", "B", "C"]);
    assert_eq!(queue.queue_pos, Some(0));

    let error = expect_rpc_err(c.request(RpcCommand::Queue {
        action: QueueAction::Remove { index: 99 },
    }));
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(error.exit_code(), exit_code::RUNTIME);

    // removing the current entry moves to the next one and plays it
    ack(&mut c, RpcCommand::Queue { action: QueueAction::Remove { index: 0 } });
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.track.as_ref().unwrap().title, "B");
    assert_eq!(status.position_ms, 0);
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, Some(0));
    let queue = c.queue_snapshot().unwrap();
    let titles: Vec<&str> = queue.items.iter().map(|i| i.track.title.as_str()).collect();
    assert_eq!(titles, vec!["B", "C"]);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::Load { track, position_ms: 0, autoplay: true } if track.title == "B"
    )));

    // moving the current entry keeps it current
    ack(&mut c, RpcCommand::Queue { action: QueueAction::Move { from: 0, to: 1 } });
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.track.as_ref().unwrap().title, "B");
    assert_eq!(status.queue_pos, Some(1));
    let queue = c.queue_snapshot().unwrap();
    let titles: Vec<&str> = queue.items.iter().map(|i| i.track.title.as_str()).collect();
    assert_eq!(titles, vec!["C", "B"]);
    assert!(queue.items[1].current);
    let error = expect_rpc_err(c.request(RpcCommand::Queue {
        action: QueueAction::Move { from: 0, to: 9 },
    }));
    assert_eq!(error.code, ErrorCode::NotFound);

    // jump to a queue entry
    ack(&mut c, RpcCommand::Queue { action: QueueAction::Play { index: 0 } });
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.track.as_ref().unwrap().title, "C");
    assert_eq!(status.queue_pos, Some(0));
    assert_eq!(status.state, PlaybackState::Playing);
    let error = expect_rpc_err(c.request(RpcCommand::Queue {
        action: QueueAction::Play { index: 5 },
    }));
    assert_eq!(error.code, ErrorCode::NotFound);

    // manual next/prev with history
    env.backend.clear_commands();
    play_paths(&mut c, &[a.clone(), b.clone(), c_path.clone()]);
    ack(&mut c, RpcCommand::Next);
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).track.unwrap().title, "B");
    ack(&mut c, RpcCommand::Next);
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).track.unwrap().title, "C");
    let end = ack(&mut c, RpcCommand::Next).unwrap();
    assert!(end.contains("end of queue"), "{end}");
    let stopped = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(stopped.state, PlaybackState::Stopped);
    assert_eq!(stopped.track.as_ref().unwrap().title, "C");
    assert_eq!(stopped.queue_len, 3);
    assert_eq!(stopped.queue_pos, Some(2));
    ack(&mut c, RpcCommand::Prev);
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).track.unwrap().title, "B");
    ack(&mut c, RpcCommand::Prev);
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).track.unwrap().title, "A");
    ack(&mut c, RpcCommand::Prev);
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).track.unwrap().title, "A");

    // mode preset + repeat preserve membership
    ack(&mut c, RpcCommand::Mode { preset: crate::core::Preset::Shuffle });
    let shuffled = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(shuffled.order, PlaybackOrder::Shuffle);
    assert!(shuffled.shuffle);
    assert_eq!(shuffled.queue_len, 3);
    ack(&mut c, RpcCommand::Mode { preset: crate::core::Preset::Seq });
    assert_eq!(expect_status(c.request(RpcCommand::Status { json: true })).order, PlaybackOrder::Seq);

    // set repeat (must not rebuild the queue order); current is A after Mode Seq
    let before = c.queue_snapshot().unwrap();
    let before_titles: Vec<String> = before.items.iter().map(|i| i.track.title.clone()).collect();
    ack(&mut c, RpcCommand::Repeat { repeat: Repeat::All });
    let after = c.queue_snapshot().unwrap();
    let after_titles: Vec<String> = after.items.iter().map(|i| i.track.title.clone()).collect();
    assert_eq!(after_titles, before_titles);
    assert_eq!(after.repeat, Repeat::All);
    assert_eq!(after.queue_pos, before.queue_pos);
    ack(&mut c, RpcCommand::Repeat { repeat: Repeat::Off });
    assert_eq!(c.queue_snapshot().unwrap().repeat, Repeat::Off);

    // clear stops and empties; play then fails
    ack(&mut c, RpcCommand::Queue { action: QueueAction::Clear });
    let cleared = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(cleared.queue_len, 0);
    assert_eq!(cleared.queue_pos, None);
    assert_eq!(cleared.state, PlaybackState::Stopped);
    assert!(cleared.track.is_none());
    let error = expect_rpc_err(c.request(RpcCommand::Play { paths: vec![], autoplay: true }));
    assert_eq!(error.code, ErrorCode::InvalidState);

    // replace queue without autoplay (--replace-queue equivalent)
    ack(
        &mut c,
        RpcCommand::Play {
            paths: env.strings(&[a.clone(), b.clone()]),
            autoplay: false,
        },
    );
    let loaded = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(loaded.state, PlaybackState::Paused);
    assert_eq!(loaded.queue_len, 2);
    assert_eq!(loaded.queue_pos, Some(0));
    assert_eq!(loaded.track.as_ref().unwrap().title, "A");
    assert_eq!(loaded.position_ms, 0);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::Load { autoplay: false, .. }
    )));

    server.stop();
}

// ---------------------------------------------------------------------------
// Equalizer RPC (runtime wiring)
// ---------------------------------------------------------------------------

#[test]
fn set_equalizer_forwards_validated_snapshot_without_writing_config() {
    let env = env();
    let config = env.config(0, true, 10);
    let mut server = env.start("eq", config);
    let mut c = ctl(&env, "eq");
    env.backend.clear_commands();

    let dto = EqualizerDto {
        enabled: true,
        preset: "rock".into(),
        preamp_db: -1.5,
        bands_db: [3.0, 2.5, 1.5, 0.0, -1.0, -1.0, 0.5, 2.0, 3.0, 3.5],
    };
    let applied = c.set_equalizer(&dto).unwrap();
    assert_eq!(applied, dto);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::SetEqualizer(settings)
            if settings.enabled
                && settings.preset == crate::config::EqualizerPreset::Rock
                && settings.preamp_db == -1.5
                && settings.bands_db == dto.bands_db
    )));
    // Runtime-only: the daemon never persists the equalizer to config.toml.
    assert!(
        !env.paths.config_file().exists(),
        "set_equalizer must not write config.toml"
    );

    // Raw request returns the same typed result variant (echoed snapshot).
    match c
        .request(RpcCommand::SetEqualizer {
            equalizer: dto.clone(),
        })
        .unwrap()
    {
        RpcResult::Equalizer(value) => assert_eq!(value, dto),
        other => panic!("expected equalizer result, got {other:?}"),
    }

    // Invalid snapshots are rejected with invalid_argument before reaching
    // the backend (nothing is applied on the engine).
    env.backend.clear_commands();
    let invalid = [
        EqualizerDto {
            preset: "metal".into(),
            ..dto.clone()
        },
        EqualizerDto {
            preamp_db: 12.5,
            ..dto.clone()
        },
        EqualizerDto {
            preamp_db: -12.5,
            ..dto.clone()
        },
        EqualizerDto {
            bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -12.01],
            ..dto.clone()
        },
    ];
    for bad in invalid {
        let error = expect_rpc_err(c.request(RpcCommand::SetEqualizer {
            equalizer: bad.clone(),
        }));
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{bad:?}");
        assert_eq!(error.exit_code(), exit_code::USAGE);
        // The client helper surfaces the same RPC error.
        match c.set_equalizer(&bad) {
            Err(ClientError::Rpc(error)) => {
                assert_eq!(error.code, ErrorCode::InvalidArgument, "{bad:?}");
            }
            other => panic!("expected RPC error, got {other:?}"),
        }
    }
    assert!(
        !env.backend
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, BackendCommand::SetEqualizer(_))),
        "invalid equalizer requests must not reach the backend"
    );
    assert!(!env.paths.config_file().exists());

    // The session stays healthy after rejected requests.
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Stopped);
    server.stop();
}

// ---------------------------------------------------------------------------
// Natural end / repeat / backend events
// ---------------------------------------------------------------------------

#[test]
fn natural_end_respects_repeat_and_backend_events() {
    let env = env();
    let a = env.track("a.flac", "A", 5000);
    let b = env.track("b.flac", "B", 6000);
    let config = env.config(0, true, 10);
    let mut server = env.start("default", config);
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a, b]);
    let events = server.backend_events();

    // position updates are clamped, persisted (dirty) and broadcast
    assert!(events.send(BackendEvent::Position { position_ms: 1234 }));
    let status = wait_for_status(&mut c, Duration::from_secs(2), |s| s.position_ms == 1234)
        .expect("position update");
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.track.as_ref().unwrap().title, "A");

    events.send(BackendEvent::Position { position_ms: 99_999 });
    let status = wait_for_status(&mut c, Duration::from_secs(2), |s| s.position_ms == 5000)
        .expect("position clamped to duration");
    assert_eq!(status.track.unwrap().title, "A");

    // repeat one: natural end replays the current track from zero
    ack(&mut c, RpcCommand::Repeat { repeat: Repeat::One });
    events.send(BackendEvent::Ended);
    let status = wait_for_status(&mut c, Duration::from_secs(2), |s| {
        s.track.as_ref().map(|t| t.title.as_str()) == Some("A") && s.position_ms == 0
    })
    .expect("repeat one replays A");
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.repeat, Repeat::One);

    // repeat all: advances then wraps
    ack(&mut c, RpcCommand::Repeat { repeat: Repeat::All });
    events.send(BackendEvent::Ended);
    let status = wait_for_status(&mut c, Duration::from_secs(2), |s| {
        s.track.as_ref().map(|t| t.title.as_str()) == Some("B")
    })
    .expect("advance to B");
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_pos, Some(1));
    events.send(BackendEvent::Ended);
    let status = wait_for_status(&mut c, Duration::from_secs(2), |s| {
        s.track.as_ref().map(|t| t.title.as_str()) == Some("A")
    })
    .expect("wrap to A");
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_pos, Some(0));

    // repeat off: stops after the last track, keeps queue and current entry
    ack(&mut c, RpcCommand::Repeat { repeat: Repeat::Off });
    events.send(BackendEvent::Ended);
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| {
        s.track.as_ref().map(|t| t.title.as_str()) == Some("B")
    })
    .is_some());
    events.send(BackendEvent::Ended);
    let status = wait_for_status(&mut c, Duration::from_secs(2), |s| {
        s.state == PlaybackState::Stopped
    })
    .expect("stopped at end of queue");
    assert_eq!(status.track.as_ref().unwrap().title, "B");
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.position_ms, 0);
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Stop)));

    // stale Ended while stopped is ignored
    events.send(BackendEvent::Ended);
    thread::sleep(Duration::from_millis(80));
    assert_eq!(
        expect_status(c.request(RpcCommand::Status { json: true })).state,
        PlaybackState::Stopped
    );

    // backend errors / device changes surface as notices
    events.send(BackendEvent::Error {
        message: "decode failed".into(),
        track_error: true,
        path: None,
    });
    let notice = wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::Notice(n) if n.kind == NoticeKind::Error && n.message.contains("decode failed")
        )
    })
    .expect("error notice");
    assert_eq!(notice.v, PROTOCOL_VERSION);
    events.send(BackendEvent::DeviceChanged {
        name: "Speakers".into(),
    });
    assert!(wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::Notice(n) if n.kind == NoticeKind::Info && n.message.contains("Speakers")
        )
    })
    .is_some());

    server.stop();
}

// ---------------------------------------------------------------------------
// Library snapshot + library_updated event
// ---------------------------------------------------------------------------

#[test]
fn library_command_returns_empty_snapshot_and_set_roots_broadcasts_update() {
    let env = env();
    let roots = env.dir.path().join("music");
    fs::create_dir_all(&roots).unwrap();
    let config = env.config(0, true, 10);
    let mut server = env.start("library", config);
    let mut client = ui(&env, "library");

    // TestBackend (like PlaceholderBackend) has no tracks: empty snapshot.
    let view = client.library().unwrap();
    assert_eq!(view.session, "library");
    assert!(view.roots.is_empty());
    assert!(view.tracks.is_empty());
    assert!(!view.scanning);
    assert_eq!(view.errors, 0);
    assert_eq!(client.status().unwrap().queue_len, 0);
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { .. })));

    // SetLibraryRoots updates the snapshot and broadcasts library_updated.
    let _ = ack(
        &mut client,
        RpcCommand::SetLibraryRoots {
            paths: env.strings(&[roots.clone()]),
        },
    );
    let update = client
        .wait_for_library_update(Some(Duration::from_secs(2)))
        .expect("wait should not fail")
        .expect("library_updated event");
    assert_eq!(update.roots, env.strings(&[roots.clone()]));
    assert_eq!(update.track_count, 0);
    assert_eq!(update.errors, 0);
    assert!(!update.scanning);
    let view = client.library().unwrap();
    assert_eq!(view.roots, env.strings(&[roots]));
    assert!(view.tracks.is_empty());
    assert_eq!(client.status().unwrap().queue_len, 0);

    server.stop();
}

// ---------------------------------------------------------------------------
// Playback failure handling (§4.5 / §6.7)
// ---------------------------------------------------------------------------

fn track_error(path: &Path, reason: &str) -> BackendEvent {
    BackendEvent::Error {
        message: format!("playback error (open): {}: {reason}", path.display()),
        track_error: true,
        path: Some(path.to_path_buf()),
    }
}

fn notice_contains(event: &SessionEvent, needle: &str) -> bool {
    matches!(
        &event.kind,
        SessionEventKind::Notice(n) if n.message.contains(needle)
    )
}

#[test]
fn track_level_error_skips_current_and_output_error_does_not_advance() {
    let env = env();
    let a = env.track("a.flac", "A", 5000);
    let b = env.track("b.flac", "B", 5000);
    let config = env.config(0, true, 10);
    let mut server = env.start("skip", config);
    let mut client = ctl(&env, "skip");
    let events = server.backend_events();
    play_paths(&mut client, &[a.clone(), b.clone()]);
    assert_eq!(client.status().unwrap().track.unwrap().title, "A");

    // A preloaded successor failing is not the current track: notice only.
    env.backend.clear_commands();
    events.send(track_error(&b, "cannot open"));
    let notice = wait_for_event(&mut client, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Notice(n) if n.kind == NoticeKind::Error && n.message.contains("cannot open"))
    })
    .expect("preload error notice");
    assert_eq!(notice.v, PROTOCOL_VERSION);
    thread::sleep(Duration::from_millis(60));
    let status = client.status().unwrap();
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.track.as_ref().unwrap().title, "A");
    assert_eq!(status.queue_pos, Some(0));
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { .. })));

    // Output device failure: notice only, never skips the queue.
    env.backend.clear_commands();
    events.send(BackendEvent::Error {
        message: "audio error (output): device lost".into(),
        track_error: false,
        path: None,
    });
    assert!(wait_for_event(&mut client, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Notice(n) if n.kind == NoticeKind::Error && n.message.contains("device lost"))
    })
    .is_some());
    thread::sleep(Duration::from_millis(60));
    let status = client.status().unwrap();
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.track.as_ref().unwrap().title, "A");
    assert_eq!(status.queue_pos, Some(0));
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { .. })));

    // Track-level failure of the current track: notify and advance to B.
    env.backend.clear_commands();
    events.send(track_error(&a, "bad frame"));
    assert!(wait_for_event(&mut client, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Notice(n) if n.kind == NoticeKind::Error && n.message.contains("bad frame"))
    })
    .is_some());
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| {
        s.track.as_ref().map(|t| t.title.as_str()) == Some("B")
    })
    .expect("advanced to B");
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.queue_len, 2);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::Load { track, autoplay: true, .. } if track.path == b
    )));

    server.stop();
}

#[test]
fn all_bad_queue_stops_after_bounded_consecutive_failures() {
    let env = env();
    let a = env.track("a.flac", "A", 5000);
    let b = env.track("b.flac", "B", 5000);
    let c = env.track("c.flac", "C", 5000);
    let config = env.config(0, true, 10);
    let mut server = env.start("allbad", config);
    let mut client = ctl(&env, "allbad");
    let mut ui = ui(&env, "allbad");
    let events = server.backend_events();
    play_paths(&mut client, &[a.clone(), b.clone(), c.clone()]);

    // 1) A fails -> notice + advance to B (streak 1 < queue len 3)
    events.send(track_error(&a, "cannot open a"));
    assert!(
        wait_for_event(&mut ui, Duration::from_secs(2), |event| {
            notice_contains(event, "cannot open a")
        })
        .is_some()
    );
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| s.queue_pos == Some(1))
        .expect("advance to B");
    assert_eq!(status.state, PlaybackState::Playing);

    // 2) B fails -> advance to C (streak 2 < 3)
    events.send(track_error(&b, "cannot open b"));
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| s.queue_pos == Some(2))
        .expect("advance to C");
    assert_eq!(status.state, PlaybackState::Playing);

    // 3) C fails -> streak 3 == len -> stop, keep queue, no further Load
    env.backend.clear_commands();
    events.send(track_error(&c, "cannot open c"));
    assert!(wait_for_event(&mut ui, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Notice(n) if n.kind == NoticeKind::Error && n.message.contains("cannot open c"))
    })
    .is_some());
    assert!(wait_for_event(&mut ui, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Notice(n) if n.kind == NoticeKind::Warning && n.message.contains("consecutive"))
    })
    .is_some());
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| {
        s.state == PlaybackState::Stopped
    })
    .expect("stopped after bounded failures");
    assert_eq!(status.track.as_ref().unwrap().title, "C");
    assert_eq!(status.queue_len, 3);
    assert_eq!(status.queue_pos, Some(2));
    assert_eq!(status.position_ms, 0);
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { .. })));
    assert!(env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Stop)));

    server.stop();
}

#[test]
fn repeat_one_failure_skips_forward_and_never_reloads_the_bad_track() {
    let env = env();
    let a = env.track("a.flac", "A", 5000);
    let b = env.track("b.flac", "B", 5000);
    let config = env.config(0, true, 10);
    let mut server = env.start("repeatbad", config);
    let mut client = ctl(&env, "repeatbad");
    let events = server.backend_events();
    play_paths(&mut client, &[a.clone(), b.clone()]);
    ack(&mut client, RpcCommand::Repeat { repeat: Repeat::One });

    // A fails with repeat=one: skip forward to B instead of replaying A.
    env.backend.clear_commands();
    events.send(track_error(&a, "cannot open a"));
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| s.queue_pos == Some(1))
        .expect("skipped to B");
    assert_eq!(status.state, PlaybackState::Playing);
    assert!(env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { track, .. } if track.path == b)));
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { track, .. } if track.path == a)));

    // B fails at the end under repeat=one: stop, never replay B.
    env.backend.clear_commands();
    events.send(track_error(&b, "cannot open b"));
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| {
        s.state == PlaybackState::Stopped
    })
    .expect("stopped at queue end under repeat=one");
    assert_eq!(status.queue_pos, Some(1));
    assert!(env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Stop)));
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { .. })));

    // Single-track queue with repeat=one: one failure stops immediately.
    play_paths(&mut client, &[b.clone()]);
    ack(&mut client, RpcCommand::Repeat { repeat: Repeat::One });
    env.backend.clear_commands();
    events.send(track_error(&b, "cannot open b again"));
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| {
        s.state == PlaybackState::Stopped
    })
    .expect("single bad track stops");
    assert_eq!(status.queue_len, 1);
    assert!(!env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { .. })));
    assert!(env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Stop)));

    server.stop();
}

#[test]
fn started_event_resets_consecutive_failure_streak() {
    let env = env();
    let a = env.track("a.flac", "A", 5000);
    let b = env.track("b.flac", "B", 5000);
    let config = env.config(0, true, 10);
    let mut server = env.start("reset", config);
    let mut client = ctl(&env, "reset");
    let events = server.backend_events();
    play_paths(&mut client, &[a.clone(), b.clone()]);
    ack(&mut client, RpcCommand::Repeat { repeat: Repeat::All });

    // A fails -> B (streak 1 < len 2)
    events.send(track_error(&a, "fail a"));
    assert!(wait_for_status(&mut client, Duration::from_secs(2), |s| s.queue_pos == Some(1))
        .is_some());

    // B becomes audible: streak resets to 0.
    events.send(BackendEvent::Started { path: b.clone() });
    thread::sleep(Duration::from_millis(50));

    // B fails: streak is 1 (< 2) -> repeat=all wraps to A and keeps playing.
    // Without the Started reset it would be 2 >= 2 and stop.
    env.backend.clear_commands();
    events.send(track_error(&b, "fail b"));
    let status = wait_for_status(&mut client, Duration::from_secs(2), |s| s.queue_pos == Some(0))
        .expect("wrapped to A after reset");
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.repeat, Repeat::All);
    assert!(env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { track, .. } if track.path == a)));

    server.stop();
}

// ---------------------------------------------------------------------------
// Lifecycle: idle exit, background=false, quit, signals
// ---------------------------------------------------------------------------

#[test]
fn idle_exit_requires_no_ui_and_not_playing() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let config = env.config(1, true, 10);
    let mut server = env.start("default", config);
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a.clone()]);

    // attach a UI then detach it; playback continues (background=true)
    let ui_client = ui(&env, "default");
    assert_eq!(ui_client.hello().status.ui_clients, 1);
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.ui_clients == 1).is_some());
    drop(ui_client);
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.ui_clients == 0).is_some());

    // record an audible position so the exit snapshot carries it
    assert!(server
        .backend_events()
        .send(BackendEvent::Position { position_ms: 4200 }));
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.position_ms == 4200).is_some());

    // playing with no UI never idle-exits
    thread::sleep(Duration::from_millis(1300));
    assert!(!server.is_stopped(), "playing session must not idle-exit");
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.position_ms, 4200);

    // paused with no UI: exits after idle_exit_secs, saving state
    ack(&mut c, RpcCommand::Pause);
    let exited = wait_until(Duration::from_secs(4), || server.is_stopped());
    assert!(exited, "paused session with no UI should idle-exit");
    server.stop();
    assert_eq!(server.exit_reason(), Some(ShutdownReason::Idle));
    assert!(!env.paths.session_socket("default").exists());
    assert!(!env.paths.session_lock("default").exists());

    let snapshot = snapshot_of(&env, "default").expect("idle exit must save the snapshot");
    assert_eq!(snapshot.version, SNAPSHOT_VERSION);
    assert_eq!(snapshot.queue, vec![env.path_string(&a)]);
    assert_eq!(snapshot.now.as_deref(), Some(env.path_string(&a).as_str()));
    assert_eq!(snapshot.queue_pos, Some(0));
    assert_eq!(snapshot.position_ms, 4200);
    assert_eq!(snapshot.volume, 70, "default [playback] volume is 70");
    assert!(!snapshot.updated_at.is_empty());
}

#[test]
fn idle_exit_waits_for_ui_and_zero_means_never() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let config = env.config(1, true, 10);
    let mut server = env.start("default", config);
    // Use the UI client itself to drive commands.
    let mut ui_client = ui(&env, "default");
    play_paths(&mut ui_client, &[a]);
    ack(&mut ui_client, RpcCommand::Pause);

    // paused with a UI attached: must stay alive past the idle timeout
    thread::sleep(Duration::from_millis(1400));
    assert!(!server.is_stopped(), "attached UI must prevent idle exit");
    assert_eq!(
        expect_status(ui_client.request(RpcCommand::Status { json: true })).state,
        PlaybackState::Paused
    );

    // detaching the UI starts the idle countdown -> exits and saves
    drop(ui_client);
    assert!(wait_until(Duration::from_secs(4), || server.is_stopped()));
    server.stop();
    assert_eq!(server.exit_reason(), Some(ShutdownReason::Idle));
    assert!(snapshot_of(&env, "default").is_some());

    // idle_exit_secs = 0 never auto-exits (ctl-only, stopped, no UI at all)
    let mut config0 = env.config(0, true, 10);
    config0.session.idle_exit_secs = 0;
    let mut forever = env.start("forever", config0);
    thread::sleep(Duration::from_millis(1200));
    assert!(!forever.is_stopped(), "idle_exit_secs = 0 must never auto-exit");
    let mut c = ctl(&env, "forever");
    assert_eq!(
        expect_status(c.request(RpcCommand::Status { json: true })).state,
        PlaybackState::Stopped
    );
    drop(c);
    forever.stop();
    assert_eq!(forever.exit_reason(), Some(ShutdownReason::StopRequested));
}

#[test]
fn background_false_ui_detach_stops_playback_and_ends_session() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let b = env.track("b.flac", "B", 30_000);
    let config = env.config(0, false, 10);
    let mut server = env.start("default", config);
    let ui_client = ui(&env, "default");
    assert!(!ui_client.hello().background);
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a.clone(), b]);
    assert!(server
        .backend_events()
        .send(BackendEvent::Position { position_ms: 3000 }));
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.position_ms == 3000).is_some());

    // with the UI attached the session stays alive
    thread::sleep(Duration::from_millis(250));
    assert!(!server.is_stopped());

    // closing the UI stops playback and ends the session (old behaviour)
    drop(ui_client);
    assert!(
        wait_until(Duration::from_secs(4), || server.is_stopped()),
        "background=false must end the session when the last UI detaches"
    );
    server.stop();
    assert_eq!(server.exit_reason(), Some(ShutdownReason::BackgroundOff));
    assert!(!env.paths.session_socket("default").exists());
    assert!(!env.paths.session_lock("default").exists());
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Shutdown)));

    let snapshot = snapshot_of(&env, "default").expect("background-off exit saves state");
    assert_eq!(snapshot.queue.len(), 2);
    assert_eq!(snapshot.queue_pos, Some(0));
    assert_eq!(snapshot.now.as_deref(), Some(env.path_string(&a).as_str()));
    assert_eq!(snapshot.position_ms, 3000, "the stopped position is preserved for resume");
}

#[test]
fn quit_saves_snapshot_cleans_up_and_broadcasts_shutdown() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let b = env.track("b.flac", "B", 30_000);
    let config = env.config(0, true, 10);
    let mut server = env.start("default", config);
    let mut ui_client = ui(&env, "default");
    let mut c = ctl(&env, "default");

    play_paths(&mut c, &[a.clone(), b.clone()]);
    ack(&mut c, RpcCommand::Mode { preset: crate::core::Preset::Shuffle });
    ack(&mut c, RpcCommand::Repeat { repeat: Repeat::All });
    ack(&mut c, RpcCommand::Volume { value: VolumeSpec::set(37) });
    ack(&mut c, RpcCommand::Mute { state: MuteSpec::On });
    ack(&mut c, RpcCommand::Seek { target: SeekSpec::absolute(2500) });
    let before = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(before.state, PlaybackState::Playing);
    assert_eq!(before.position_ms, 2500);
    let ack_message = c.request_ack(RpcCommand::Quit { all: false }).unwrap();
    assert!(ack_message.is_some());

    // both clients are told the session is shutting down
    let shutdown = wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Shutdown { reason: Some(ShutdownReason::Quit) })
    })
    .expect("ctl shutdown event");
    assert_eq!(shutdown.event_name(), "shutdown");
    assert!(wait_for_event(&mut ui_client, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::Shutdown { reason: Some(ShutdownReason::Quit) })
    })
    .is_some());

    assert!(wait_until(Duration::from_secs(3), || server.is_stopped()));
    server.stop();
    assert_eq!(server.exit_reason(), Some(ShutdownReason::Quit));
    assert!(!env.paths.session_socket("default").exists());
    assert!(!env.paths.session_lock("default").exists());

    let snapshot = snapshot_of(&env, "default").expect("quit saves a snapshot");
    assert_eq!(snapshot.version, SNAPSHOT_VERSION);
    assert_eq!(snapshot.queue.len(), 2);
    assert_eq!(snapshot.queue_pos, before.queue_pos);
    assert_eq!(snapshot.now, before.track.map(|t| t.path));
    assert_eq!(snapshot.position_ms, 2500);
    assert_eq!(snapshot.volume, 37);
    assert!(snapshot.muted);
    assert_eq!(snapshot.order, PlaybackOrder::Shuffle);
    assert_eq!(snapshot.repeat, Repeat::All);
    assert!(snapshot.updated_at.ends_with('Z'), "{}", snapshot.updated_at);
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Shutdown)));

    // dropping clients after shutdown is safe
    drop(c);
    drop(ui_client);

    // a fresh server on the same session starts paused from this snapshot
    let mut restarted = env.start("default", env.config(0, true, 10));
    let mut c2 = ctl(&env, "default");
    let restored = expect_status(c2.request(RpcCommand::Status { json: true }));
    assert_eq!(restored.state, PlaybackState::Paused);
    assert_eq!(restored.position_ms, 2500);
    assert_eq!(restored.volume, 37);
    assert!(restored.muted);
    assert_eq!(restored.order, PlaybackOrder::Shuffle);
    assert_eq!(restored.repeat, Repeat::All);
    assert_eq!(restored.queue_len, 2);
    restarted.stop();
}

#[test]
fn signal_policy_saves_on_term_and_ignores_int_hup() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let config = env.config(0, true, 10);
    let mut server = env.start("default", config);
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a.clone()]);
    assert!(server
        .backend_events()
        .send(BackendEvent::Position { position_ms: 1500 }));
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.position_ms == 1500).is_some());

    assert_eq!(server.handle_signal(libc::SIGINT), SignalOutcome::Ignored);
    assert_eq!(server.handle_signal(libc::SIGHUP), SignalOutcome::Ignored);
    assert_eq!(server.handle_signal(libc::SIGUSR1), SignalOutcome::Unknown);
    thread::sleep(Duration::from_millis(150));
    assert!(!server.is_stopped(), "SIGINT/SIGHUP must not stop the session");
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.position_ms, 1500);

    assert_eq!(server.handle_signal(libc::SIGTERM), SignalOutcome::ShutdownRequested);
    assert!(wait_until(Duration::from_secs(3), || server.is_stopped()));
    server.stop();
    assert_eq!(server.exit_reason(), Some(ShutdownReason::Signal));
    assert!(!env.paths.session_socket("default").exists());
    assert!(!env.paths.session_lock("default").exists());
    let snapshot = snapshot_of(&env, "default").expect("SIGTERM saves the snapshot");
    assert_eq!(snapshot.position_ms, 1500);
    assert_eq!(snapshot.now.as_deref(), Some(env.path_string(&a).as_str()));
    assert!(env.backend.has_command(|cmd| matches!(cmd, BackendCommand::Shutdown)));
}

// ---------------------------------------------------------------------------
// Snapshot persistence, restore and corruption tolerance
// ---------------------------------------------------------------------------

#[test]
fn snapshot_restore_prunes_missing_files_and_clamps_position() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let b = env.track("b.flac", "B", 5_000);
    let c = env.track("c.flac", "C", 8_000);
    let snapshot = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        library_roots: vec!["/Users/me/Music".into()],
        queue: env.strings(&[a.clone(), b.clone(), c.clone()]),
        queue_pos: Some(1),
        order: PlaybackOrder::Rev,
        repeat: Repeat::All,
        now: Some(env.path_string(&b)),
        position_ms: 99_999,
        volume: 65,
        muted: true,
        updated_at: "2026-12-24T23:00:00Z".into(),
        remote_tracks: Default::default(),
    };
    write_snapshot(&env, "restore", &snapshot);
    fs::remove_file(&c).unwrap();

    let mut server = env.start("restore", env.config(0, true, 10));
    let notices = server.startup_notices().to_vec();
    assert!(
        notices.iter().any(|n| n.kind == NoticeKind::MissingFiles && n.message.contains("1 missing")),
        "{notices:?}"
    );
    assert!(
        notices.iter().any(|n| n.kind == NoticeKind::Warning && n.message.contains("clamped")),
        "{notices:?}"
    );

    let mut ctl_client = ctl(&env, "restore");
    // the first attached client receives the pending startup notices
    let first = ctl_client.next_event(Some(Duration::from_secs(1))).unwrap().unwrap();
    assert!(matches!(
        &first.kind,
        SessionEventKind::Notice(n) if n.kind == NoticeKind::MissingFiles || n.kind == NoticeKind::Warning
    ));

    let status = expect_status(ctl_client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Paused, "restore defaults to paused");
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.track.as_ref().unwrap().title, "B");
    assert_eq!(status.position_ms, 5000, "position clamped to track duration");
    assert_eq!(status.volume, 65);
    assert!(status.muted);
    assert_eq!(status.order, PlaybackOrder::Rev);
    assert_eq!(status.repeat, Repeat::All);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::Load { track, position_ms: 5000, autoplay: false } if track.title == "B"
    )));
    let queue = ctl_client.queue_snapshot().unwrap();
    let titles: Vec<&str> = queue.items.iter().map(|i| i.track.title.as_str()).collect();
    assert_eq!(titles, vec!["A", "B"]);
    drop(ctl_client);

    // restored library roots are persisted again on the next save
    server.stop();
    let saved = snapshot_of(&env, "restore").unwrap();
    assert_eq!(saved.library_roots, vec!["/Users/me/Music".to_string()]);
    assert_eq!(saved.position_ms, 5000);
    assert_eq!(saved.volume, 65);
    assert!(saved.muted);
    assert_eq!(saved.order, PlaybackOrder::Rev);
    assert_eq!(saved.repeat, Repeat::All);
    assert_eq!(saved.queue.len(), 2);
}

#[test]
fn snapshot_restore_handles_missing_current_autoplay_and_disabled_resume() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let b = env.track("b.flac", "B", 5_000);
    let c = env.track("c.flac", "C", 8_000);

    // 1. current track missing and it was the last entry -> nothing selected
    let snapshot = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        library_roots: vec![],
        queue: env.strings(&[a.clone(), b.clone(), c.clone()]),
        queue_pos: Some(2),
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        now: Some(env.path_string(&c)),
        position_ms: 4000,
        volume: 70,
        muted: false,
        updated_at: String::new(),
        remote_tracks: Default::default(),
    };
    write_snapshot(&env, "missing_now", &snapshot);
    fs::remove_file(&c).unwrap();
    let mut server = env.start("missing_now", env.config(0, true, 10));
    assert!(server.startup_notices().iter().any(|n| {
        n.kind == NoticeKind::MissingFiles && n.message.contains("previously playing track is missing")
    }));
    let mut client = ctl(&env, "missing_now");
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Stopped);
    assert!(status.track.is_none());
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, None);
    assert_eq!(status.position_ms, 0);
    drop(client);
    server.stop();

    // 2. restore_playback=true resumes playing at the saved position
    let c = env.file("c.flac");
    env.backend.add(&c, "C", "", "", 8_000);
    let autoplay_snapshot = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        library_roots: vec![],
        queue: env.strings(&[a.clone(), b.clone()]),
        queue_pos: Some(0),
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        now: Some(env.path_string(&a)),
        position_ms: 3000,
        volume: 55,
        muted: false,
        updated_at: String::new(),
        remote_tracks: Default::default(),
    };
    write_snapshot(&env, "autoplay", &autoplay_snapshot);
    let mut config = env.config(0, true, 10);
    config.playback.restore_playback = true;
    let mut server = env.start("autoplay", config);
    let mut client = ctl(&env, "autoplay");
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.position_ms, 3000);
    assert_eq!(status.track.as_ref().unwrap().title, "A");
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::Load { track, position_ms: 3000, autoplay: true } if track.title == "A"
    )));
    drop(client);
    server.stop();

    // 3. playback.resume = false ignores the snapshot entirely
    let resume_snapshot = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        library_roots: vec![],
        queue: env.strings(&[a.clone(), b.clone()]),
        queue_pos: Some(0),
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        now: Some(env.path_string(&a)),
        position_ms: 4000,
        volume: 42,
        muted: true,
        updated_at: String::new(),
        remote_tracks: Default::default(),
    };
    write_snapshot(&env, "noresume", &resume_snapshot);
    let mut config = env.config(0, true, 10);
    config.playback.resume = false;
    let mut server = env.start("noresume", config);
    let mut client = ctl(&env, "noresume");
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Stopped);
    assert_eq!(status.queue_len, 0);
    assert_eq!(status.volume, 70, "default [playback] volume is 70");
    assert!(!status.muted);
    assert!(server.startup_notices().is_empty());
    drop(client);
    server.stop();
    // the ignored snapshot was not backed up by resume=false
    assert!(snapshot_of(&env, "noresume").is_some());

    // 4. --no-restore (restore=false) ignores the snapshot even with resume=true
    write_snapshot(&env, "norestore", &resume_snapshot);
    let options = ServerOptions::new(env.paths.clone(), "norestore", env.config(0, true, 10))
        .with_restore(false);
    let mut server = env.start_with(options);
    let mut client = ctl(&env, "norestore");
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Stopped);
    assert_eq!(status.queue_len, 0);
    assert_eq!(status.volume, 70, "default [playback] volume is 70");
    assert!(server.startup_notices().is_empty());
    drop(client);
    server.stop();
}

#[test]
fn corrupt_or_old_snapshot_is_backed_up_and_session_still_starts() {
    let env = env();
    let state_path = env.paths.session_state("default");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    fs::write(&state_path, b"{ this is not json").unwrap();

    let mut server = env.start("default", env.config(0, true, 10));
    let backup = super::snapshot::snapshot_backup_path(&state_path);
    assert!(backup.exists(), "corrupt snapshot should be moved aside");
    assert!(!state_path.exists());
    assert_eq!(fs::read(&backup).unwrap(), b"{ this is not json");
    assert!(server.startup_notices().iter().any(|n| {
        n.kind == NoticeKind::Warning && n.message.contains("ignored previous session state")
    }));

    let mut client = ctl(&env, "default");
    // first attached client gets the notice event right after hello_ok
    let event = client.next_event(Some(Duration::from_secs(1))).unwrap().unwrap();
    match event.kind {
        SessionEventKind::Notice(notice) => {
            assert_eq!(notice.kind, NoticeKind::Warning);
            assert!(notice.message.contains("corrupt"), "{}", notice.message);
        }
        other => panic!("expected notice, got {other:?}"),
    }
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Stopped);
    assert_eq!(status.queue_len, 0);
    assert_eq!(status.volume, 70, "default [playback] volume is 70");
    drop(client);
    server.stop();

    // old/unsupported version is also backed up and ignored
    let old = SessionSnapshot::new(PlaybackOrder::Seq, Repeat::Off, 55);
    let mut old_value = serde_json::to_value(&old).unwrap();
    old_value["version"] = serde_json::json!(0);
    fs::write(&state_path, serde_json::to_vec(&old_value).unwrap()).unwrap();
    let mut server = env.start("default", env.config(0, true, 10));
    assert!(server
        .startup_notices()
        .iter()
        .any(|n| n.kind == NoticeKind::Warning && n.message.contains("unsupported snapshot version 0")));
    assert!(backup.exists());
    assert!(!state_path.exists());
    let mut client = ctl(&env, "default");
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.volume, 70, "default [playback] volume is 70");
    drop(client);
    server.stop();
}

#[test]
fn debounced_and_periodic_autosave_write_snapshots() {
    // debounce: a change is persisted quickly even with a long autosave period
    let env1 = env();
    let a = env1.track("a.flac", "A", 10_000);
    let mut server = env1.start("debounce", env1.config(0, true, 60));
    let state_path = env1.paths.session_state("debounce");
    assert!(!state_path.exists(), "clean fresh session should not have saved yet");
    let mut c = ctl(&env1, "debounce");
    play_paths(&mut c, &[a.clone()]);
    assert!(
        wait_until(Duration::from_millis(1500), || snapshot_of(&env1, "debounce").is_some()),
        "debounced save should write the snapshot"
    );
    let snap = snapshot_of(&env1, "debounce").unwrap();
    assert_eq!(snap.now.as_deref(), Some(env1.path_string(&a).as_str()));
    assert_eq!(snap.volume, 70, "default [playback] volume is 70");

    ack(&mut c, RpcCommand::Volume { value: VolumeSpec::set(45) });
    assert!(
        wait_until(Duration::from_millis(1500), || {
            snapshot_of(&env1, "debounce").map(|s| s.volume) == Some(45)
        }),
        "volume change should be persisted by the debounce timer"
    );
    drop(c);
    server.stop();

    // periodic autosave writes even without any state change
    let env2 = env();
    let mut server2 = env2.start("periodic", env2.config(0, true, 1));
    let state_path2 = env2.paths.session_state("periodic");
    assert!(
        wait_until(Duration::from_millis(2500), || state_path2.exists()),
        "periodic autosave should write the snapshot"
    );
    let snap = snapshot_of(&env2, "periodic").unwrap();
    assert_eq!(snap.version, SNAPSHOT_VERSION);
    assert_eq!(snap.volume, 70, "default [playback] volume is 70");
    assert!(snap.queue.is_empty());
    server2.stop();
}

// ---------------------------------------------------------------------------
// Multi-session isolation + discovery
// ---------------------------------------------------------------------------

#[test]
fn multi_session_isolation_and_sessions_command() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let b = env.track("b.flac", "B", 30_000);
    let config = env.config(0, true, 10);
    let mut alpha = env.start("alpha", config.clone());
    let mut beta = env.start("beta", config);

    let mut ctl_a = ctl(&env, "alpha");
    let mut ctl_b = ctl(&env, "beta");
    assert_eq!(ctl_a.hello().session, "alpha");
    assert_eq!(ctl_b.hello().session, "beta");

    play_paths(&mut ctl_a, &[a.clone()]);
    ack(&mut ctl_a, RpcCommand::Volume { value: VolumeSpec::set(33) });
    play_paths(&mut ctl_b, &[b.clone()]);
    ack(&mut ctl_b, RpcCommand::Volume { value: VolumeSpec::set(55) });
    ack(&mut ctl_b, RpcCommand::Mute { state: MuteSpec::On });
    assert!(beta
        .backend_events()
        .send(BackendEvent::Position { position_ms: 2222 }));
    assert!(wait_for_status(&mut ctl_b, Duration::from_secs(2), |s| s.position_ms == 2222).is_some());

    let sa = expect_status(ctl_a.request(RpcCommand::Status { json: true }));
    let sb = expect_status(ctl_b.request(RpcCommand::Status { json: true }));
    assert_eq!(sa.session, "alpha");
    assert_eq!(sa.track.as_ref().unwrap().title, "A");
    assert_eq!(sa.volume, 33);
    assert!(!sa.muted);
    assert_eq!(sa.queue_len, 1);
    assert_eq!(sa.position_ms, 0);
    assert_eq!(sb.session, "beta");
    assert_eq!(sb.track.as_ref().unwrap().title, "B");
    assert_eq!(sb.volume, 55);
    assert!(sb.muted);
    assert_eq!(sb.position_ms, 2222);

    // changing one session does not affect the other
    ack(&mut ctl_a, RpcCommand::Volume { value: VolumeSpec::set(77) });
    assert_eq!(
        expect_status(ctl_b.request(RpcCommand::Status { json: true })).volume,
        55
    );

    // distinct socket / lock / snapshot files
    assert!(env.paths.session_socket("alpha").exists());
    assert!(env.paths.session_socket("beta").exists());
    assert!(env.paths.session_lock("alpha").exists());
    assert!(env.paths.session_lock("beta").exists());
    assert_ne!(env.paths.session_socket("alpha"), env.paths.session_socket("beta"));

    // attach a UI to alpha only; sessions list reports both with ui_clients
    let ui_a = ui(&env, "alpha");
    let listed = list_sessions(&env.paths);
    let names: Vec<&str> = listed.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    let info_a = &listed[0];
    assert_eq!(info_a.pid, alpha.pid());
    assert_eq!(info_a.state, PlaybackState::Playing);
    assert_eq!(info_a.now.as_deref(), Some(env.path_string(&a).as_str()));
    assert_eq!(info_a.queue_len, 1);
    assert_eq!(info_a.position_ms, 0);
    assert_eq!(info_a.ui_clients, 1);
    let info_b = &listed[1];
    assert_eq!(info_b.pid, beta.pid());
    assert_eq!(info_b.state, PlaybackState::Playing);
    assert_eq!(info_b.now.as_deref(), Some(env.path_string(&b).as_str()));
    assert_eq!(info_b.position_ms, 2222);
    assert_eq!(info_b.queue_len, 1);
    assert_eq!(info_b.ui_clients, 0);

    // the sessions RPC command returns the same discovery result
    match ctl_a.request(RpcCommand::Sessions { json: true }).unwrap() {
        RpcResult::Sessions { sessions } => {
            let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(names, vec!["alpha", "beta"]);
        }
        other => panic!("expected sessions result, got {other:?}"),
    }

    // a stale ghost socket is not listed
    let ghost = env.paths.session_socket("ghost");
    let stale = UnixListener::bind(&ghost).unwrap();
    drop(stale);
    assert_eq!(list_sessions(&env.paths).len(), 2);
    fs::remove_file(&ghost).unwrap();

    // stopping alpha leaves beta untouched
    drop(ui_a);
    drop(ctl_a);
    alpha.stop();
    assert!(!env.paths.session_socket("alpha").exists());
    assert!(!env.paths.session_lock("alpha").exists());
    assert!(snapshot_of(&env, "alpha").is_some());
    assert!(env.paths.session_socket("beta").exists());
    let remaining = list_sessions(&env.paths);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "beta");
    let sb = expect_status(ctl_b.request(RpcCommand::Status { json: true }));
    assert_eq!(sb.state, PlaybackState::Playing);
    assert_eq!(sb.volume, 55);
    drop(ctl_b);
    beta.stop();
    assert!(list_sessions(&env.paths).is_empty());

    // quit --all ends every session
    let mut gamma = env.start("gamma", env.config(0, true, 10));
    let mut delta = env.start("delta", env.config(0, true, 10));
    let mut ctl_gamma = ctl(&env, "gamma");
    ack(&mut ctl_gamma, RpcCommand::Quit { all: true });
    assert!(wait_until(Duration::from_secs(4), || {
        gamma.is_stopped() && delta.is_stopped()
    }));
    gamma.stop();
    delta.stop();
    assert!(!env.paths.session_socket("gamma").exists());
    assert!(!env.paths.session_socket("delta").exists());
    assert_eq!(gamma.exit_reason(), Some(ShutdownReason::Quit));
    assert_eq!(delta.exit_reason(), Some(ShutdownReason::Quit));
}

// ---------------------------------------------------------------------------
// Playlists through RPC
// ---------------------------------------------------------------------------

#[test]
fn playlist_commands_through_rpc() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let b = env.track("b.flac", "B", 20_000);
    env.backend.add(&a, "A", "Artist", "Album", 222_000);
    let mut server = env.start("default", env.config(0, true, 10));
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a.clone(), b.clone()]);

    // save the current queue
    let message = ack(
        &mut c,
        RpcCommand::Playlist {
            action: PlaylistAction::Save {
                name: "mix".into(),
                force: false,
                from_library: false,
            },
        },
    )
    .unwrap();
    assert!(message.contains("2 track(s)"), "{message}");
    let file = env.paths.playlists_dir().join("mix.m3u8");
    assert!(file.exists());
    let body = fs::read_to_string(&file).unwrap();
    assert!(body.starts_with("#EXTM3U\n"), "{body}");
    assert!(body.contains("#EXTINF:222,Artist - A"), "{body}");
    assert!(body.contains(&env.path_string(&a)), "{body}");

    // overwrite refused without force
    let error = expect_rpc_err(c.request(RpcCommand::Playlist {
        action: PlaylistAction::Save {
            name: "mix".into(),
            force: false,
            from_library: false,
        },
    }));
    assert_eq!(error.code, ErrorCode::AlreadyExists);
    assert_eq!(error.exit_code(), exit_code::RUNTIME);
    ack(
        &mut c,
        RpcCommand::Playlist {
            action: PlaylistAction::Save {
                name: "mix".into(),
                force: true,
                from_library: false,
            },
        },
    );

    // list + show
    match c
        .request(RpcCommand::Playlist {
            action: PlaylistAction::List,
        })
        .unwrap()
    {
        RpcResult::PlaylistList { playlists } => {
            assert_eq!(playlists, vec![PlaylistInfo { name: "mix".into(), entries: 2 }]);
        }
        other => panic!("expected playlist list, got {other:?}"),
    }
    match c
        .request(RpcCommand::Playlist {
            action: PlaylistAction::Show { name: "mix".into() },
        })
        .unwrap()
    {
        RpcResult::PlaylistShow(detail) => {
            assert_eq!(detail.name, "mix");
            assert_eq!(detail.entries.len(), 2);
            assert_eq!(detail.missing, 0);
            assert!(detail.entries.iter().all(|e| e.exists));
            assert_eq!(detail.entries[0].title.as_deref(), Some("Artist - A"));
            assert_eq!(detail.entries[0].duration_ms, Some(222_000));
        }
        other => panic!("expected playlist show, got {other:?}"),
    }

    // missing playlist files are flagged and skipped when playing
    fs::remove_file(&b).unwrap();
    match c
        .request(RpcCommand::Playlist {
            action: PlaylistAction::Show { name: "mix".into() },
        })
        .unwrap()
    {
        RpcResult::PlaylistShow(detail) => {
            assert_eq!(detail.missing, 1);
            assert!(detail.entries[0].exists);
            assert!(!detail.entries[1].exists);
        }
        other => panic!("expected playlist show, got {other:?}"),
    }
    let message = ack(
        &mut c,
        RpcCommand::Playlist {
            action: PlaylistAction::Play { name: "mix".into() },
        },
    )
    .unwrap();
    assert!(message.contains("playing 1 track(s)"), "{message}");
    assert!(wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::Notice(n) if n.kind == NoticeKind::MissingFiles && n.message.contains("skipped 1 missing")
        )
    })
    .is_some());
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_len, 1);
    assert_eq!(status.track.as_ref().unwrap().title, "A");

    // errors
    let error = expect_rpc_err(c.request(RpcCommand::Playlist {
        action: PlaylistAction::Play { name: "nope".into() },
    }));
    assert_eq!(error.code, ErrorCode::NotFound);
    let error = expect_rpc_err(c.request(RpcCommand::Playlist {
        action: PlaylistAction::Save {
            name: "../escape".into(),
            force: true,
            from_library: false,
        },
    }));
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    // remove
    ack(
        &mut c,
        RpcCommand::Playlist {
            action: PlaylistAction::Remove { name: "mix".into() },
        },
    );
    assert!(!file.exists());
    let error = expect_rpc_err(c.request(RpcCommand::Playlist {
        action: PlaylistAction::Remove { name: "mix".into() },
    }));
    assert_eq!(error.code, ErrorCode::NotFound);
    match c
        .request(RpcCommand::Playlist {
            action: PlaylistAction::List,
        })
        .unwrap()
    {
        RpcResult::PlaylistList { playlists } => assert!(playlists.is_empty()),
        other => panic!("expected playlist list, got {other:?}"),
    }
    server.stop();
}

// ---------------------------------------------------------------------------
// Attach/detach does not disturb playback
// ---------------------------------------------------------------------------

#[test]
fn attach_detach_and_reconnect_keep_playback_position() {
    let env = env();
    let a = env.track("a.flac", "A", 30_000);
    let mut server = env.start("default", env.config(0, true, 10));
    let mut c = ctl(&env, "default");
    play_paths(&mut c, &[a.clone()]);
    assert!(server
        .backend_events()
        .send(BackendEvent::Position { position_ms: 7777 }));
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.position_ms == 7777).is_some());

    // attach UI while playing; it sees the current position
    let ui_client = ui(&env, "default");
    let hello = ui_client.hello().clone();
    assert_eq!(hello.status.state, PlaybackState::Playing);
    assert_eq!(hello.status.position_ms, 7777);
    assert_eq!(hello.status.queue_len, 1);
    assert_eq!(hello.status.ui_clients, 1);
    assert!(hello.background);
    drop(ui_client);

    // wait until the detach is processed; playback/position are unchanged
    assert!(wait_for_status(&mut c, Duration::from_secs(2), |s| s.ui_clients == 0).is_some());
    let status = expect_status(c.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.position_ms, 7777);

    // reconnecting sees the continuous state
    let ui2 = ui(&env, "default");
    assert_eq!(ui2.hello().status.state, PlaybackState::Playing);
    assert_eq!(ui2.hello().status.position_ms, 7777);
    assert_eq!(ui2.hello().status.ui_clients, 1);
    drop(ui2);
    server.stop();
}

// ---------------------------------------------------------------------------
// Launcher helpers
// ---------------------------------------------------------------------------

#[test]
fn ensure_daemon_detects_running_session_and_builds_detached_command() {
    let env = env();
    let mut server = env.start("default", env.config(0, true, 10));

    // already running: no spawn
    match ensure_daemon_session(
        &env.paths,
        "default",
        &[],
        Duration::from_millis(500),
    )
    .unwrap()
    {
        EnsureOutcome::AlreadyRunning => {}
        other => panic!("expected AlreadyRunning, got {other:?}"),
    }

    // invalid names are refused before spawning or binding
    match SessionServer::start(ServerOptions::new(
        env.paths.clone(),
        "bad/name",
        env.config(0, true, 10),
    )) {
        Err(ServerError::InvalidSessionName(message)) => {
            assert!(message.contains("invalid session name"))
        }
        Err(other) => panic!("expected InvalidSessionName, got {other:?}"),
        Ok(_) => panic!("expected InvalidSessionName, got a running server"),
    }
    match ensure_daemon_session(&env.paths, "bad/name", &[], Duration::from_millis(100)) {
        Err(SpawnError::InvalidSessionName(message)) => assert!(message.contains("invalid session name")),
        other => panic!("expected InvalidSessionName, got {other:?}"),
    }
    assert_eq!(
        run_daemon_session_with_options(&env.paths, "bad/name", true, Vec::new()),
        exit_code::USAGE
    );

    // daemon_args / daemon_command
    assert_eq!(
        daemon_args("work", &["--no-restore".to_string()]),
        vec![
            "--daemon-internal".to_string(),
            "--session".to_string(),
            "work".to_string(),
            "--no-restore".to_string()
        ]
    );
    let command = daemon_command(&env.paths, "work", &["--no-restore".to_string()]).unwrap();
    assert_eq!(
        command.get_program(),
        std::env::current_exe().unwrap().as_os_str()
    );
    let args: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "--daemon-internal".to_string(),
            "--session".to_string(),
            "work".to_string(),
            "--no-restore".to_string()
        ]
    );
    server.stop();
}

    #[test]
    fn buffering_and_spectrum_follow_ui_and_playback_state() {
        let env = env();
        let a = env.track("a.flac", "A", 10_000);
        let config = env.config(0, true, 10);
        let mut server = env.start("default", config);

        let mut c = ctl(&env, "default");
        play_paths(&mut c, &[a.clone()]);

        // No UI attached: the spectrum pump must stay off.
        assert!(
            !env
                .backend
                .has_command(|cmd| matches!(cmd, BackendCommand::SetSpectrumActive(true))),
            "spectrum must stay off without a UI client"
        );

        let mut ui_client = ui(&env, "default");
        assert!(
            wait_until(Duration::from_secs(2), || env
                .backend
                .has_command(|cmd| matches!(cmd, BackendCommand::SetSpectrumActive(true)))),
            "attaching a UI while playing must enable the spectrum pump"
        );

        // Spectrum frames reach role=ui clients only.
        assert!(server
            .backend_events()
            .send(BackendEvent::Spectrum {
                bands: vec![0.0, 0.5, 1.0],
            }));
        let event = wait_for_event(&mut ui_client, Duration::from_secs(2), |event| {
            matches!(&event.kind, SessionEventKind::Spectrum { .. })
        })
        .expect("ui should receive the spectrum frame");
        match event.kind {
            SessionEventKind::Spectrum { bands } => assert_eq!(bands, vec![0.0, 0.5, 1.0]),
            other => panic!("expected spectrum, got {other:?}"),
        }
        let leaked = c
            .drain_events()
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::Spectrum { .. }));
        assert!(!leaked, "ctl clients must not receive spectrum frames");

        // Buffering changes are mirrored into the status snapshot.
        assert!(server
            .backend_events()
            .send(BackendEvent::Buffering { buffering: true }));
        let status = wait_for_status(&mut ui_client, Duration::from_secs(2), |s| s.buffering)
            .expect("buffering status broadcast");
        assert!(status.buffering);
        let snapshot = expect_status(c.request(RpcCommand::Status { json: true }));
        assert!(snapshot.buffering);
        assert!(server
            .backend_events()
            .send(BackendEvent::Buffering { buffering: false }));
        assert!(
            wait_for_status(&mut ui_client, Duration::from_secs(2), |s| !s.buffering).is_some(),
            "buffering=false must be broadcast too"
        );

        // Pausing disables the pump; resuming re-enables it.
        env.backend.clear_commands();
        ack(&mut c, RpcCommand::Pause);
        assert!(wait_until(Duration::from_secs(2), || env
            .backend
            .has_command(|cmd| matches!(cmd, BackendCommand::SetSpectrumActive(false)))));
        env.backend.clear_commands();
        ack(&mut c, RpcCommand::Play { paths: vec![], autoplay: true });
        assert!(wait_until(Duration::from_secs(2), || env
            .backend
            .has_command(|cmd| matches!(cmd, BackendCommand::SetSpectrumActive(true)))));

        // Dropping the last UI disables the pump again.
        env.backend.clear_commands();
        drop(ui_client);
        assert!(wait_until(Duration::from_secs(2), || env
            .backend
            .has_command(|cmd| matches!(cmd, BackendCommand::SetSpectrumActive(false)))));

        server.stop();
    }

    #[test]
    fn placeholder_backend_never_streams_spectrum() {
        let env = env();
        let a = env.file("a.flac");
        let config = env.config(0, true, 10);
        let mut server =
            SessionServer::start(ServerOptions::new(env.paths.clone(), "placeholder", config))
                .unwrap();
        let mut ui_client = ui(&env, "placeholder");
        play_paths(&mut ui_client, &[a]);
        thread::sleep(Duration::from_millis(200));
        let events = ui_client.drain_events();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::Spectrum { .. })),
            "placeholder backend must not stream spectrum frames"
        );
        server.stop();
    }


#[test]
fn protocol_v2_rejects_v1_clients_and_requests() {
    let env = env();
    let config = env.config(0, true, 10);
    let _server = env.start("v2", config);

    // A v1 hello (both envelope v and protocol) is rejected.
    let mut raw = RawClient::connect(&env, "v2");
    raw.send(&ClientMessage::Hello(ClientHello {
        v: 1,
        protocol: 1,
        app_version: "0.0.2".into(),
        role: ClientRole::Ctl,
    }));
    match raw.recv() {
        ServerMessage::HelloError(error) => {
            assert_eq!(error.error.code, ErrorCode::ProtocolMismatch);
            assert_eq!(error.protocol, PROTOCOL_VERSION);
            assert_eq!(error.protocol, 2);
            assert!(error.error.message.contains("protocol 1"), "{}", error.error.message);
        }
        other => panic!("expected hello_error, got {other:?}"),
    }

    // After a valid v2 hello, a v1 request envelope is refused per request.
    let mut raw = RawClient::connect(&env, "v2");
    raw.send(&ClientMessage::Hello(ClientHello {
        v: PROTOCOL_VERSION,
        protocol: PROTOCOL_VERSION,
        app_version: APP_VERSION.into(),
        role: ClientRole::Ctl,
    }));
    match raw.recv() {
        ServerMessage::HelloOk(hello) => assert_eq!(hello.protocol, 2),
        other => panic!("expected hello_ok, got {other:?}"),
    }
    raw.send(&serde_json::json!({"type": "request", "v": 1, "id": 9, "cmd": "status", "json": true}));
    match raw.recv() {
        ServerMessage::Response(response) => {
            assert!(!response.ok);
            assert_eq!(response.id, Some(9));
            assert_eq!(response.error.unwrap().code, ErrorCode::ProtocolMismatch);
        }
        other => panic!("expected response, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Online provider integration (protocol v2)
// ---------------------------------------------------------------------------

fn online_config(env: &Env, enabled: bool) -> Config {
    let mut config = env.config(0, true, 10);
    config.providers.netease.enabled = enabled;
    config.providers.netease.cache.directory = env
        .dir
        .path()
        .join("cache")
        .to_string_lossy()
        .into_owned();
    config.providers.netease.download.directory = env
        .dir
        .path()
        .join("downloads")
        .to_string_lossy()
        .into_owned();
    config
}

fn seed_cached_audio(env: &Env, id: i64, quality: &str, ext: &str) -> PathBuf {
    let dir = env
        .dir
        .path()
        .join("cache")
        .join("netease")
        .join("audio")
        .join(id.to_string());
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{quality}.{ext}"));
    fs::write(&path, b"fake cached audio").unwrap();
    path
}

fn online_track(id: i64, title: &str, duration_ms: u64) -> OnlineTrackDto {
    OnlineTrackDto {
        id,
        title: title.to_string(),
        artists: vec![OnlineArtistDto {
            id: 1,
            name: "Remote Artist".into(),
            avatar_url: None,
        }],
        album: Some(OnlineAlbumRefDto {
            id: 2,
            name: "Remote Album".into(),
            cover_url: None,
        }),
        duration_ms,
        ..OnlineTrackDto::default()
    }
}

fn write_auth_file(env: &Env) {
    let auth_path = env.paths.config_root().join("providers/netease/auth.json");
    let file = crate::online::auth::AuthFile::new(
        "MUSIC_U=abc; __csrf=def",
        "dev-1",
        worker::AccountSummary {
            uid: Some(42),
            nickname: Some("Tester".into()),
            avatar_url: None,
            vip: None,
        },
    );
    crate::online::auth::save_auth(&auth_path, &file).unwrap();
}

fn logged_in_snapshot() -> AuthSnapshot {
    AuthSnapshot {
        enabled: true,
        state: AuthState::LoggedIn(worker::AccountSummary {
            uid: Some(42),
            nickname: Some("Tester".into()),
            avatar_url: None,
            vip: None,
        }),
    }
}

fn wait_for_worker_command<F: Fn(&WorkerCommand) -> bool>(
    control: &FakeOnlineControl,
    timeout: Duration,
    predicate: F,
) -> (u64, WorkerCommand) {
    let mut found: Option<(u64, WorkerCommand)> = None;
    let ok = wait_until(timeout, || {
        if let Some(pair) = control
            .commands()
            .into_iter()
            .find(|(_, command)| predicate(command))
        {
            found = Some(pair);
            true
        } else {
            false
        }
    });
    assert!(
        ok,
        "expected worker command was not observed; saw {:?}",
        control.commands()
    );
    found.expect("worker command")
}

/// Start the fake worker through a real async RPC (refresh account) answered
/// with a logged-in snapshot, so worker-running paths can be tested offline.
fn start_fake_worker(env: &Env, session: &str, control: &FakeOnlineControl) {
    let paths = env.paths.clone();
    let session_name = session.to_string();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, &session_name).unwrap();
        client.online_refresh_account()
    });
    let (request_id, _) = wait_for_worker_command(control, Duration::from_secs(2), |command| {
        matches!(command, WorkerCommand::RefreshAccount)
    });
    assert!(control.respond(request_id, Ok(WorkerResponse::Auth(logged_in_snapshot()))));
    let auth = handle.join().unwrap().expect("refresh account response");
    assert!(auth.enabled);
}

fn seed_cached_audio_with_meta(
    env: &Env,
    id: i64,
    quality: &str,
    ext: &str,
    bytes: &[u8],
) -> (PathBuf, PathBuf) {
    let dir = env
        .dir
        .path()
        .join("cache")
        .join("netease")
        .join("audio")
        .join(id.to_string());
    fs::create_dir_all(&dir).unwrap();
    let audio = dir.join(format!("{quality}.{ext}"));
    fs::write(&audio, bytes).unwrap();
    let meta = dir.join("meta.json");
    fs::write(&meta, b"{}").unwrap();
    (audio, meta)
}

#[test]
fn online_disabled_starts_no_worker_and_local_commands_still_work() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let config = online_config(&env, false);
    let mut server = env.start("online_off", config);
    let mut c = ctl(&env, "online_off");
    env.backend.clear_commands();

    let status = c.online_status().unwrap();
    assert!(!status.enabled);
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    assert_eq!(status.quality, OnlineQuality::Hires);
    assert_eq!(status.auth.state, OnlineAuthState::LoggedOut);
    assert!(status.prefetch_next);
    assert_eq!(
        status.cache_directory,
        env.dir.path().join("cache").to_string_lossy()
    );

    let auth = c.online_auth_state().unwrap();
    assert!(!auth.enabled);
    assert_eq!(auth.state, OnlineAuthState::LoggedOut);

    // Catalog request is refused at the gate without creating the worker.
    let error = expect_rpc_err(c.request(RpcCommand::OnlineSearch {
        query: "jazz".into(),
        kind: OnlineSearchKind::Song,
        limit: 10,
        offset: 0,
    }));
    assert_eq!(error.code, ErrorCode::OnlineDisabled);
    // Cache-miss cache request likewise.
    let error = expect_rpc_err(c.request(RpcCommand::OnlineCacheAudio {
        track_id: 5,
        quality: None,
        track: None,
    }));
    assert_eq!(error.code, ErrorCode::OnlineDisabled);
    // QR poll without a running worker is rejected locally.
    let error = expect_rpc_err(c.request(RpcCommand::OnlineLoginQrPoll {
        key: SecretString::new("k"),
    }));
    assert_eq!(error.code, ErrorCode::InvalidState);
    let status = c.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    assert!(
        !env.backend.commands().iter().any(|cmd| matches!(
            cmd,
            BackendCommand::Load { .. } | BackendCommand::SetNext { track: Some(_) }
        )),
        "read-only/gate-rejected online requests must not drive playback"
    );

    // Remote play without cache resolves to a structured failure: queue kept,
    // paused, never auto-skipped, no worker/network, no backend load.
    let played = c
        .online_play(
            OnlineQueueAction::Replace,
            vec![online_track(555, "Remote 555", 2000)],
            None,
            true,
        )
        .unwrap();
    assert_eq!(played.added, 1);
    assert_eq!(played.queue_len, 1);
    assert!(played.started);
    assert!(wait_for_event(&mut c, Duration::from_secs(1), |event| {
        matches!(&event.kind, SessionEventKind::OnlineNotice(n) if n.code == "not_enabled" && n.track_id == Some(555))
    })
    .is_some());
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert!(!status.buffering);
    assert_eq!(status.queue_len, 1);
    assert_eq!(status.queue_pos, Some(0));
    let track = status.track.unwrap();
    assert_eq!(track.path, "online://netease/song/555");
    assert_eq!(track.title, "Remote 555");
    assert!(
        !env.backend
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, BackendCommand::Load { .. })),
        "remote uncached track must not be loaded into the backend"
    );
    assert!(server.status().is_some());

    // Local playback is completely unaffected.
    play_paths(&mut c, &[a.clone()]);
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_len, 1);
    assert!(env
        .backend
        .has_command(|cmd| matches!(cmd, BackendCommand::Load { track, .. } if track.path == a)));
    // Still no online worker after local operations.
    let status = c.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    server.stop();
}

#[test]
fn online_play_merges_reorders_and_keeps_queue_on_failures() {
    let env = env();
    let config = online_config(&env, false);
    seed_cached_audio(&env, 700, "hires", "flac");
    let mut server = env.start("online_queue", config);
    let mut c = ctl(&env, "online_queue");

    let played = c
        .online_play(
            OnlineQueueAction::Replace,
            vec![
                online_track(700, "Seed", 2000),
                online_track(701, "Missing", 3000),
            ],
            Some(0),
            true,
        )
        .unwrap();
    assert_eq!((played.added, played.queue_len, played.queue_pos), (2, 2, Some(0)));
    assert!(played.started);
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.track.as_ref().unwrap().path, "online://netease/song/700");
    assert_eq!(status.track.as_ref().unwrap().title, "Seed");
    let cached_700 = env.dir.path().join("cache/netease/audio/700/hires.flac");
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { track, cached_path, autoplay: true, position_ms: 0 }
            if track.path == Path::new("online://netease/song/700")
                && *cached_path == cached_700
    )));
    // Cached current: no worker/network.
    let online = c.online_status().unwrap();
    assert!(!online.worker_started);
    assert_eq!(online.requests_sent, 0);

    let queue = c.queue_snapshot().unwrap();
    let paths: Vec<&str> = queue.items.iter().map(|i| i.track.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["online://netease/song/700", "online://netease/song/701"]
    );

    // Next inserts right after the current track; nothing reloads.
    env.backend.clear_commands();
    let inserted = c
        .online_play(
            OnlineQueueAction::Next,
            vec![online_track(702, "Inserted", 1000)],
            None,
            true,
        )
        .unwrap();
    assert_eq!(
        (inserted.added, inserted.queue_len, inserted.queue_pos, inserted.started),
        (1, 3, Some(0), false)
    );
    let queue = c.queue_snapshot().unwrap();
    let paths: Vec<&str> = queue.items.iter().map(|i| i.track.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "online://netease/song/700",
            "online://netease/song/702",
            "online://netease/song/701"
        ]
    );
    assert_eq!(c.status().unwrap().state, PlaybackState::Playing);
    assert!(
        !env.backend
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, BackendCommand::Load { .. })),
        "Next while playing must not reload the current track"
    );

    let appended = c
        .online_play(
            OnlineQueueAction::Append,
            vec![online_track(703, "Appended", 500)],
            None,
            false,
        )
        .unwrap();
    assert_eq!((appended.queue_len, appended.queue_pos, appended.started), (4, Some(0), false));
    let queue = c.queue_snapshot().unwrap();
    let paths: Vec<&str> = queue.items.iter().map(|i| i.track.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "online://netease/song/700",
            "online://netease/song/702",
            "online://netease/song/701",
            "online://netease/song/703"
        ]
    );

    // Reorder/edit works on remote items like any other queue entry.
    ack(&mut c, RpcCommand::Queue {
        action: QueueAction::Move { from: 3, to: 1 },
    });
    let queue = c.queue_snapshot().unwrap();
    let paths: Vec<&str> = queue.items.iter().map(|i| i.track.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "online://netease/song/700",
            "online://netease/song/703",
            "online://netease/song/702",
            "online://netease/song/701"
        ]
    );

    // Jumping to an uncached remote item fails cleanly (disabled provider):
    // paused, queue kept, structured notice, no auto skip.
    c.drain_events();
    ack(&mut c, RpcCommand::Queue {
        action: QueueAction::Play { index: 1 },
    });
    assert!(wait_for_event(&mut c, Duration::from_secs(1), |event| {
        matches!(&event.kind, SessionEventKind::OnlineNotice(n) if n.code == "not_enabled" && n.track_id == Some(703))
    })
    .is_some());
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert!(!status.buffering);
    assert_eq!(status.queue_len, 4);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.track.as_ref().unwrap().path, "online://netease/song/703");

    // Manual next still moves to the following (also uncached) remote item.
    env.backend.clear_commands();
    ack(&mut c, RpcCommand::Next);
    let status = c.status().unwrap();
    assert_eq!(status.queue_pos, Some(2));
    assert_eq!(status.track.as_ref().unwrap().path, "online://netease/song/702");
    assert_eq!(status.state, PlaybackState::Paused);
    assert!(!env.backend.commands().iter().any(|cmd| matches!(cmd, BackendCommand::Load { .. })));
    // Walking back reaches the cached item and plays it offline again.
    ack(&mut c, RpcCommand::Prev);
    assert_eq!(c.status().unwrap().queue_pos, Some(1));
    ack(&mut c, RpcCommand::Prev);
    let status = c.status().unwrap();
    assert_eq!(status.queue_pos, Some(0));
    assert_eq!(status.state, PlaybackState::Playing);
    let cached_700 = env.dir.path().join("cache/netease/audio/700/hires.flac");
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { track, cached_path, .. }
            if track.path == Path::new("online://netease/song/700")
                && *cached_path == cached_700
    )));
    server.stop();
}

#[test]
fn remote_snapshot_restore_plays_cached_offline_and_keeps_uncached_queued() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let cached_uri = "online://netease/song/700";
    let uncached_uri = "online://netease/song/701";
    seed_cached_audio(&env, 700, "hires", "flac");
    let mut cached_track = Track::new(cached_uri)
        .with_title("Cached Remote")
        .with_duration_ms(4000);
    cached_track.artist = "Remote Artist".into();
    let mut uncached_track = Track::new(uncached_uri)
        .with_title("Uncached Remote")
        .with_duration_ms(5000);
    uncached_track.artist = "Remote Artist".into();
    let mut remote_tracks = BTreeMap::new();
    remote_tracks.insert(cached_uri.to_string(), cached_track.clone());
    remote_tracks.insert(uncached_uri.to_string(), uncached_track.clone());
    let snapshot = SessionSnapshot {
        version: SNAPSHOT_VERSION,
        library_roots: vec![],
        queue: vec![
            env.path_string(&a),
            cached_uri.to_string(),
            uncached_uri.to_string(),
        ],
        queue_pos: Some(1),
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        now: Some(cached_uri.to_string()),
        position_ms: 1500,
        volume: 70,
        muted: false,
        updated_at: String::new(),
        remote_tracks: remote_tracks.clone(),
    };
    write_snapshot(&env, "remote_cached", &snapshot);
    let mut server = env.start("remote_cached", online_config(&env, false));
    let mut c = ctl(&env, "remote_cached");
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert_eq!(status.queue_len, 3);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.position_ms, 1500);
    let track = status.track.unwrap();
    assert_eq!(track.path, cached_uri);
    assert_eq!(track.title, "Cached Remote");
    assert_eq!(track.duration_ms, 4000);
    let cached_700 = env.dir.path().join("cache/netease/audio/700/hires.flac");
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { track, cached_path, position_ms: 1500, autoplay: false }
            if track.path == Path::new(cached_uri)
                && track.title == "Cached Remote"
                && *cached_path == cached_700
    )));
    let online = c.online_status().unwrap();
    assert!(!online.worker_started);
    assert_eq!(online.requests_sent, 0);
    let queue = c.queue_snapshot().unwrap();
    assert_eq!(queue.items[2].track.title, "Uncached Remote");
    drop(c);
    server.stop();
    let saved = snapshot_of(&env, "remote_cached").unwrap();
    assert_eq!(
        saved.queue,
        vec![
            env.path_string(&a),
            cached_uri.to_string(),
            uncached_uri.to_string()
        ]
    );
    assert_eq!(saved.now.as_deref(), Some(cached_uri));
    assert_eq!(saved.remote_tracks.len(), 2);
    assert_eq!(saved.remote_tracks.get(cached_uri).unwrap().title, "Cached Remote");
    assert_eq!(saved.remote_tracks.get(uncached_uri).unwrap().title, "Uncached Remote");

    // Uncached remote current: restored paused with a warning, entry kept,
    // no Load, no worker; resuming retries and reports not_enabled.
    let mut snapshot2 = snapshot.clone();
    snapshot2.queue = vec![env.path_string(&a), uncached_uri.to_string()];
    snapshot2.queue_pos = Some(1);
    snapshot2.now = Some(uncached_uri.to_string());
    snapshot2.position_ms = 1200;
    snapshot2.remote_tracks = BTreeMap::from([(uncached_uri.to_string(), uncached_track.clone())]);
    write_snapshot(&env, "remote_uncached", &snapshot2);
    env.backend.clear_commands();
    let mut server2 = env.start("remote_uncached", online_config(&env, false));
    let notices = server2.startup_notices().to_vec();
    assert!(
        notices.iter().any(|n| {
            n.kind == NoticeKind::Warning
                && n.message.contains("not cached yet")
                && n.message.contains("Uncached Remote")
        }),
        "{notices:?}"
    );
    let mut c2 = ctl(&env, "remote_uncached");
    let status = c2.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.track.as_ref().unwrap().title, "Uncached Remote");
    assert_eq!(status.position_ms, 0);
    assert!(!env.backend.commands().iter().any(|cmd| matches!(cmd, BackendCommand::Load { .. })));
    let online = c2.online_status().unwrap();
    assert!(!online.worker_started);
    assert_eq!(online.requests_sent, 0);
    // First attached client receives the pending startup notice.
    let first = c2.next_event(Some(Duration::from_secs(1))).unwrap().unwrap();
    assert!(matches!(&first.kind, SessionEventKind::Notice(n) if n.kind == NoticeKind::Warning && n.message.contains("not cached yet")));
    // Resume: retries resolution, fails cleanly without skipping the item.
    c2.drain_events();
    ack(&mut c2, RpcCommand::Play {
        paths: vec![],
        autoplay: true,
    });
    assert!(wait_for_event(&mut c2, Duration::from_secs(1), |event| {
        matches!(&event.kind, SessionEventKind::OnlineNotice(n) if n.code == "not_enabled" && n.track_id == Some(701))
    })
    .is_some());
    let status = c2.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.track.as_ref().unwrap().path, uncached_uri);
    // Manual prev moves to the local track and plays it normally.
    ack(&mut c2, RpcCommand::Prev);
    let status = c2.status().unwrap();
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(status.queue_pos, Some(0));
    assert_eq!(status.track.as_ref().unwrap().path, env.path_string(&a));
    drop(c2);
    server2.stop();
}

#[test]
fn remote_playback_error_pauses_without_skipping_remote_entry() {
    let env = env();
    seed_cached_audio(&env, 800, "hires", "wav");
    seed_cached_audio(&env, 801, "hires", "wav");
    let mut server = env.start("remote_error", online_config(&env, false));
    let mut c = ctl(&env, "remote_error");
    let played = c
        .online_play(
            OnlineQueueAction::Replace,
            vec![
                online_track(800, "Remote A", 2000),
                online_track(801, "Remote B", 2000),
            ],
            Some(0),
            true,
        )
        .unwrap();
    assert_eq!(played.queue_len, 2);
    assert_eq!(c.status().unwrap().state, PlaybackState::Playing);
    env.backend.clear_commands();
    c.drain_events();
    let failed_path = PathBuf::from("online://netease/song/800");
    assert!(server.backend_events().send(BackendEvent::Error {
        message: "playback error (decode): boom".into(),
        track_error: true,
        path: Some(failed_path.clone()),
    }));
    assert!(wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(&event.kind, SessionEventKind::OnlineNotice(n) if n.code == "playback_error" && n.track_id == Some(800))
    })
    .is_some());
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert!(!status.buffering);
    assert_eq!(status.queue_len, 2);
    assert_eq!(status.queue_pos, Some(0));
    assert_eq!(status.track.as_ref().unwrap().path, failed_path.to_string_lossy());
    assert!(
        !env.backend.commands().iter().any(|cmd| matches!(
            cmd,
            BackendCommand::Load { .. } | BackendCommand::LoadCached { .. }
        )),
        "remote failure must not auto-skip"
    );
    // Manual next advances to the next (cached) remote entry.
    ack(&mut c, RpcCommand::Next);
    let status = c.status().unwrap();
    assert_eq!(status.queue_pos, Some(1));
    assert_eq!(status.state, PlaybackState::Playing);
    let cached_801 = env.dir.path().join("cache/netease/audio/801/hires.wav");
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { track, cached_path, .. }
            if track.path == Path::new("online://netease/song/801")
                && *cached_path == cached_801
    )));
    server.stop();
}

#[test]
fn online_auth_state_config_writeback_and_offline_logout() {
    let env = env();
    let config = online_config(&env, true);
    let auth_path = env.paths.config_root().join("providers/netease/auth.json");
    let file = crate::online::auth::AuthFile::new(
        "MUSIC_U=abc; __csrf=def",
        "dev-1",
        crate::online::AccountSummary {
            uid: Some(42),
            nickname: Some("Tester".into()),
            avatar_url: None,
            vip: None,
        },
    );
    crate::online::auth::save_auth(&auth_path, &file).unwrap();
    let mut server = env.start("online_auth", config);
    let mut c = ctl(&env, "online_auth");
    let status = c.online_status().unwrap();
    assert!(status.enabled);
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    match &status.auth.state {
        OnlineAuthState::LoggedIn { account } => {
            assert_eq!(account.uid, Some(42));
            assert_eq!(account.nickname.as_deref(), Some("Tester"));
        }
        other => panic!("expected logged in, got {other:?}"),
    }
    let auth = c.online_auth_state().unwrap();
    assert!(auth.enabled);
    assert!(matches!(auth.state, OnlineAuthState::LoggedIn { .. }));
    // Config write-back updates memory + file, never starts the worker.
    let status = c.online_set_quality(OnlineQuality::Lossless).unwrap();
    assert_eq!(status.quality, OnlineQuality::Lossless);
    assert!(!status.worker_started);
    let text = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(text.contains("quality = \"lossless\""), "{text}");
    c.drain_events();
    let status = c.online_set_enabled(false).unwrap();
    assert!(!status.enabled);
    let text = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(text.contains("enabled = false"), "{text}");
    assert!(wait_for_event(&mut c, Duration::from_secs(1), |event| {
        matches!(&event.kind, SessionEventKind::OnlineAuthChanged(a) if !a.enabled && matches!(a.state, OnlineAuthState::LoggedIn { .. }))
    })
    .is_some());
    // Offline logout (worker not started) deletes credentials and stays local.
    let auth = c.online_logout().unwrap();
    assert!(!auth.enabled);
    assert_eq!(auth.state, OnlineAuthState::LoggedOut);
    assert!(!auth_path.exists());
    let status = c.online_status().unwrap();
    assert!(!status.enabled);
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    assert_eq!(status.auth.state, OnlineAuthState::LoggedOut);
    server.stop();
}

#[test]
fn online_cache_sweeps_work_offline_and_downloads_require_confirmation() {
    let env = env();
    let config = online_config(&env, false);
    seed_cached_audio(&env, 900, "hires", "flac");
    let downloads = env.dir.path().join("downloads/netease/Artist/Album");
    fs::create_dir_all(&downloads).unwrap();
    fs::write(downloads.join("song.flac"), b"download bytes").unwrap();
    let mut server = env.start("online_cache", config);
    let mut c = ctl(&env, "online_cache");
    // Clearing downloads requires confirm = true.
    let error = expect_rpc_err(c.request(RpcCommand::OnlineClearDownloads { confirm: false }));
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert!(downloads.join("song.flac").exists());
    let report = c.online_clear_downloads(true).unwrap();
    assert_eq!(report.removed_files, 1);
    assert!(!downloads.join("song.flac").exists());
    assert!(
        env.dir.path().join("cache/netease/audio/900/hires.flac").exists(),
        "clearing downloads never touches cache"
    );
    // Cache clear protects the currently playing cached remote track.
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(900, "Playing Cache", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    let report = c.online_clear_cache().unwrap();
    assert_eq!(report.removed_files, 0);
    assert!(report.skipped_active_files >= 1);
    assert!(env.dir.path().join("cache/netease/audio/900/hires.flac").exists());
    // Once stopped, clearing cache removes it.
    ack(&mut c, RpcCommand::Stop);
    let report = c.online_clear_cache().unwrap();
    assert_eq!(report.removed_files, 1);
    assert!(!env.dir.path().join("cache/netease/audio/900/hires.flac").exists());
    let report = c.online_cleanup_cache().unwrap();
    assert_eq!(report.removed_files, 0);
    let status = c.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    server.stop();
}

#[test]
fn online_cached_audio_lyrics_and_cover_are_served_without_worker() {
    let env = env();
    let config = online_config(&env, false);
    let cache_dir = env.dir.path().join("cache");
    let audio = seed_cached_audio(&env, 910, "hires", "flac");
    let layout = crate::online::cache::CacheLayout::new(&cache_dir);
    let payload = crate::online::LyricPayload {
        lrc: Some("[00:00.00]hello".into()),
        yrc: None,
        tlyric: None,
        ytlrc: None,
    };
    crate::online::cache::write_cached_lyrics(&layout, 910, &payload).unwrap();
    let covers = cache_dir.join("netease/covers");
    fs::create_dir_all(&covers).unwrap();
    fs::write(covers.join("910.jpg"), b"jpeg bytes").unwrap();
    let mut server = env.start("online_hits", config);
    let mut c = ctl(&env, "online_hits");
    let cached = c.online_cache_audio(910, Some(OnlineQuality::Hires), None).unwrap();
    assert!(cached.cache_hit);
    assert_eq!(cached.path, audio.to_string_lossy());
    assert_eq!(cached.file_type, "flac");
    let lyrics = c.online_lyrics(910, false).unwrap();
    assert_eq!(lyrics.track_id, 910);
    assert_eq!(lyrics.lrc.as_deref(), Some("[00:00.00]hello"));
    let cover = c.online_cover(910, None, false).unwrap();
    assert!(cover.cache_hit);
    assert_eq!(cover.path, covers.join("910.jpg").to_string_lossy());
    assert_eq!(cover.file_type, "jpg");
    assert!(cover.size > 0);
    let status = c.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    server.stop();
}

// ---------------------------------------------------------------------------
// W10 regression tests: H1/H2/H3/M1/M2/M3 (offline fake worker, no network)
// ---------------------------------------------------------------------------

#[test]
fn online_quality_runtime_switch_updates_backend_and_preload() {
    let env = env();
    let mut config = online_config(&env, false);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    let hires_920 = seed_cached_audio(&env, 920, "hires", "flac");
    let lossless_920 = seed_cached_audio(&env, 920, "lossless", "flac");
    let hires_921 = seed_cached_audio(&env, 921, "hires", "flac");
    let lossless_921 = seed_cached_audio(&env, 921, "lossless", "flac");
    let mut server = env.start("quality_switch", config);
    let mut c = ctl(&env, "quality_switch");

    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(920, "A", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { cached_path, .. } if *cached_path == hires_920
    )));

    // Queue the next track while hires is active: SetNext preloads hires.
    c.online_play(
        OnlineQueueAction::Append,
        vec![online_track(921, "B", 2000)],
        None,
        false,
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::SetNextCached { cached_path, .. } if *cached_path == hires_921
        ))
    }));

    // Runtime tier switch synchronizes the backend and re-resolves preload.
    env.backend.clear_commands();
    let status = c.online_set_quality(OnlineQuality::Lossless).unwrap();
    assert_eq!(status.quality, OnlineQuality::Lossless);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::SetOnlineQuality { quality } if *quality == WorkerQuality::Lossless
    )));
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::SetNextCached { cached_path, .. } if *cached_path == lossless_921
        ))
    }));

    // Playing the remote track again picks the exact new tier (not old hires).
    env.backend.clear_commands();
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(920, "A", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { cached_path, .. } if *cached_path == lossless_920
    )));
    assert!(!env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { cached_path, .. } if *cached_path == hires_920
    )));
    server.stop();
}

#[test]
fn online_exact_cache_miss_requests_exact_quality_and_handles_worker_errors() {
    let env = env();
    let mut config = online_config(&env, true);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    write_auth_file(&env);
    let exhigh_950 = seed_cached_audio(&env, 950, "exhigh", "flac");
    let exhigh_951 = seed_cached_audio(&env, 951, "exhigh", "flac");
    let exhigh_952 = seed_cached_audio(&env, 952, "exhigh", "flac");
    let hires_950_path = env.dir.path().join("cache/netease/audio/950/hires.flac");
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("h3_exact", config, factory);
    let mut c = ctl(&env, "h3_exact");

    // 1) cached exhigh + requested hires must request exact hires from worker.
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(950, "Exact", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    let (req_950, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 950,
                quality: WorkerQuality::Hires,
                ..
            }
        )
    });
    assert!(
        !env.backend.commands().iter().any(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { cached_path, .. } if *cached_path == exhigh_950
        )),
        "must not silently play cached exhigh while exact hires is pending"
    );
    let status = c.status().unwrap();
    assert!(status.buffering);
    assert_eq!(status.state, PlaybackState::Playing);
    assert!(control.respond(
        req_950,
        Ok(WorkerResponse::CachedAudio(CachedAudio {
            track_id: 950,
            requested: WorkerQuality::Hires,
            level: "hires".into(),
            actual_quality: Some(WorkerQuality::Hires),
            file_type: "flac".into(),
            path: hires_950_path.clone(),
            size: 10,
            br: 0,
            cache_hit: false,
            downgraded: false,
            trial: false,
        }))
    ));
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { track, cached_path, .. }
                if track.path == Path::new("online://netease/song/950")
                    && *cached_path == hires_950_path
        ))
    }));

    // 2) Offline worker error allows cached-tier fallback with visible notice.
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(951, "Offline fallback", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    let (req_951, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 951,
                quality: WorkerQuality::Hires,
                ..
            }
        )
    });
    assert!(control.respond(req_951, Err(WorkerError::Offline)));
    let notice = wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::OnlineNotice(n)
                if n.code == "quality_fallback" && n.track_id == Some(951)
        )
    })
    .expect("expected quality_fallback notice");
    let message = match notice.kind {
        SessionEventKind::OnlineNotice(n) => n.message,
        _ => unreachable!(),
    };
    assert!(
        message.contains("hires")
            && message.contains("exhigh")
            && message.contains("downgraded"),
        "notice must state requested vs actual downgrade: {message}"
    );
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { track, cached_path, .. }
                if track.path == Path::new("online://netease/song/951")
                    && *cached_path == exhigh_951
        ))
    }));
    // User preference is not rewritten by a fallback.
    assert_eq!(c.online_status().unwrap().quality, OnlineQuality::Hires);

    // 3) VIP error must NOT fall back: keep queue item, pause, prompt.
    c.drain_events();
    env.backend.clear_commands();
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(952, "Vip", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    let (req_952, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 952,
                quality: WorkerQuality::Hires,
                ..
            }
        )
    });
    assert!(control.respond(req_952, Err(WorkerError::VipRequired)));
    assert!(wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::OnlineNotice(n)
                if n.code == "vip_required" && n.track_id == Some(952)
        )
    })
    .is_some());
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Paused);
    assert!(!status.buffering);
    assert_eq!(status.queue_len, 1);
    assert_eq!(status.queue_pos, Some(0));
    assert_eq!(
        status.track.as_ref().unwrap().path,
        "online://netease/song/952"
    );
    assert!(
        !env.backend
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, BackendCommand::LoadCached { .. })),
        "VIP error must not silently fall back to cached exhigh"
    );
    assert!(!env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { cached_path, .. } if *cached_path == exhigh_952
    )));
    server.stop();
}

#[test]
fn online_disabled_fallback_prefers_basic_tier_and_surfaces_notice() {
    let env = env();
    let mut config = online_config(&env, false);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    // A special tier and a basic tier are both cached: basic must win.
    let dolby = seed_cached_audio(&env, 953, "dolby", "flac");
    let exhigh = seed_cached_audio(&env, 953, "exhigh", "flac");
    let mut server = env.start("h3_offline", config);
    let mut c = ctl(&env, "h3_offline");

    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(953, "Fallback", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { cached_path, .. } if *cached_path == exhigh
        ))
    }));
    assert!(!env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { cached_path, .. } if *cached_path == dolby
    )));
    let notice = wait_for_event(&mut c, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::OnlineNotice(n)
                if n.code == "quality_fallback"
                    && n.track_id == Some(953)
                    && n.message.contains("hires")
                    && n.message.contains("exhigh")
                    && n.message.contains("downgraded")
        )
    });
    assert!(notice.is_some(), "offline fallback must not be silent");
    let status = c.online_status().unwrap();
    assert_eq!(status.quality, OnlineQuality::Hires);
    assert_eq!(status.requests_sent, 0);
    assert!(!status.worker_started);
    server.stop();
}

#[test]
fn online_enabled_without_auth_starts_worker_and_disabled_stays_zero() {
    let env = env();
    let config = online_config(&env, true);
    let auth_path = env.paths.config_root().join("providers/netease/auth.json");
    assert!(!auth_path.exists());
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m1_anon", config, factory);
    let mut c = ctl(&env, "m1_anon");
    let status = c.online_status().unwrap();
    assert!(status.enabled);
    assert!(!status.worker_started);
    assert_eq!(control.worker_created(), 0);

    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m1_anon").unwrap();
        client.online_search("jazz", OnlineSearchKind::Song, 10, 0)
    });
    let (request_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::Search { .. })
    });
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::Search(worker::SearchOutcome::Songs(
            worker::Page {
                items: Vec::new(),
                total: Some(0),
                limit: 10,
                offset: 0,
                has_more: false,
            },
        )))
    ));
    let result = handle.join().unwrap().expect("anonymous search result");
    match result {
        OnlineSearchResultDto::Songs(page) => assert!(page.items.is_empty()),
        other => panic!("unexpected search result: {other:?}"),
    }
    let status = c.online_status().unwrap();
    assert!(status.worker_started);
    assert_eq!(status.requests_sent, 1);
    assert_eq!(control.worker_created(), 1);

    // Disabled provider still never starts a worker or sends a request.
    let (factory_off, control_off) = FakeOnlineFactory::new();
    let mut server_off = env.start_with_fake_online("m1_off", online_config(&env, false), factory_off);
    let mut c_off = ctl(&env, "m1_off");
    let err = expect_rpc_err(c_off.request(RpcCommand::OnlineSearch {
        query: "x".into(),
        kind: OnlineSearchKind::Song,
        limit: 10,
        offset: 0,
    }));
    assert_eq!(err.code, ErrorCode::OnlineDisabled);
    let status = c_off.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    assert_eq!(control_off.worker_created(), 0);
    assert!(control_off.commands().is_empty());
    server.stop();
    server_off.stop();
}

#[test]
fn online_client_timeouts_are_longer_than_default_for_online_rpcs() {
    let default = request_timeout();
    assert!(default < super::client::ONLINE_READ_TIMEOUT);
    assert!(super::client::ONLINE_READ_TIMEOUT < super::client::ONLINE_TRANSFER_TIMEOUT);
    let search = online_timeout_for(&RpcCommand::OnlineSearch {
        query: "q".into(),
        kind: OnlineSearchKind::Song,
        limit: 10,
        offset: 0,
    });
    assert_eq!(search, super::client::ONLINE_READ_TIMEOUT);
    assert!(search >= Duration::from_secs(30) && search <= Duration::from_secs(60));
    let long_commands = [
        RpcCommand::OnlineCacheAudio {
            track_id: 1,
            quality: None,
            track: None,
        },
        RpcCommand::OnlineDownloadAudio {
            track: online_track(1, "T", 1),
            quality: None,
            include_cover: false,
            include_lyrics: false,
        },
        RpcCommand::OnlineCleanupCache,
        RpcCommand::OnlineClearCache,
        RpcCommand::OnlineClearDownloads { confirm: true },
    ];
    for command in long_commands {
        assert_eq!(
            online_timeout_for(&command),
            super::client::ONLINE_TRANSFER_TIMEOUT
        );
        assert_eq!(super::client::ONLINE_TRANSFER_TIMEOUT, Duration::from_secs(300));
    }
    // Non-online commands keep the default 10 s timeout.
    assert_eq!(online_timeout_for(&RpcCommand::Status { json: false }), default);
}

#[test]
fn online_pending_rpc_times_out_cleans_up_and_cancels() {
    let env = env();
    let config = online_config(&env, true);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m2_timeout", config, factory);
    let mut c = ctl(&env, "m2_timeout");
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m2_timeout").unwrap();
        client.online_search("slow", OnlineSearchKind::Song, 10, 0)
    });
    let (request_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::Search { .. })
    });
    let error = expect_worker_rpc_err(handle.join().unwrap());
    assert_eq!(error.code, ErrorCode::OnlineOffline);
    assert!(
        error.message.contains("timed out") || error.message.contains("timeout"),
        "{}",
        error.message
    );
    // Actor asked the worker to cancel the timed-out request.
    assert!(wait_until(Duration::from_secs(1), || {
        control.commands().iter().any(|(_, cmd)| matches!(
            cmd,
            WorkerCommand::Cancel { target_request_id } if *target_request_id == request_id
        ))
    }));
    // Late worker response for the expired request is ignored.
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::Auth(AuthSnapshot::logged_out(true)))
    ));
    thread::sleep(Duration::from_millis(80));
    let status = c.online_status().unwrap();
    assert!(status.worker_started);
    // Server remains responsive and pending bookkeeping was cleared.
    let auth = c.online_auth_state().unwrap();
    assert_eq!(auth.state, OnlineAuthState::LoggedOut);
    server.stop();
}

#[test]
fn online_worker_closed_and_silent_death_fail_pending_rpcs() {
    let env = env();
    let config = online_config(&env, true);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m2_closed", config, factory);
    let mut c = ctl(&env, "m2_closed");
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m2_closed").unwrap();
        client.online_search("closing", OnlineSearchKind::Song, 10, 0)
    });
    let (_request_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::Search { .. })
    });
    assert!(control.close());
    let error = expect_worker_rpc_err(handle.join().unwrap());
    assert_eq!(error.code, ErrorCode::OnlineInternal);
    assert!(error.message.contains("online worker stopped"), "{}", error.message);
    let status = c.online_status().unwrap();
    assert!(!status.worker_started);

    // Silent worker death (no Closed event): actor detects !is_running,
    // cleans pending work and stops polling; next request starts a fresh worker.
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m2_closed").unwrap();
        client.online_refresh_account()
    });
    let (refresh_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::RefreshAccount)
    });
    assert_eq!(control.worker_created(), 2);
    control.crash();
    let error = expect_worker_rpc_err(handle.join().unwrap());
    assert_eq!(error.code, ErrorCode::OnlineInternal);
    assert!(error.message.contains("online worker stopped"), "{}", error.message);
    assert!(!control.is_running());
    let status = c.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(control.worker_created(), 2);
    let _ = refresh_id;
    server.stop();
}

#[test]
fn online_progress_event_carries_rpc_id() {
    let env = env();
    let config = online_config(&env, true);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m2_progress", config, factory);
    let mut observer = ctl(&env, "m2_progress");
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m2_progress").unwrap();
        client.online_cache_audio(42, Some(OnlineQuality::Hires), None)
    });
    let (request_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 42,
                quality: WorkerQuality::Hires,
                ..
            }
        )
    });
    assert!(control.progress(
        request_id,
        Progress {
            track_id: 42,
            kind: TransferKind::CacheAudio,
            stage: TransferStage::Downloading,
            bytes_done: 1024,
            bytes_total: Some(4096),
        }
    ));
    let event = wait_for_event(&mut observer, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::OnlineProgress(progress) if progress.request_id == request_id
        )
    })
    .expect("expected online_progress event");
    match event.kind {
        SessionEventKind::OnlineProgress(progress) => {
            assert_eq!(progress.request_id, request_id);
            assert_eq!(progress.rpc_id, Some(1));
            assert_eq!(progress.track_id, 42);
            assert_eq!(progress.kind, OnlineTransferKind::CacheAudio);
            assert_eq!(progress.stage, OnlineTransferStage::Downloading);
            assert_eq!(progress.bytes_done, 1024);
            assert_eq!(progress.bytes_total, Some(4096));
            assert!(progress.cancellable);
        }
        _ => unreachable!(),
    }
    let cached_path = env.dir.path().join("cache/netease/audio/42/hires.flac");
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::CachedAudio(CachedAudio {
            track_id: 42,
            requested: WorkerQuality::Hires,
            level: "hires".into(),
            actual_quality: Some(WorkerQuality::Hires),
            file_type: "flac".into(),
            path: cached_path,
            size: 4096,
            br: 0,
            cache_hit: false,
            downgraded: false,
            trial: false,
        }))
    ));
    let result = handle.join().unwrap().expect("cache audio result");
    assert_eq!(result.track_id, 42);
    server.stop();
}

#[test]
fn online_play_triggers_cache_audio_and_cancel_drops_late_prefetch_response() {
    let env = env();
    let mut config = online_config(&env, true);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    write_auth_file(&env);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m3_prefetch", config, factory);
    let mut c = ctl(&env, "m3_prefetch");

    c.online_play(
        OnlineQueueAction::Replace,
        vec![
            online_track(960, "Current", 2000),
            online_track(961, "Next", 2000),
        ],
        Some(0),
        true,
    )
    .unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || {
            let commands = control.commands();
            let current = commands.iter().any(|(_, cmd)| {
                matches!(
                    cmd,
                    WorkerCommand::CacheAudio {
                        track_id: 960,
                        quality: WorkerQuality::Hires,
                        ..
                    }
                )
            });
            let next = commands.iter().any(|(_, cmd)| {
                matches!(
                    cmd,
                    WorkerCommand::CacheAudio {
                        track_id: 961,
                        quality: WorkerQuality::Hires,
                        ..
                    }
                )
            });
            current && next
        }),
        "expected current + prefetch CacheAudio commands: {:?}",
        control.commands()
    );
    let requests: HashMap<i64, u64> = control
        .commands()
        .into_iter()
        .filter_map(|(request_id, command)| match command {
            WorkerCommand::CacheAudio { track_id, .. } => Some((track_id, request_id)),
            _ => None,
        })
        .collect();
    let current_request = requests[&960];
    let next_request = requests[&961];
    assert!(c.status().unwrap().buffering);

    let current_path = env.dir.path().join("cache/netease/audio/960/hires.flac");
    assert!(control.respond(
        current_request,
        Ok(WorkerResponse::CachedAudio(CachedAudio {
            track_id: 960,
            requested: WorkerQuality::Hires,
            level: "hires".into(),
            actual_quality: Some(WorkerQuality::Hires),
            file_type: "flac".into(),
            path: current_path.clone(),
            size: 10,
            br: 0,
            cache_hit: false,
            downgraded: false,
            trial: false,
        }))
    ));
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { track, cached_path, .. }
                if track.path == Path::new("online://netease/song/960")
                    && *cached_path == current_path
        ))
    }));
    let status = c.status().unwrap();
    assert_eq!(status.state, PlaybackState::Playing);
    assert!(!status.buffering);

    // Stop cancels the pending prefetch; a late response for the cancelled
    // prefetch request is dropped (generation/request bookkeeping wins).
    c.request_ack(RpcCommand::Stop).unwrap();
    assert!(wait_until(Duration::from_secs(1), || {
        control.commands().iter().any(|(_, cmd)| matches!(
            cmd,
            WorkerCommand::Cancel { target_request_id } if *target_request_id == next_request
        ))
    }));
    env.backend.clear_commands();
    c.drain_events();
    let late_next_path = env.dir.path().join("cache/netease/audio/961/hires.flac");
    assert!(control.respond(
        next_request,
        Ok(WorkerResponse::CachedAudio(CachedAudio {
            track_id: 961,
            requested: WorkerQuality::Hires,
            level: "hires".into(),
            actual_quality: Some(WorkerQuality::Hires),
            file_type: "flac".into(),
            path: late_next_path,
            size: 10,
            br: 0,
            cache_hit: false,
            downgraded: false,
            trial: false,
        }))
    ));
    thread::sleep(Duration::from_millis(120));
    assert!(
        !env.backend.commands().iter().any(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { .. } | BackendCommand::SetNextCached { .. }
        )),
        "late cancelled prefetch response must be ignored"
    );
    assert_eq!(c.status().unwrap().state, PlaybackState::Stopped);
    assert!(c
        .drain_events()
        .iter()
        .all(|event| !matches!(event.kind, SessionEventKind::OnlineNotice(_))));
    server.stop();
}

#[test]
fn online_login_and_logout_emit_auth_changed_and_stop_worker() {
    let env = env();
    // Start disabled: explicit login must still force-start the worker.
    let config = online_config(&env, false);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m3_login", config, factory);
    let mut observer = ctl(&env, "m3_login");
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m3_login").unwrap();
        client.online_login_cookie("MUSIC_U=abc; __csrf=def")
    });
    let (request_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::LoginCookie { .. })
    });
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::Auth(logged_in_snapshot()))
    ));
    let auth = handle.join().unwrap().expect("login result");
    assert!(auth.enabled);
    assert!(matches!(auth.state, OnlineAuthState::LoggedIn { .. }));
    assert!(wait_for_event(&mut observer, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::OnlineAuthChanged(a)
                if a.enabled && matches!(a.state, OnlineAuthState::LoggedIn { .. })
        )
    })
    .is_some());
    assert!(control.is_running());
    let status = observer.online_status().unwrap();
    assert!(status.worker_started);
    assert!(status.enabled);
    let text = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(text.contains("enabled = true"), "{text}");

    // Logout while the worker runs: async response → auth_changed, worker stop.
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "m3_login").unwrap();
        client.online_logout()
    });
    let (request_id, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::Logout)
    });
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::Auth(AuthSnapshot::logged_out(false)))
    ));
    let auth = handle.join().unwrap().expect("logout result");
    assert!(!auth.enabled);
    assert_eq!(auth.state, OnlineAuthState::LoggedOut);
    assert!(wait_for_event(&mut observer, Duration::from_secs(2), |event| {
        matches!(
            &event.kind,
            SessionEventKind::OnlineAuthChanged(a)
                if !a.enabled && matches!(a.state, OnlineAuthState::LoggedOut)
        )
    })
    .is_some());
    assert!(wait_until(Duration::from_secs(2), || !control.is_running()));
    assert_eq!(control.shutdowns(), 1);
    let status = observer.online_status().unwrap();
    assert!(!status.worker_started);
    assert!(!status.enabled);
    let text = fs::read_to_string(env.paths.config_file()).unwrap();
    assert!(text.contains("enabled = false"), "{text}");
    server.stop();
}

#[test]
fn online_worker_sweeps_protect_playing_next_and_pending_tracks() {
    let env = env();
    let mut config = online_config(&env, true);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    config.providers.netease.cache.max_size_mb = 1;
    write_auth_file(&env);
    let (factory, control) = FakeOnlineFactory::new();
    control.enable_local_sweeps();
    let mut server = env.start_with_fake_online("h2_sweeps", config, factory);
    let mut c = ctl(&env, "h2_sweeps");
    start_fake_worker(&env, "h2_sweeps", &control);
    assert!(control.is_running());

    // --- Clear cache with worker running: current + next (+ meta) survive ---
    let (cur_audio, cur_meta) = seed_cached_audio_with_meta(&env, 900, "hires", "flac", b"current");
    let (next_audio, next_meta) = seed_cached_audio_with_meta(&env, 901, "hires", "flac", b"next");
    let (other_audio, other_meta) = seed_cached_audio_with_meta(&env, 903, "hires", "flac", b"other");
    c.online_play(
        OnlineQueueAction::Replace,
        vec![
            online_track(900, "Current", 2000),
            online_track(901, "Next", 2000),
        ],
        Some(0),
        true,
    )
    .unwrap();
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::LoadCached { cached_path, .. } if *cached_path == cur_audio
    )));
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::SetNextCached { cached_path, .. } if *cached_path == next_audio
        ))
    }));
    let report = c.online_clear_cache().unwrap();
    assert_eq!(report.removed_files, 2, "unrelated audio + meta removed: {report:?}");
    assert!(report.skipped_active_files >= 4, "current+next audio+meta protected: {report:?}");
    assert!(cur_audio.exists() && cur_meta.exists());
    assert!(next_audio.exists() && next_meta.exists());
    assert!(!other_audio.exists() && !other_meta.exists());
    assert!(control.commands().iter().any(|(_, cmd)| matches!(
        cmd,
        WorkerCommand::ClearCache { protected_tracks }
            if protected_tracks.contains(&900) && protected_tracks.contains(&901)
    )));

    // --- Capacity cleanup + pending prefetch protection --------------------
    // Remove the previous queue's cache so only 910/911/912 remain.
    fs::remove_dir_all(env.dir.path().join("cache/netease/audio/900")).unwrap();
    fs::remove_dir_all(env.dir.path().join("cache/netease/audio/901")).unwrap();
    let (cur_910, meta_910) =
        seed_cached_audio_with_meta(&env, 910, "hires", "flac", &vec![0u8; 600 * 1024]);
    let (fallback_911, meta_911) =
        seed_cached_audio_with_meta(&env, 911, "dolby", "flac", &vec![0u8; 600 * 1024]);
    let (other_912, meta_912) =
        seed_cached_audio_with_meta(&env, 912, "hires", "flac", &vec![0u8; 600 * 1024]);
    c.online_play(
        OnlineQueueAction::Replace,
        vec![
            online_track(910, "Current 910", 2000),
            online_track(911, "Prefetch 911", 2000),
        ],
        Some(0),
        true,
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(2), || {
        control.commands().iter().any(|(_, cmd)| matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 911,
                quality: WorkerQuality::Hires,
                ..
            }
        ))
    }));
    let report = c.online_cleanup_cache().unwrap();
    assert_eq!(report.removed_files, 2, "unprotected 912 audio+meta evicted: {report:?}");
    assert!(report.skipped_active_files >= 2, "{report:?}");
    assert!(cur_910.exists() && meta_910.exists());
    assert!(fallback_911.exists() && meta_911.exists());
    assert!(!other_912.exists() && !meta_912.exists());
    let report = c.online_clear_cache().unwrap();
    assert_eq!(report.removed_files, 0);
    assert!(report.skipped_active_files >= 4, "{report:?}");
    assert!(cur_910.exists() && meta_910.exists());
    assert!(fallback_911.exists() && meta_911.exists());
    assert_eq!(c.online_status().unwrap().quality, OnlineQuality::Hires);
    server.stop();
}

#[test]
fn online_worker_clear_downloads_protects_pending_album_and_requires_confirm() {
    let env = env();
    let config = online_config(&env, true);
    write_auth_file(&env);
    let (factory, control) = FakeOnlineFactory::new();
    control.enable_local_sweeps();
    let mut server = env.start_with_fake_online("h2_downloads", config, factory);
    let mut c = ctl(&env, "h2_downloads");
    start_fake_worker(&env, "h2_downloads", &control);

    let keep_dir = env
        .dir
        .path()
        .join("downloads/netease/Remote Artist/Remote Album");
    let drop_dir = env.dir.path().join("downloads/netease/Other/Album");
    fs::create_dir_all(&keep_dir).unwrap();
    fs::create_dir_all(&drop_dir).unwrap();
    fs::write(keep_dir.join("keep.flac"), b"keep").unwrap();
    fs::write(drop_dir.join("drop.flac"), b"drop").unwrap();

    // A pending download RPC protects its album directory.
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "h2_downloads").unwrap();
        client.online_download_audio(online_track(970, "Song", 2000), None, false, false)
    });
    let (download_request, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::DownloadAudio { track, .. } if track.id == 970)
    });
    // confirm = false is still rejected while the worker runs.
    let err = expect_rpc_err(c.request(RpcCommand::OnlineClearDownloads { confirm: false }));
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(keep_dir.join("keep.flac").exists());

    let report = c.online_clear_downloads(true).unwrap();
    assert_eq!(report.removed_files, 1, "{report:?}");
    assert!(report.skipped_active_files >= 1, "{report:?}");
    assert!(keep_dir.join("keep.flac").exists());
    assert!(!drop_dir.join("drop.flac").exists());
    assert!(control.commands().iter().any(|(_, cmd)| matches!(
        cmd,
        WorkerCommand::ClearDownloads { protected_dirs }
            if protected_dirs.iter().any(|dir| *dir == keep_dir)
    )));

    assert!(control.respond(download_request, Err(WorkerError::Cancelled)));
    let _ = handle.join().unwrap();
    server.stop();
}

#[test]
fn online_set_quality_restarts_pending_resolution_with_new_tier() {
    let env = env();
    let mut config = online_config(&env, true);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    write_auth_file(&env);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("l6_quality", config, factory);
    let mut c = ctl(&env, "l6_quality");
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(980, "Pending", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    let (req_hires, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 980,
                quality: WorkerQuality::Hires,
                ..
            }
        )
    });
    assert!(c.status().unwrap().buffering);

    env.backend.clear_commands();
    let status = c.online_set_quality(OnlineQuality::Lossless).unwrap();
    assert_eq!(status.quality, OnlineQuality::Lossless);
    assert!(status.worker_started);
    assert!(env.backend.has_command(|cmd| matches!(
        cmd,
        BackendCommand::SetOnlineQuality { quality } if *quality == WorkerQuality::Lossless
    )));
    let (req_lossless, _) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::CacheAudio {
                track_id: 980,
                quality: WorkerQuality::Lossless,
                ..
            }
        )
    });
    assert_ne!(req_hires, req_lossless);
    assert!(wait_until(Duration::from_secs(2), || {
        control.commands().iter().any(|(_, cmd)| matches!(
            cmd,
            WorkerCommand::Cancel { target_request_id } if *target_request_id == req_hires
        ))
    }));

    // Late response for the old tier is ignored; the new tier plays.
    let hires_path = env.dir.path().join("cache/netease/audio/980/hires.flac");
    let lossless_path = env
        .dir
        .path()
        .join("cache/netease/audio/980/lossless.flac");
    assert!(control.respond(
        req_hires,
        Ok(WorkerResponse::CachedAudio(CachedAudio {
            track_id: 980,
            requested: WorkerQuality::Hires,
            level: "hires".into(),
            actual_quality: Some(WorkerQuality::Hires),
            file_type: "flac".into(),
            path: hires_path.clone(),
            size: 10,
            br: 0,
            cache_hit: false,
            downgraded: false,
            trial: false,
        }))
    ));
    thread::sleep(Duration::from_millis(80));
    assert!(
        !env.backend.commands().iter().any(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { cached_path, .. } if *cached_path == hires_path
        )),
        "late old-quality response must be dropped"
    );
    assert!(control.respond(
        req_lossless,
        Ok(WorkerResponse::CachedAudio(CachedAudio {
            track_id: 980,
            requested: WorkerQuality::Lossless,
            level: "lossless".into(),
            actual_quality: Some(WorkerQuality::Lossless),
            file_type: "flac".into(),
            path: lossless_path.clone(),
            size: 10,
            br: 0,
            cache_hit: false,
            downgraded: false,
            trial: false,
        }))
    ));
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::LoadCached { cached_path, .. } if *cached_path == lossless_path
        ))
    }));
    let status = c.status().unwrap();
    assert!(!status.buffering);
    assert_eq!(status.state, PlaybackState::Playing);
    assert_eq!(c.online_status().unwrap().quality, OnlineQuality::Lossless);
    server.stop();
}

#[test]
fn playlist_round_trips_remote_uri_without_corrupting_path() {
    let env = env();
    let config = online_config(&env, false);
    let mut server = env.start("l1_playlist", config);
    let mut c = ctl(&env, "l1_playlist");
    c.online_play(
        OnlineQueueAction::Replace,
        vec![online_track(990, "Remote Song", 2000)],
        Some(0),
        true,
    )
    .unwrap();
    ack(
        &mut c,
        RpcCommand::Playlist {
            action: PlaylistAction::Save {
                name: "remote-mix".into(),
                force: false,
                from_library: false,
            },
        },
    );
    let show = match c
        .request(RpcCommand::Playlist {
            action: PlaylistAction::Show {
                name: "remote-mix".into(),
            },
        })
        .unwrap()
    {
        RpcResult::PlaylistShow(detail) => detail,
        other => panic!("unexpected playlist result: {other:?}"),
    };
    assert_eq!(show.entries.len(), 1);
    assert_eq!(show.entries[0].path, "online://netease/song/990");
    assert!(show.entries[0].exists);
    assert_eq!(show.missing, 0);
    let text = fs::read_to_string(env.paths.playlists_dir().join("remote-mix.m3u8")).unwrap();
    assert!(text.contains("online://netease/song/990"), "{text}");
    assert!(!text.contains("playlists/online:/"), "{text}");
    ack(
        &mut c,
        RpcCommand::Playlist {
            action: PlaylistAction::Play {
                name: "remote-mix".into(),
            },
        },
    );
    let status = c.status().unwrap();
    assert_eq!(
        status.track.as_ref().unwrap().path,
        "online://netease/song/990"
    );
    server.stop();
}
// ---------------------------------------------------------------------------
// W11B: runtime online prefs (M-3), download -> library (M-4)
// ---------------------------------------------------------------------------

fn run_fake_download(
    env: &Env,
    session: &str,
    control: &FakeOnlineControl,
    track_id: i64,
) -> OnlineDownloadDto {
    let paths = env.paths.clone();
    let name = session.to_string();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, &name).unwrap();
        client.online_download_audio(online_track(track_id, "Song", 2000), None, false, false)
    });
    let (request_id, _) = wait_for_worker_command(control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::DownloadAudio { track, .. } if track.id == track_id)
    });
    let result = DownloadResult {
        track_id,
        path: PathBuf::from(format!("/downloads/netease/Artist/Album/{track_id}.flac")),
        file_type: "flac".into(),
        requested: WorkerQuality::Hires,
        level: "hires".into(),
        actual_quality: Some(WorkerQuality::Hires),
        br: 0,
        size: 4,
        downgraded: false,
        cover_path: None,
        lyric_path: None,
    };
    assert!(control.respond(request_id, Ok(WorkerResponse::Download(result))));
    handle.join().unwrap().expect("download result")
}

#[test]
fn online_set_prefs_updates_status_without_starting_worker_then_syncs_running_worker() {
    let env = env();
    let config = online_config(&env, true);
    write_auth_file(&env);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("prefs", config, factory);
    let mut c = ctl(&env, "prefs");

    // Worker not started: prefs update the returned status, the host's saved
    // settings and the in-memory config; nothing starts a worker or writes
    // config.toml.
    let status = c
        .online_set_prefs(Some(false), Some(4096), Some(90), Some(false), Some(true))
        .unwrap();
    assert!(!status.prefetch_next);
    assert_eq!(status.cache_max_mb, 4096);
    assert_eq!(status.cache_max_age_days, 90);
    assert!(!status.clean_on_startup);
    assert!(status.add_to_library);
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    assert_eq!(control.worker_created(), 0);
    assert!(control.commands().is_empty());
    assert!(
        !env.paths.config_file().exists(),
        "online_set_prefs must not write config.toml"
    );
    // online_status reflects the same new values (host synced).
    let again = c.online_status().unwrap();
    assert_eq!(again, status);

    // Range validation matches the config.toml bounds; invalid values are
    // rejected without changing anything.
    let err = expect_rpc_err(c.request(RpcCommand::OnlineSetPrefs {
        prefetch_next: None,
        cache_max_mb: Some(63),
        cache_max_age_days: None,
        clean_on_startup: None,
        add_to_library: None,
    }));
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let err = expect_rpc_err(c.request(RpcCommand::OnlineSetPrefs {
        prefetch_next: None,
        cache_max_mb: None,
        cache_max_age_days: Some(0),
        clean_on_startup: None,
        add_to_library: None,
    }));
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert_eq!(c.online_status().unwrap(), status);

    // Worker running: cache prefs are forwarded through SetSettings and the
    // worker's enablement is preserved (enabled stays true).
    start_fake_worker(&env, "prefs", &control);
    assert!(control.is_running());
    let status = c
        .online_set_prefs(Some(true), Some(512), Some(7), Some(true), Some(false))
        .unwrap();
    assert!(status.prefetch_next);
    assert_eq!(status.cache_max_mb, 512);
    assert_eq!(status.cache_max_age_days, 7);
    assert!(status.clean_on_startup);
    assert!(!status.add_to_library);
    assert!(status.worker_started);
    let (_, cmd) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(
            cmd,
            WorkerCommand::SetSettings { settings }
                if settings.cache_max_mb == 512
                    && settings.cache_max_age_days == 7
                    && settings.clean_on_startup
        )
    });
    match cmd {
        WorkerCommand::SetSettings { settings } => {
            assert!(settings.enabled, "SetSettings must preserve enabled=true");
        }
        other => panic!("unexpected worker command {other:?}"),
    }
    // A partial update with no Some fields changes nothing and sends no new
    // SetSettings.
    let before = control.commands().len();
    let same = c.online_set_prefs(None, None, None, None, None).unwrap();
    assert_eq!(same, status);
    thread::sleep(Duration::from_millis(60));
    assert_eq!(control.commands().len(), before);
    server.stop();
}

#[test]
fn online_set_prefs_toggles_next_prefetch_immediately() {
    let env = env();
    let mut config = online_config(&env, true);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    write_auth_file(&env);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("prefs_prefetch", config, factory);
    let mut c = ctl(&env, "prefs_prefetch");

    c.online_play(
        OnlineQueueAction::Replace,
        vec![
            online_track(960, "Current", 2000),
            online_track(961, "Next", 2000),
        ],
        Some(0),
        true,
    )
    .unwrap();
    let prefetch_requests = |control: &FakeOnlineControl| -> Vec<u64> {
        control
            .commands()
            .into_iter()
            .filter_map(|(id, cmd)| match cmd {
                WorkerCommand::CacheAudio { track_id: 961, .. } => Some(id),
                _ => None,
            })
            .collect()
    };
    assert!(wait_until(Duration::from_secs(2), || {
        !prefetch_requests(&control).is_empty()
    }));
    let first = prefetch_requests(&control);
    assert_eq!(first.len(), 1, "expected one prefetch request: {first:?}");

    // Turning prefetch off cancels the pending prefetch immediately.
    let status = c
        .online_set_prefs(Some(false), None, None, None, None)
        .unwrap();
    assert!(!status.prefetch_next);
    assert!(wait_until(Duration::from_secs(2), || {
        control.commands().iter().any(|(_, cmd)| matches!(
            cmd,
            WorkerCommand::Cancel { target_request_id } if *target_request_id == first[0]
        ))
    }));

    // Turning it back on issues a fresh prefetch right away.
    let status = c
        .online_set_prefs(Some(true), None, None, None, None)
        .unwrap();
    assert!(status.prefetch_next);
    assert!(wait_until(Duration::from_secs(2), || {
        prefetch_requests(&control).len() >= 2
    }));
    let second = prefetch_requests(&control);
    assert_ne!(
        second[0], second[1],
        "re-enabled prefetch must be a new request"
    );
    server.stop();
}

#[test]
fn online_download_add_to_library_pref_adds_downloads_root_once() {
    let env = env();
    let a = env.track("a.flac", "A", 10_000);
    let mut config = online_config(&env, true);
    config.providers.netease.quality = crate::config::NeteaseQuality::Hires;
    assert!(!config.providers.netease.download.add_to_library);
    write_auth_file(&env);
    let downloads_root = PathBuf::from(&config.providers.netease.download.directory);
    let existing_root = env.dir.path().join("music");
    let existing_string = existing_root.to_string_lossy().into_owned();
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("m4_download", config, factory);
    let mut c = ctl(&env, "m4_download");
    start_fake_worker(&env, "m4_download", &control);

    ack(
        &mut c,
        RpcCommand::SetLibraryRoots {
            paths: vec![existing_string.clone()],
        },
    );
    play_paths(&mut c, &[a.clone()]);
    assert_eq!(c.status().unwrap().state, PlaybackState::Playing);
    env.backend.clear_commands();

    // add_to_library=false (default): successful download leaves roots alone
    // and never interrupts playback.
    let dto = run_fake_download(&env, "m4_download", &control, 970);
    assert_eq!(dto.track_id, 970);
    thread::sleep(Duration::from_millis(60));
    assert!(
        !env.backend
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, BackendCommand::SetLibraryRoots { .. })),
        "add_to_library=false must not change library roots"
    );
    assert_eq!(
        c.status().unwrap().state,
        PlaybackState::Playing,
        "download must not interrupt playback"
    );

    // Turn the pref on at runtime; the next success adds downloads to the
    // existing roots (preserved, deduplicated) and triggers a rescan.
    let status = c
        .online_set_prefs(None, None, None, None, Some(true))
        .unwrap();
    assert!(status.add_to_library);
    env.backend.clear_commands();
    let dto = run_fake_download(&env, "m4_download", &control, 971);
    assert_eq!(dto.track_id, 971);
    assert!(wait_until(Duration::from_secs(2), || {
        env.backend.has_command(|cmd| matches!(
            cmd,
            BackendCommand::SetLibraryRoots { roots }
                if roots.contains(&existing_root)
                    && roots.contains(&downloads_root)
                    && roots.len() == 2
        ))
    }));
    assert!(
        !env.backend.commands().iter().any(|cmd| matches!(
            cmd,
            BackendCommand::Load { .. } | BackendCommand::LoadCached { .. }
        )),
        "download rescan must not interrupt playback"
    );
    assert_eq!(c.status().unwrap().state, PlaybackState::Playing);

    // The root is already present: another download does not rescan again.
    env.backend.clear_commands();
    let dto = run_fake_download(&env, "m4_download", &control, 972);
    assert_eq!(dto.track_id, 972);
    thread::sleep(Duration::from_millis(60));
    assert!(
        !env.backend
            .commands()
            .iter()
            .any(|cmd| matches!(cmd, BackendCommand::SetLibraryRoots { .. })),
        "existing downloads root must not trigger duplicate rescans"
    );
    server.stop();
}

// ---------------------------------------------------------------------------
// P1: recommendation / daily / personal FM / playlist cover RPCs
// ---------------------------------------------------------------------------

#[test]
fn online_recommend_daily_fm_and_playlist_cover_forward_through_fake_worker() {
    let env = env();
    let config = online_config(&env, true);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("p1_feeds", config, factory);
    let mut c = ctl(&env, "p1_feeds");

    // 1) online_recommend_playlists -> WorkerCommand::RecommendedPlaylists
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p1_feeds").unwrap();
        client.online_recommend_playlists(12)
    });
    let (request_id, cmd) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::RecommendedPlaylists { .. })
    });
    assert!(
        matches!(cmd, WorkerCommand::RecommendedPlaylists { limit: 12 }),
        "{cmd:?}"
    );
    let playlist = worker::OnlinePlaylist {
        id: 501,
        name: "通勤电波".into(),
        cover_url: Some("https://p1.music.126.net/pl.jpg".into()),
        creator: Some("云村".into()),
        creator_id: Some(9),
        track_count: 30,
        play_count: Some(123456),
        ..worker::OnlinePlaylist::default()
    };
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::RecommendedPlaylists(worker::Page {
            items: vec![playlist],
            total: None,
            limit: 12,
            offset: 0,
            has_more: false,
        }))
    ));
    let page = handle.join().unwrap().expect("recommended playlists");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, 501);
    assert_eq!(page.items[0].name, "通勤电波");
    assert_eq!(
        page.items[0].cover_url.as_deref(),
        Some("https://p1.music.126.net/pl.jpg")
    );
    assert_eq!(page.items[0].play_count, Some(123456));
    assert_eq!(page.limit, 12);
    assert_eq!(page.offset, 0);
    assert!(page.total.is_none());
    assert!(!page.has_more);

    // 2) online_daily_songs -> WorkerCommand::DailySongs (refresh ignored)
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p1_feeds").unwrap();
        client.online_daily_songs(false)
    });
    let (request_id, cmd) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::DailySongs)
    });
    assert!(matches!(cmd, WorkerCommand::DailySongs), "{cmd:?}");
    let track = worker::OnlineTrack {
        id: 601,
        title: "晚风来信".into(),
        artists: vec![worker::OnlineArtist {
            id: 7,
            name: "陈默与潮汐".into(),
            avatar_url: None,
        }],
        album: Some(worker::OnlineAlbumRef {
            id: 20,
            name: "沿海公路".into(),
            cover_url: Some("https://p1.music.126.net/al.jpg".into()),
        }),
        duration_ms: 198000,
        cover_url: Some("https://p1.music.126.net/al.jpg".into()),
        ..worker::OnlineTrack::default()
    };
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::DailySongs(worker::Page {
            items: vec![track],
            total: None,
            limit: 1,
            offset: 0,
            has_more: false,
        }))
    ));
    let page = handle.join().unwrap().expect("daily songs");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, 601);
    assert_eq!(page.items[0].title, "晚风来信");
    assert_eq!(page.items[0].duration_ms, 198000);
    assert_eq!(page.limit, 1);
    assert_eq!(page.offset, 0);
    assert!(!page.has_more);

    // 3) online_personal_fm -> WorkerCommand::PersonalFm; an unauthenticated
    // worker error maps to online_auth.
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p1_feeds").unwrap();
        client.online_personal_fm()
    });
    let (request_id, cmd) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::PersonalFm)
    });
    assert!(matches!(cmd, WorkerCommand::PersonalFm), "{cmd:?}");
    assert!(control.respond(request_id, Err(WorkerError::NotAuthenticated)));
    let error = expect_worker_rpc_err(handle.join().unwrap());
    assert_eq!(error.code, ErrorCode::OnlineAuth);
    assert!(error.message.contains("not signed in"), "{}", error.message);

    // 4) online_playlist_cover -> WorkerCommand::FetchPlaylistCover
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p1_feeds").unwrap();
        client.online_playlist_cover(
            77,
            Some("https://p1.music.126.net/p.jpg?param=300y300"),
            false,
        )
    });
    let (request_id, cmd) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::FetchPlaylistCover { .. })
    });
    match &cmd {
        WorkerCommand::FetchPlaylistCover {
            playlist_id,
            url,
            refresh,
        } => {
            assert_eq!(*playlist_id, 77);
            assert_eq!(
                url.as_deref(),
                Some("https://p1.music.126.net/p.jpg?param=300y300")
            );
            assert!(!refresh);
        }
        other => panic!("unexpected command {other:?}"),
    }
    let cover_path = env.dir.path().join("cache/netease/covers/playlists/77.jpg");
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::PlaylistCover(worker::PlaylistCover {
            playlist_id: 77,
            path: cover_path.clone(),
            file_type: "jpg".into(),
            size: 2048,
            cache_hit: false,
        }))
    ));
    let cover = handle.join().unwrap().expect("playlist cover");
    assert_eq!(cover.playlist_id, 77);
    assert_eq!(cover.path, cover_path.to_string_lossy());
    assert_eq!(cover.file_type, "jpg");
    assert_eq!(cover.size, 2048);
    assert!(!cover.cache_hit);

    let status = c.online_status().unwrap();
    assert!(status.worker_started);
    assert_eq!(status.requests_sent, 4);
    server.stop();
}

#[test]
fn online_cached_playlist_cover_is_served_without_worker() {
    let env = env();
    let config = online_config(&env, false);
    let cache_dir = env.dir.path().join("cache");
    let layout = crate::online::cache::CacheLayout::new(&cache_dir);
    let bytes = b"\xFF\xD8\xFF\xE0playlist-cover";
    crate::online::cache::store_playlist_cover(&layout, 321, "jpg", bytes).unwrap();
    let mut server = env.start("p1_playlist_cover", config);
    let mut c = ctl(&env, "p1_playlist_cover");

    let cover = c.online_playlist_cover(321, None, false).unwrap();
    assert!(cover.cache_hit);
    assert_eq!(cover.playlist_id, 321);
    assert_eq!(
        cover.path,
        layout.playlist_cover_path(321, "jpg").to_string_lossy()
    );
    assert_eq!(cover.file_type, "jpg");
    assert_eq!(cover.size, bytes.len() as u64);

    // refresh=true bypasses the cache and is gated while disabled.
    let error = expect_worker_rpc_err(c.online_playlist_cover(321, None, true));
    assert_eq!(error.code, ErrorCode::OnlineDisabled);
    // Cache miss while disabled is likewise gated without starting a worker.
    let error = expect_worker_rpc_err(c.online_playlist_cover(999, None, false));
    assert_eq!(error.code, ErrorCode::OnlineDisabled);
    // Invalid id is rejected locally.
    let error = expect_worker_rpc_err(c.online_playlist_cover(0, None, false));
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    let status = c.online_status().unwrap();
    assert!(!status.worker_started);
    assert_eq!(status.requests_sent, 0);
    server.stop();
}

#[test]
fn online_read_timeouts_cover_recommend_daily_fm_and_playlist_cover() {
    for command in [
        RpcCommand::OnlineRecommendPlaylists { limit: 10 },
        RpcCommand::OnlineDailySongs { refresh: false },
        RpcCommand::OnlinePersonalFm,
        RpcCommand::OnlineLikedSongs,
        RpcCommand::OnlineSetSongLike {
            track_id: 77,
            like: true,
        },
        RpcCommand::OnlinePlaylistCover {
            playlist_id: 1,
            url: None,
            refresh: false,
        },
    ] {
        assert_eq!(
            online_timeout_for(&command),
            super::client::ONLINE_READ_TIMEOUT,
            "{command:?}"
        );
    }
}

/// Like `wait_for_worker_command` but only considers commands appended
/// after `skip`, so repeated variants (two `LikedSongs` calls) each wait
/// for their own fresh command instead of matching an earlier one.
fn wait_for_worker_command_after<F: Fn(&WorkerCommand) -> bool>(
    control: &FakeOnlineControl,
    skip: usize,
    timeout: Duration,
    predicate: F,
) -> (u64, WorkerCommand) {
    let mut found: Option<(u64, WorkerCommand)> = None;
    let ok = wait_until(timeout, || {
        if let Some(pair) = control
            .commands()
            .into_iter()
            .skip(skip)
            .find(|(_, command)| predicate(command))
        {
            found = Some(pair);
            true
        } else {
            false
        }
    });
    assert!(
        ok,
        "expected worker command was not observed after {skip}; saw {:?}",
        control.commands()
    );
    found.expect("worker command")
}

#[test]
fn online_liked_songs_and_set_song_like_forward_through_fake_worker() {
    let env = env();
    let config = online_config(&env, true);
    let (factory, control) = FakeOnlineFactory::new();
    let mut server = env.start_with_fake_online("p5_liked", config, factory);
    let mut c = ctl(&env, "p5_liked");

    // 1) online_liked_songs -> WorkerCommand::LikedSongs
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p5_liked").unwrap();
        client.online_liked_songs()
    });
    let (request_id, cmd) = wait_for_worker_command(&control, Duration::from_secs(2), |cmd| {
        matches!(cmd, WorkerCommand::LikedSongs)
    });
    assert!(matches!(cmd, WorkerCommand::LikedSongs), "{cmd:?}");
    assert!(control.respond(request_id, Ok(WorkerResponse::LikedSongs(vec![3, 42, 9001]))));
    let liked = handle.join().unwrap().expect("liked songs");
    assert_eq!(liked.ids, vec![3, 42, 9001]);

    // 2) unauthenticated worker error maps to online_auth
    let seen = control.commands().len();
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p5_liked").unwrap();
        client.online_liked_songs()
    });
    let (request_id, cmd) =
        wait_for_worker_command_after(&control, seen, Duration::from_secs(2), |cmd| {
            matches!(cmd, WorkerCommand::LikedSongs)
        });
    assert!(matches!(cmd, WorkerCommand::LikedSongs), "{cmd:?}");
    assert!(control.respond(request_id, Err(WorkerError::NotAuthenticated)));
    let error = expect_worker_rpc_err(handle.join().unwrap());
    assert_eq!(error.code, ErrorCode::OnlineAuth);
    assert!(error.message.contains("not signed in"), "{}", error.message);

    // 3) online_set_song_like -> WorkerCommand::SetSongLike (like)
    let seen = control.commands().len();
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p5_liked").unwrap();
        client.online_set_song_like(77, true)
    });
    let (request_id, cmd) =
        wait_for_worker_command_after(&control, seen, Duration::from_secs(2), |cmd| {
            matches!(cmd, WorkerCommand::SetSongLike { .. })
        });
    assert!(
        matches!(
            cmd,
            WorkerCommand::SetSongLike {
                track_id: 77,
                like: true
            }
        ),
        "{cmd:?}"
    );
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::SongLike {
            track_id: 77,
            liked: true,
        })
    ));
    let dto = handle.join().unwrap().expect("set song like");
    assert_eq!(
        dto,
        OnlineSongLikeDto {
            track_id: 77,
            liked: true
        }
    );

    // 4) unlike (like=false) round-trips the echoed state.
    let seen = control.commands().len();
    let paths = env.paths.clone();
    let handle = thread::spawn(move || {
        let mut client = SessionClient::connect_ctl(&paths, "p5_liked").unwrap();
        client.online_set_song_like(77, false)
    });
    let (request_id, cmd) =
        wait_for_worker_command_after(&control, seen, Duration::from_secs(2), |cmd| {
            matches!(cmd, WorkerCommand::SetSongLike { .. })
        });
    assert!(
        matches!(
            cmd,
            WorkerCommand::SetSongLike {
                track_id: 77,
                like: false
            }
        ),
        "{cmd:?}"
    );
    assert!(control.respond(
        request_id,
        Ok(WorkerResponse::SongLike {
            track_id: 77,
            liked: false,
        })
    ));
    let dto = handle.join().unwrap().expect("unlike");
    assert_eq!(
        dto,
        OnlineSongLikeDto {
            track_id: 77,
            liked: false
        }
    );

    // 5) non-positive track id is rejected locally without sending a command.
    let error = expect_worker_rpc_err(c.online_set_song_like(0, true));
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    let status = c.online_status().unwrap();
    assert!(status.worker_started);
    assert_eq!(status.requests_sent, 4);
    server.stop();
}


