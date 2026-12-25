//! Integration-style tests for the session daemon. Every test uses a
//! temporary home directory and temporary Unix sockets; nothing touches the
//! real HOME/state and no sound card is needed.

use std::collections::HashMap;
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

use super::backend::{absolutize, BackendCommand, BackendEvent, BackendEventTx, SessionBackend};
use super::client::{ClientError, SessionClient};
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
    assert_eq!(empty.volume, 80);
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
    assert_eq!(snapshot.volume, 80);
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
    };
    write_snapshot(&env, "noresume", &resume_snapshot);
    let mut config = env.config(0, true, 10);
    config.playback.resume = false;
    let mut server = env.start("noresume", config);
    let mut client = ctl(&env, "noresume");
    let status = expect_status(client.request(RpcCommand::Status { json: true }));
    assert_eq!(status.state, PlaybackState::Stopped);
    assert_eq!(status.queue_len, 0);
    assert_eq!(status.volume, 80);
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
    assert_eq!(status.volume, 80);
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
    assert_eq!(status.volume, 80);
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
    assert_eq!(status.volume, 80);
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
    assert_eq!(snap.volume, 80);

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
    assert_eq!(snap.volume, 80);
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

