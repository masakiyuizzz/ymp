//! Session actor: single-threaded owner of the queue, playback state and
//! persistence. RPC commands, backend events and shutdown requests all arrive
//! through one channel, so every state transition is serialized here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{Config, Paths};
use crate::core::track_source::{
    is_remote_path, is_remote_uri, netease_song_id, online_track_to_track, track_is_remote,
};
use crate::core::{
    AdvanceOutcome, PlaybackMode, PlaybackOrder, Queue, RemoveOutcome, Repeat, Track,
};
use crate::online::{
    self as netease, AuthSnapshot, Command as OnlineCommand, ProviderError, Quality as WorkerQuality,
};

use super::backend::{
    absolutize, BackendCommand, BackendEvent, SessionBackend,
};
use super::fsutil::now_rfc3339;
use super::online::{
    self as online_host, auth_snapshot_dto, config_write_notice, online_notice_from_error,
    online_track_meta_from_track, progress_event, response_to_rpc_result, rpc_error_from_provider,
    track_for_remote_uri, AuthUpdate, CacheSweep, OnlineHost,
};
use super::playlist;
use super::protocol::*;
use super::server::{ServerOptions, ServerShared};
use super::snapshot::{
    load_snapshot, save_snapshot, SessionSnapshot, SnapshotLoad, SNAPSHOT_VERSION,
};

/// How long a dirty state waits before it is written to disk.
pub(crate) const SAVE_DEBOUNCE: Duration = Duration::from_millis(150);
/// Upper bound for one wait slice in the actor loop.
const WAIT_CAP: Duration = Duration::from_secs(30);
/// Poll cadence for online worker events while the lazy worker is running.
const ONLINE_POLL_WAIT: Duration = Duration::from_millis(10);
/// Deadline for an in-flight async online RPC: the worker's own 15 s request
/// timeout plus a grace margin. Tests use a short value so timeout handling
/// can be exercised without sleeping.
#[cfg(not(test))]
const ONLINE_RPC_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const ONLINE_RPC_TIMEOUT: Duration = Duration::from_millis(300);
/// Longer budget for cache/download/cleanup requests (progress events renew
/// the deadline).
const ONLINE_RPC_LONG_TIMEOUT: Duration = Duration::from_secs(300);

/// How an in-flight online RPC result is turned into a wire response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnlineRpcKind {
    /// Catalog/audio/cache/lyrics/cover: generic response conversion.
    Plain,
    /// Commands answered with `Response::Ack`.
    Ack,
    /// Commands answered with `Response::Auth(AuthSnapshot)`.
    Auth,
    /// QR login start.
    QrStart,
    /// QR login poll.
    QrPoll,
    /// Logout (stops the worker after the auth snapshot is recorded).
    Logout,
}

struct PendingOnlineRpc {
    client_id: u64,
    rpc_id: Option<u64>,
    kind: OnlineRpcKind,
    track_id_hint: Option<i64>,
    /// Absolute deadline after which the actor fails the RPC locally and asks
    /// the worker to cancel it.
    deadline: Instant,
    /// Album directory of an in-flight `OnlineDownloadAudio` RPC, protected
    /// from `online_clear_downloads` while the RPC is pending.
    download_dir: Option<PathBuf>,
}

/// Current remote track awaiting `CacheAudio`.
struct PendingCurrentRemote {
    generation: u64,
    track_path: PathBuf,
    track_id: i64,
    quality: WorkerQuality,
    request_id: u64,
    position_ms: u64,
    autoplay: bool,
    deadline: Instant,
}

/// Background prefetch of the next remote track.
struct PendingPrefetch {
    generation: u64,
    track_path: PathBuf,
    track_id: i64,
    quality: WorkerQuality,
    request_id: u64,
    deadline: Instant,
}

/// Routing token for an online request owned by the playback pipeline.
enum PlaybackRequest {
    Current { generation: u64 },
    Prefetch { generation: u64 },
}

#[derive(Default)]
struct OnlinePlayback {
    /// Bumped on every current-track change / stop; stale results are dropped.
    generation: u64,
    pending_current: Option<PendingCurrentRemote>,
    pending_prefetch: Option<PendingPrefetch>,
    loaded_generation: Option<u64>,
    requests: HashMap<u64, PlaybackRequest>,
}

/// Messages handled by the session actor.
pub(crate) enum ActorMsg {
    Attach {
        role: ClientRole,
        tx: Sender<String>,
        stream: UnixStream,
        reply: SyncSender<Option<u64>>,
    },
    Request {
        client_id: u64,
        request: SessionRequest,
    },
    Detach {
        client_id: u64,
    },
    Backend(BackendEvent),
    Shutdown {
        reason: ShutdownReason,
    },
}

pub(crate) struct ClientEntry {
    pub(crate) role: ClientRole,
    pub(crate) tx: Sender<String>,
    pub(crate) stream: UnixStream,
}

struct ExecOutcome {
    result: RpcResult,
    status_changed: bool,
    queue_changed: bool,
    library_changed: bool,
    dirty: bool,
    notices: Vec<Notice>,
    shutdown: Option<ShutdownReason>,
}

impl ExecOutcome {
    fn new(result: RpcResult) -> Self {
        Self {
            result,
            status_changed: false,
            queue_changed: false,
            library_changed: false,
            dirty: false,
            notices: Vec::new(),
            shutdown: None,
        }
    }

    fn ack(message: impl Into<String>) -> Self {
        Self::new(RpcResult::ack(message))
    }
}

pub(crate) struct SessionActor {
    session: String,
    pid: u32,
    app_version: String,
    paths: Paths,
    config: Config,
    backend: Arc<dyn SessionBackend>,
    queue: Queue,
    state: PlaybackState,
    position_ms: u64,
    volume: u8,
    muted: bool,
    library_roots: Vec<PathBuf>,
    clients: HashMap<u64, ClientEntry>,
    next_client_id: u64,
    pending_notices: Vec<Notice>,
    dirty_since: Option<Instant>,
    idle_since: Option<Instant>,
    shutdown_reason: Option<ShutdownReason>,
    save_warned: bool,
    /// Consecutive track-level playback failures since the last successful
    /// Started / user-driven track change / new queue.
    consecutive_failures: usize,
    /// Mirrors the engine's buffering flag (StatusSnapshot.buffering).
    buffering: bool,
    /// Last spectrum pump state pushed to the backend.
    spectrum_active: bool,
    /// Lazily started online provider host (no worker until needed).
    online: OnlineHost,
    /// Remote playback resolution / prefetch state.
    online_playback: OnlinePlayback,
    /// Online RPCs waiting for a worker response.
    pending_online_rpcs: HashMap<u64, PendingOnlineRpc>,
    /// Structured online notices queued for broadcast.
    pending_online_notices: Vec<OnlineNoticeEvent>,
    /// Plain notices queued by online paths (broadcast alongside).
    pending_plain_notices: Vec<Notice>,
}

impl SessionActor {
    /// Build the actor, restoring the persisted snapshot when
    /// restore && playback.resume are enabled (docs/ymp.md section 3.1).
    pub(crate) fn new(options: &ServerOptions) -> Self {
        let session = options.session.clone();
        let config = options.config.clone();
        let backend = options.backend.clone();
        let state_path = options.paths.session_state(&session);
        let mut pending_notices: Vec<Notice> = Vec::new();
        let mut pending_online_notices: Vec<OnlineNoticeEvent> = Vec::new();
        let mut library_roots = options.library_roots.clone();
        let mut volume = config.playback.volume.min(100);
        let mut muted = false;
        let mut position_ms = 0u64;
        let mut state = PlaybackState::Stopped;
        let mut queue = Queue::new(
            config.playback.default_mode.mode(),
            config.playback.history_limit,
        );
        let mut load_plan: Option<(Track, bool)> = None;
        // Online host: cheap, no thread, no network. The worker is created
        // lazily only when an explicit online operation needs it.
        let online_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let online_home = online_host::default_home_for_paths(&options.paths);
        let online = OnlineHost::new_from_config(
            &config,
            &options.paths,
            online_home.as_deref(),
            &online_cwd,
        );
        #[cfg(test)]
        let online = {
            let mut online = online;
            if let Some(factory) = options.online_fake.as_ref() {
                online.install_fake_worker_factory(factory.clone());
            }
            online
        };

        if options.restore && config.playback.resume {
            match load_snapshot(&state_path) {
                SnapshotLoad::Missing => {}
                SnapshotLoad::Ignored { reason, backup } => {
                    let suffix = match backup {
                        Some(path) => format!("; moved to {}", path.display()),
                        None => String::new(),
                    };
                    pending_notices.push(Notice::new(
                        NoticeKind::Warning,
                        format!("ignored previous session state: {reason}{suffix}"),
                    ));
                }
                SnapshotLoad::Loaded(snap) => {
                    let mode = PlaybackMode::new(snap.order, snap.repeat);
                    let mut restored_queue = Queue::new(mode, config.playback.history_limit);
                    let mut kept: Vec<(usize, Track)> = Vec::new();
                    let mut missing = 0usize;
                    for (index, raw) in snap.queue.iter().enumerate() {
                        let path = PathBuf::from(raw);
                        if is_remote_path(&path) {
                            // Remote entries are never pruned as missing
                            // files; metadata comes from the snapshot map or
                            // the cache meta/placeholder.
                            let track = match snap.remote_tracks.get(raw) {
                                Some(saved) => {
                                    let mut saved = saved.clone();
                                    saved.path = path.clone();
                                    saved
                                }
                                None => {
                                    track_for_remote_uri(&path, &online.paths().cache_dir)
                                }
                            };
                            kept.push((index, track));
                            continue;
                        }
                        if !backend.exists(&path) {
                            missing += 1;
                            continue;
                        }
                        kept.push((index, backend.track_for_path(&path)));
                    }
                    let mut current_missing = false;
                    let pos = if let Some(now) = snap.now.as_deref() {
                        let wanted = Path::new(now);
                        match kept.iter().position(|(_, track)| track.path == wanted) {
                            Some(index) => Some(index),
                            None => {
                                current_missing = true;
                                // Removing the current entry moves to the next
                                // entry that shifted into its slot.
                                match snap.queue_pos {
                                    Some(qp) => kept
                                        .iter()
                                        .position(|(original, _)| *original > qp),
                                    None => None,
                                }
                            }
                        }
                    } else if let Some(qp) = snap.queue_pos {
                        if kept.is_empty() {
                            None
                        } else {
                            let before = kept.iter().filter(|(o, _)| *o < qp).count();
                            Some(before.min(kept.len() - 1))
                        }
                    } else {
                        None
                    };
                    let tracks: Vec<Track> = kept.into_iter().map(|(_, track)| track).collect();
                    restored_queue.load(tracks, pos);
                    let mut restored_position = snap.position_ms;
                    if let Some(track) = restored_queue.current() {
                        let duration = backend
                            .duration_ms(track)
                            .filter(|d| *d > 0)
                            .unwrap_or(track.duration_ms);
                        if duration > 0 && restored_position > duration {
                            restored_position = duration;
                            pending_notices.push(Notice::new(
                                NoticeKind::Warning,
                                format!(
                                    "restored playback position clamped to track length ({duration} ms)"
                                ),
                            ));
                        }
                    } else {
                        restored_position = 0;
                    }
                    if missing > 0 {
                        pending_notices.push(Notice::new(
                            NoticeKind::MissingFiles,
                            format!("removed {missing} missing file(s) from restored queue"),
                        ));
                    }
                    if current_missing {
                        pending_notices.push(Notice::new(
                            NoticeKind::MissingFiles,
                            "the previously playing track is missing; removed it from the restored queue",
                        ));
                    }
                    // Explicit CLI roots win; otherwise restore the snapshot roots.
                    if library_roots.is_empty() && !snap.library_roots.is_empty() {
                        library_roots = snap.library_roots.iter().map(PathBuf::from).collect();
                    }
                    volume = snap.volume.min(100);
                    muted = snap.muted;
                    let restored_state = if let Some(track) = restored_queue.current() {
                        let playing = config.playback.restore_playback;
                        load_plan = Some((track.clone(), playing));
                        if playing {
                            PlaybackState::Playing
                        } else {
                            PlaybackState::Paused
                        }
                    } else {
                        PlaybackState::Stopped
                    };
                    queue = restored_queue;
                    position_ms = restored_position;
                    state = restored_state;
                }
            }
        }
        // Bring the real backend in line with the restored/initial session
        // state before the first request arrives.
        backend.command(BackendCommand::SetLibraryRoots {
            roots: library_roots.clone(),
        });
        backend.command(BackendCommand::SetVolume { volume, muted });
        backend.command(BackendCommand::SetOnlineQuality {
            quality: online.quality(),
        });
        if let Some((track, autoplay)) = load_plan {
            if track_is_remote(&track) {
                let quality = online.quality();
                let resolved = netease_song_id(&track.path).and_then(|id| {
                    if let Some(hit) = online.lookup_cached_exact(id, quality) {
                        Some((hit, false))
                    } else {
                        online
                            .lookup_cached_fallback(id, quality)
                            .map(|hit| (hit, true))
                    }
                });
                if let Some((hit, fallback)) = resolved {
                    if fallback {
                        let (plain, structured) =
                            quality_fallback_notices(hit.track_id, quality, &hit, None);
                        pending_notices.push(plain);
                        pending_online_notices.push(structured);
                    }
                    backend.command(BackendCommand::LoadCached {
                        track,
                        cached_path: hit.path,
                        position_ms,
                        autoplay,
                    });
                } else {
                    // Never start the worker or network during restore: keep
                    // the entry, stay paused and wait for an explicit play.
                    state = PlaybackState::Paused;
                    position_ms = 0;
                    pending_notices.push(Notice::new(
                        NoticeKind::Warning,
                        format!(
                            "online track is queued but not cached yet; press play to fetch: {}",
                            track.display_title()
                        ),
                    ));
                }
            } else {
                backend.command(BackendCommand::Load {
                    track,
                    position_ms,
                    autoplay,
                });
            }
        }

        let mut actor = Self {
            session,
            pid: std::process::id(),
            app_version: APP_VERSION.to_string(),
            paths: options.paths.clone(),
            config,
            backend,
            queue,
            state,
            position_ms,
            volume,
            muted,
            library_roots,
            clients: HashMap::new(),
            next_client_id: 1,
            pending_notices,
            dirty_since: None,
            idle_since: None,
            shutdown_reason: None,
            save_warned: false,
            consecutive_failures: 0,
            buffering: false,
            spectrum_active: false,
            online,
            online_playback: OnlinePlayback::default(),
            pending_online_rpcs: HashMap::new(),
            pending_online_notices,
            pending_plain_notices: Vec::new(),
        };
        // Restored startup/preload never starts the online worker or performs
        // network I/O: only a local/cached gapless successor is handed to the
        // backend here. Online prefetch begins on later playback commands or
        // track transitions.
        if let Some(track) = actor.queue.current().cloned() {
            if track_is_remote(&track) {
                let cached = netease_song_id(&track.path)
                    .and_then(|id| actor.online.lookup_cached_audio(id, actor.online.quality()))
                    .is_some();
                if cached {
                    actor.online_playback.loaded_generation =
                        Some(actor.online_playback.generation);
                }
            }
        }
        let next = if actor.shutdown_reason.is_some() || actor.state == PlaybackState::Stopped {
            None
        } else {
            actor.next_after_current()
        };
        match next {
            Some(track) if track_is_remote(&track) => {
                if let Some(cached_path) = actor.next_preload_cached_path(&track) {
                    actor.backend.command(BackendCommand::SetNextCached {
                        track,
                        cached_path,
                    });
                } else {
                    actor.backend.command(BackendCommand::SetNext { track: None });
                }
            }
            other => actor.backend.command(BackendCommand::SetNext { track: other }),
        }
        actor
    }

    pub(crate) fn startup_notices(&self) -> Vec<Notice> {
        self.pending_notices.clone()
    }

    // ---- thread entry / loop -------------------------------------------

    pub(crate) fn run(mut self, rx: Receiver<ActorMsg>, shared: Arc<ServerShared>) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.actor_loop(&rx, &shared);
        }));
        if result.is_err() {
            eprintln!("ymp daemon: session actor panicked; attempting to save state");
            self.shutdown_reason = Some(ShutdownReason::Panic);
            shared.set_exit_reason(ShutdownReason::Panic);
            self.save_now(&shared);
            self.broadcast_shutdown(ShutdownReason::Panic);
        }
        self.spectrum_active = false;
        self.backend
            .command(BackendCommand::SetSpectrumActive(false));
        self.backend.command(BackendCommand::Shutdown);
        self.backend.shutdown();
        // Gracefully stop the lazily started online worker (if any).
        self.online.shutdown();
        for (_, client) in self.clients.drain() {
            let _ = client.stream.shutdown(std::net::Shutdown::Read);
        }
        shared.mark_actor_done();
    }

    fn actor_loop(&mut self, rx: &Receiver<ActorMsg>, shared: &Arc<ServerShared>) {
        let autosave_secs = self.config.session.autosave_secs;
        let mut next_autosave = if autosave_secs > 0 {
            Some(Instant::now() + Duration::from_secs(autosave_secs as u64))
        } else {
            None
        };
        loop {
            let now = Instant::now();
            self.drain_online_events(shared);
            self.tick(now, &mut next_autosave, shared);
            if self.shutdown_reason.is_some() {
                break;
            }
            let wait = self.next_wait(now, next_autosave);
            match rx.recv_timeout(wait) {
                Ok(msg) => self.handle_msg(msg, shared),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.prepare_shutdown(ShutdownReason::StopRequested, shared);
                    let reason = ShutdownReason::StopRequested;
                    self.broadcast_shutdown(reason);
                    break;
                }
            }
        }
    }

    fn tick(
        &mut self,
        now: Instant,
        next_autosave: &mut Option<Instant>,
        shared: &Arc<ServerShared>,
    ) {
        if self.shutdown_reason.is_some() {
            return;
        }
        self.expire_online_requests(now, shared);
        let idle = self.config.session.idle_exit_secs;
        let eligible = self.ui_clients() == 0
            && self.state != PlaybackState::Playing
            && idle > 0
            && !self.clients.values().any(|c| c.role == ClientRole::Ui);
        if eligible {
            let since = *self.idle_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(idle as u64) {
                self.prepare_shutdown(ShutdownReason::Idle, shared);
                self.broadcast_shutdown(ShutdownReason::Idle);
                return;
            }
        } else {
            self.idle_since = None;
        }
        let mut save = false;
        if let Some(dirty) = self.dirty_since {
            if now.duration_since(dirty) >= SAVE_DEBOUNCE {
                save = true;
            }
        }
        if let Some(deadline) = *next_autosave {
            if now >= deadline {
                save = true;
                let secs = self.config.session.autosave_secs.max(1) as u64;
                *next_autosave = Some(now + Duration::from_secs(secs));
            }
        }
        if save {
            self.save_now(shared);
        }
    }

    fn next_wait(&self, now: Instant, next_autosave: Option<Instant>) -> Duration {
        let mut wait = WAIT_CAP;
        if let Some(since) = self.idle_since {
            let idle = self.config.session.idle_exit_secs;
            if idle > 0 {
                let deadline = since + Duration::from_secs(idle as u64);
                wait = wait.min(deadline.saturating_duration_since(now));
            }
        }
        if let Some(dirty) = self.dirty_since {
            wait = wait.min((dirty + SAVE_DEBOUNCE).saturating_duration_since(now));
        }
        if let Some(deadline) = next_autosave {
            wait = wait.min(deadline.saturating_duration_since(now));
        }
        if self.online.has_worker() {
            wait = wait.min(ONLINE_POLL_WAIT);
        }
        wait.max(Duration::from_millis(1))
    }

    /// Fail in-flight online work whose deadline elapsed: answer pending RPCs
    /// with a structured timeout error, cancel the worker request, and drop
    /// the pending playback state (a timed-out current resolution may fall
    /// back to another cached tier because Timeout is worker-unavailable).
    fn expire_online_requests(&mut self, now: Instant, shared: &Arc<ServerShared>) {
        if !self.pending_online_rpcs.is_empty() {
            let expired: Vec<u64> = self
                .pending_online_rpcs
                .iter()
                .filter(|(_, pending)| now >= pending.deadline)
                .map(|(request_id, _)| *request_id)
                .collect();
            for request_id in expired {
                let Some(pending) = self.pending_online_rpcs.remove(&request_id) else {
                    continue;
                };
                self.online.cancel_request(request_id);
                let error = rpc_error_from_provider(&ProviderError::Timeout);
                self.send_response(
                    pending.client_id,
                    SessionResponse::error(pending.rpc_id, error),
                );
            }
        }
        let current_expired = self
            .online_playback
            .pending_current
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline);
        if current_expired {
            if let Some(pending) = self.online_playback.pending_current.take() {
                let request_id = pending.request_id;
                if self.online_playback.requests.remove(&request_id).is_some() {
                    self.online.cancel_request(request_id);
                }
                self.handle_current_resolve_failure(
                    pending,
                    Some(request_id),
                    &ProviderError::Timeout,
                    shared,
                );
            }
        }
        let prefetch_expired = self
            .online_playback
            .pending_prefetch
            .as_ref()
            .is_some_and(|prefetch| now >= prefetch.deadline);
        if prefetch_expired {
            if let Some(prefetch) = self.online_playback.pending_prefetch.take() {
                if self
                    .online_playback
                    .requests
                    .remove(&prefetch.request_id)
                    .is_some()
                {
                    self.online.cancel_request(prefetch.request_id);
                }
            }
        }
    }

    // ---- message dispatch ----------------------------------------------

    fn handle_msg(&mut self, msg: ActorMsg, shared: &Arc<ServerShared>) {
        match msg {
            ActorMsg::Attach {
                role,
                tx,
                stream,
                reply,
            } => {
                let id = self.next_client_id;
                self.next_client_id += 1;
                self.clients.insert(
                    id,
                    ClientEntry {
                        role,
                        tx: tx.clone(),
                        stream,
                    },
                );
                if role == ClientRole::Ui {
                    self.idle_since = None;
                }
                let status = self.status_snapshot();
                let hello = ServerHello {
                    v: PROTOCOL_VERSION,
                    protocol: PROTOCOL_VERSION,
                    app_version: self.app_version.clone(),
                    role,
                    session: self.session.clone(),
                    pid: self.pid,
                    background: self.config.session.background,
                    status: status.clone(),
                };
                self.send_to_tx(&tx, &ServerMessage::HelloOk(hello));
                let notices: Vec<Notice> = self.pending_notices.drain(..).collect();
                for notice in notices {
                    self.send_to_tx(&tx, &ServerMessage::Event(SessionEvent::notice(notice)));
                }
                let _ = reply.send(Some(id));
                shared.set_status(status);
                if role == ClientRole::Ui {
                    self.broadcast_status(shared);
                }
            }
            ActorMsg::Detach { client_id } => {
                let removed = self.clients.remove(&client_id);
                if let Some(entry) = removed {
                    let _ = entry.stream.shutdown(std::net::Shutdown::Read);
                    if entry.role == ClientRole::Ui {
                        if self.ui_clients() == 0
                            && !self.config.session.background
                            && self.shutdown_reason.is_none()
                        {
                            // Old behaviour: closing the UI stops playback and
                            // ends the session.
                            self.prepare_shutdown(ShutdownReason::BackgroundOff, shared);
                            self.broadcast_shutdown(ShutdownReason::BackgroundOff);
                        } else if self.shutdown_reason.is_none() {
                            self.broadcast_status(shared);
                        }
                    }
                }
            }
            ActorMsg::Request { client_id, request } => {
                self.handle_request_msg(client_id, request, shared)
            }
            ActorMsg::Backend(event) => self.handle_backend_event(event, shared),
            ActorMsg::Shutdown { reason } => {
                if self.shutdown_reason.is_none() {
                    self.prepare_shutdown(reason, shared);
                    self.broadcast_shutdown(reason);
                }
            }
        }
        // Broadcast notices queued by online paths, then keep the backend
        // spectrum pump in sync with the client/playback state.
        self.flush_online_notices();
        self.sync_spectrum();
    }

    fn handle_request_msg(
        &mut self,
        client_id: u64,
        request: SessionRequest,
        shared: &Arc<ServerShared>,
    ) {
        if self.shutdown_reason.is_some() {
            let resp = SessionResponse::error(
                request.id,
                RpcError::new(ErrorCode::Internal, "session is shutting down"),
            );
            self.send_response(client_id, resp);
            return;
        }
        let id = request.id;
        if self.needs_async_online(&request.command) {
            self.start_online_rpc(client_id, id, request.command);
            self.flush_online_notices();
            return;
        }
        match self.execute(request.command) {
            Ok(exec) => {
                let response = SessionResponse::ok(id, exec.result);
                if let Some(reason) = exec.shutdown {
                    self.prepare_shutdown(reason, shared);
                    self.send_response(client_id, response);
                    self.broadcast_shutdown(reason);
                    return;
                }
                self.send_response(client_id, response);
                // Any command may have changed the current track or queue
                // order; keep the engine's gapless successor in sync.
                self.refresh_next_preload();
                if exec.dirty {
                    self.mark_dirty();
                }
                for notice in exec.notices {
                    self.broadcast_notice(notice);
                }
                if exec.queue_changed {
                    let queue = self.queue_snapshot();
                    self.broadcast(&ServerMessage::Event(SessionEvent::queue(queue)));
                }
                if exec.status_changed {
                    self.broadcast_status(shared);
                }
                if exec.library_changed {
                    self.broadcast_library();
                }
            }
            Err(error) => {
                self.send_response(client_id, SessionResponse::error(id, error));
            }
        }
        self.flush_online_notices();
    }

    fn handle_backend_event(&mut self, event: BackendEvent, shared: &Arc<ServerShared>) {
        if self.shutdown_reason.is_some() {
            return;
        }
        match event {
            BackendEvent::Position { position_ms } => {
                if self.state == PlaybackState::Stopped {
                    return;
                }
                let Some(track) = self.queue.current() else {
                    return;
                };
                let duration = self.track_duration_ms(track);
                let clamped = if duration > 0 {
                    position_ms.min(duration)
                } else {
                    position_ms
                };
                if clamped != self.position_ms {
                    self.position_ms = clamped;
                    self.mark_dirty();
                    self.broadcast_status(shared);
                }
            }
            BackendEvent::Started { path: _ } => {
                // A track actually became audible: reset the failure streak.
                self.consecutive_failures = 0;
            }
            BackendEvent::Ended => {
                if self.state != PlaybackState::Playing {
                    return;
                }
                let outcome = self.queue.advance_natural();
                let exec = self.apply_advance(outcome, "playing");
                if exec.dirty {
                    self.mark_dirty();
                }
                if exec.status_changed {
                    self.broadcast_status(shared);
                }
                self.refresh_next_preload();
            }
            BackendEvent::Error {
                message,
                track_error,
                path,
            } => {
                // Surface every failure with path + reason.
                self.broadcast_notice(Notice::new(NoticeKind::Error, message.clone()));
                // Output-device failures (track_error=false) never advance the
                // queue: the engine reconnects and keeps the current track.
                if !track_error || self.state != PlaybackState::Playing {
                    return;
                }
                // Ignore errors for other tracks (for example a preloaded
                // successor that failed to open while the current one plays).
                let current_path = self.queue.current().map(|t| t.path.clone());
                let current_is_remote =
                    current_path.as_deref().map(is_remote_path).unwrap_or(false);
                let is_current = match (&path, &current_path) {
                    (Some(failed), Some(current)) => failed == current,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if !is_current {
                    return;
                }
                if current_is_remote {
                    // Remote playback failures never auto-skip: keep the queue
                    // entry, pause and report a structured notice so the user
                    // can retry or move on manually. (Local items keep the
                    // existing bounded auto-skip below.)
                    self.online_playback.loaded_generation = None;
                    self.buffering = false;
                    self.state = PlaybackState::Paused;
                    self.backend.command(BackendCommand::Stop);
                    let track_id = current_path.as_deref().and_then(netease_song_id);
                    self.pending_online_notices.push(OnlineNoticeEvent {
                        kind: NoticeKind::Error,
                        code: "playback_error".to_string(),
                        message: format!("online playback failed: {message}"),
                        track_id,
                        request_id: None,
                        retryable: true,
                        needs_login: false,
                    });
                    self.mark_dirty();
                    self.broadcast_status(shared);
                    self.refresh_next_preload();
                    return;
                }
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let limit = self.queue.len().max(1);
                if self.consecutive_failures >= limit {
                    // Stop after trying each queue entry once; keep queue and
                    // the error notices so the UI can explain what happened.
                    self.state = PlaybackState::Stopped;
                    self.position_ms = 0;
                    self.backend.command(BackendCommand::Stop);
                    self.broadcast_notice(Notice::new(
                        NoticeKind::Warning,
                        format!(
                            "stopped after {} consecutive playback failure(s); queue kept",
                            self.consecutive_failures
                        ),
                    ));
                    self.mark_dirty();
                    self.broadcast_status(shared);
                    self.refresh_next_preload();
                    return;
                }
                // Failure skip uses manual-next semantics: it always moves on
                // (never replays the failed track under repeat=one), wraps
                // with repeat=all and stops at the end with repeat=off.
                let outcome = self.queue.next();
                let exec = self.apply_advance(outcome, "playing");
                if exec.dirty {
                    self.mark_dirty();
                }
                if exec.status_changed {
                    self.broadcast_status(shared);
                }
                self.refresh_next_preload();
            }
            BackendEvent::DeviceChanged { name } => {
                self.broadcast_notice(Notice::new(
                    NoticeKind::Info,
                    format!("audio device changed: {name}"),
                ));
            }
            BackendEvent::Warning { message } => {
                self.broadcast_notice(Notice::new(NoticeKind::Warning, message));
            }
            BackendEvent::LibraryUpdated { tracks, errors } => {
                // A library refresh never changes the playback queue; only
                // surface scan errors so a healthy rescan stays quiet.
                if errors > 0 {
                    self.broadcast_notice(Notice::new(
                        NoticeKind::Warning,
                        format!(
                            "library scan finished with {errors} error(s) across {tracks} track(s)"
                        ),
                    ));
                }
                // Tell every connected client the browsing library changed.
                self.broadcast_library();
            }
            BackendEvent::Buffering { buffering } => {
                if buffering != self.buffering {
                    self.buffering = buffering;
                    self.broadcast_status(shared);
                }
            }
            BackendEvent::Spectrum { bands } => {
                // Spectrum frames are UI-only and never touch session state.
                self.broadcast_spectrum(bands);
            }
        }
    }

    // ---- command execution ---------------------------------------------

    fn execute(&mut self, command: RpcCommand) -> Result<ExecOutcome, RpcError> {
        match command {
            RpcCommand::Status { .. } => Ok(ExecOutcome::new(RpcResult::Status(
                self.status_snapshot(),
            ))),
            RpcCommand::Play { paths, autoplay } => self.cmd_play(paths, autoplay),
            RpcCommand::Pause => self.cmd_pause(),
            RpcCommand::Toggle => self.cmd_toggle(),
            RpcCommand::Stop => self.cmd_stop(),
            RpcCommand::Next => {
                if self.queue.is_empty() {
                    return Err(RpcError::new(ErrorCode::InvalidState, "queue is empty"));
                }
                self.consecutive_failures = 0;
                let outcome = self.queue.next();
                Ok(self.apply_advance(outcome, "next"))
            }
            RpcCommand::Prev => {
                if self.queue.is_empty() {
                    return Err(RpcError::new(ErrorCode::InvalidState, "queue is empty"));
                }
                self.consecutive_failures = 0;
                let outcome = self.queue.prev();
                Ok(self.apply_advance(outcome, "prev"))
            }
            RpcCommand::Seek { target } => self.cmd_seek(target),
            RpcCommand::Volume { value } => self.cmd_volume(value),
            RpcCommand::Mute { state } => self.cmd_mute(state),
            RpcCommand::SetEqualizer { equalizer } => self.cmd_set_equalizer(equalizer),
            RpcCommand::Mode { preset } => self.cmd_mode(preset),
            RpcCommand::Repeat { repeat } => self.cmd_repeat(repeat),
            RpcCommand::Queue { action } => self.cmd_queue(action),
            RpcCommand::Playlist { action } => self.cmd_playlist(action),
            RpcCommand::SetLibraryRoots { paths } => {
                self.library_roots = paths
                    .iter()
                    .map(|p| absolutize(Path::new(p)))
                    .collect();
                self.backend.command(BackendCommand::SetLibraryRoots {
                    roots: self.library_roots.clone(),
                });
                let mut out = ExecOutcome::ack(format!(
                    "library roots updated ({} root(s))",
                    self.library_roots.len()
                ));
                out.dirty = true;
                out.library_changed = true;
                Ok(out)
            }
            RpcCommand::Library => Ok(ExecOutcome::new(RpcResult::Library(self.library_view()))),
            RpcCommand::OnlineStatus => {
                let dto = self.online.status_dto(self.config.playback.prefetch_next);
                Ok(ExecOutcome::new(RpcResult::OnlineStatus(dto)))
            }
            RpcCommand::OnlineAuthState => {
                let snapshot = self.online.current_auth_snapshot();
                Ok(ExecOutcome::new(RpcResult::OnlineAuth(auth_snapshot_dto(
                    &snapshot,
                ))))
            }
            RpcCommand::OnlineSetEnabled { enabled } => self.cmd_online_set_enabled(enabled),
            RpcCommand::OnlineSetQuality { quality } => self.cmd_online_set_quality(quality),
            RpcCommand::OnlineSetPrefs {
                prefetch_next,
                cache_max_mb,
                cache_max_age_days,
                clean_on_startup,
                add_to_library,
            } => self.cmd_online_set_prefs(
                prefetch_next,
                cache_max_mb,
                cache_max_age_days,
                clean_on_startup,
                add_to_library,
            ),
            RpcCommand::OnlinePlay {
                action,
                tracks,
                index,
                autoplay,
            } => self.cmd_online_play(action, tracks, index, autoplay),
            RpcCommand::OnlineCacheAudio {
                track_id, quality, ..
            } => self.cmd_online_cache_audio_sync(track_id, quality),
            RpcCommand::OnlineLyrics { track_id, refresh } => {
                self.cmd_online_lyrics_sync(track_id, refresh)
            }
            RpcCommand::OnlineCover {
                track_id, refresh, ..
            } => self.cmd_online_cover_sync(track_id, refresh),
            RpcCommand::OnlinePlaylistCover {
                playlist_id,
                refresh,
                ..
            } => self.cmd_online_playlist_cover_sync(playlist_id, refresh),
            RpcCommand::OnlineCleanupCache => {
                self.cmd_online_sweep_sync(CacheSweep::Cleanup, true)
            }
            RpcCommand::OnlineClearCache => {
                self.cmd_online_sweep_sync(CacheSweep::ClearCache, true)
            }
            RpcCommand::OnlineClearDownloads { confirm } => {
                self.cmd_online_sweep_sync(CacheSweep::ClearDownloads, confirm)
            }
            RpcCommand::OnlineLogout => self.cmd_online_logout_offline(),
            RpcCommand::OnlineRefreshAccount
            | RpcCommand::OnlineLoginQrStart
            | RpcCommand::OnlineLoginQrPoll { .. }
            | RpcCommand::OnlineLoginQrCancel { .. }
            | RpcCommand::OnlineLoginEmail { .. }
            | RpcCommand::OnlineLoginPhoneSendCode { .. }
            | RpcCommand::OnlineLoginPhoneSubmit { .. }
            | RpcCommand::OnlineLoginCookie { .. }
            | RpcCommand::OnlineSearch { .. }
            | RpcCommand::OnlineUserPlaylists { .. }
            | RpcCommand::OnlineRecommendPlaylists { .. }
            | RpcCommand::OnlineDailySongs { .. }
            | RpcCommand::OnlinePersonalFm
            | RpcCommand::OnlineLikedSongs
            | RpcCommand::OnlineSetSongLike { .. }
            | RpcCommand::OnlinePlaylistDetail { .. }
            | RpcCommand::OnlinePlaylistTracks { .. }
            | RpcCommand::OnlineAlbum { .. }
            | RpcCommand::OnlineArtist { .. }
            | RpcCommand::OnlineArtistSongs { .. }
            | RpcCommand::OnlineArtistAlbums { .. }
            | RpcCommand::OnlineResolveAudio { .. }
            | RpcCommand::OnlineDownloadAudio { .. } => Err(RpcError::new(
                ErrorCode::Internal,
                "online command requires async dispatch",
            )),
            RpcCommand::Sessions { .. } => Err(RpcError::new(
                ErrorCode::Internal,
                "sessions requests are handled by the connection thread",
            )),
            RpcCommand::Quit { .. } => {
                let mut out = ExecOutcome::ack("session stopped");
                out.shutdown = Some(ShutdownReason::Quit);
                Ok(out)
            }
        }
    }

    fn cmd_play(&mut self, paths: Vec<String>, autoplay: bool) -> Result<ExecOutcome, RpcError> {
        if paths.is_empty() {
            match self.state {
                PlaybackState::Playing => Ok(ExecOutcome::ack("already playing")),
                PlaybackState::Paused => {
                    self.resume_current();
                    let mut out = ExecOutcome::ack("playing");
                    out.status_changed = true;
                    out.dirty = true;
                    Ok(out)
                }
                PlaybackState::Stopped => {
                    if self.queue.is_empty() {
                        return Err(RpcError::new(
                            ErrorCode::InvalidState,
                            "queue is empty; nothing to play",
                        ));
                    }
                    self.consecutive_failures = 0;
                    let outcome = self.queue.play_current();
                    Ok(self.apply_advance(outcome, "playing"))
                }
            }
        } else {
            let tracks = self.resolve_paths(&paths)?;
            if tracks.is_empty() {
                return Err(RpcError::new(
                    ErrorCode::InvalidArgument,
                    "no playable tracks found",
                ));
            }
            self.consecutive_failures = 0;
            let outcome = self.queue.play_selected(tracks, 0);
            let mut out = match outcome {
                AdvanceOutcome::Play(_) => {
                    let track = self.queue.current().cloned().ok_or_else(|| {
                        RpcError::new(ErrorCode::Internal, "queue lost its current track")
                    })?;
                    self.position_ms = 0;
                    self.state = if autoplay {
                        PlaybackState::Playing
                    } else {
                        PlaybackState::Paused
                    };
                    self.load_current_track(&track, 0, autoplay);
                    let message = if autoplay {
                        format!("playing {}", track.display_title())
                    } else {
                        format!("queued {} track(s)", self.queue.len())
                    };
                    ExecOutcome::ack(message)
                }
                AdvanceOutcome::Stop => {
                    self.state = PlaybackState::Stopped;
                    self.position_ms = 0;
                    self.cancel_online_playback();
                    self.backend.command(BackendCommand::Stop);
                    ExecOutcome::ack("queue cleared")
                }
            };
            out.status_changed = true;
            out.queue_changed = true;
            out.dirty = true;
            Ok(out)
        }
    }

    fn cmd_pause(&mut self) -> Result<ExecOutcome, RpcError> {
        match self.state {
            PlaybackState::Playing => {
                self.state = PlaybackState::Paused;
                if let Some(pending) = self.online_playback.pending_current.as_mut() {
                    pending.autoplay = false;
                }
                self.backend.command(BackendCommand::Pause);
                let mut out = ExecOutcome::ack("paused");
                out.status_changed = true;
                out.dirty = true;
                Ok(out)
            }
            PlaybackState::Paused => Ok(ExecOutcome::ack("already paused")),
            PlaybackState::Stopped => Err(RpcError::new(ErrorCode::InvalidState, "not playing")),
        }
    }

    fn cmd_toggle(&mut self) -> Result<ExecOutcome, RpcError> {
        match self.state {
            PlaybackState::Playing => self.cmd_pause(),
            PlaybackState::Paused => {
                self.resume_current();
                let mut out = ExecOutcome::ack("playing");
                out.status_changed = true;
                out.dirty = true;
                Ok(out)
            }
            PlaybackState::Stopped => {
                if self.queue.is_empty() {
                    return Err(RpcError::new(
                        ErrorCode::InvalidState,
                        "queue is empty; nothing to play",
                    ));
                }
                self.consecutive_failures = 0;
                let outcome = self.queue.play_current();
                Ok(self.apply_advance(outcome, "playing"))
            }
        }
    }

    fn cmd_stop(&mut self) -> Result<ExecOutcome, RpcError> {
        if self.state == PlaybackState::Stopped {
            return Ok(ExecOutcome::ack("already stopped"));
        }
        self.consecutive_failures = 0;
        self.state = PlaybackState::Stopped;
        self.position_ms = 0;
        self.cancel_online_playback();
        self.backend.command(BackendCommand::Stop);
        let mut out = ExecOutcome::ack("stopped");
        out.status_changed = true;
        out.dirty = true;
        Ok(out)
    }

    /// Apply a queue transition that may start a new track (Play) or stop.
    fn apply_advance(&mut self, outcome: AdvanceOutcome, verb: &str) -> ExecOutcome {
        match outcome {
            AdvanceOutcome::Play(_) => {
                let Some(track) = self.queue.current().cloned() else {
                    self.state = PlaybackState::Stopped;
                    self.position_ms = 0;
                    self.cancel_online_playback();
                    self.backend.command(BackendCommand::Stop);
                    let mut out = ExecOutcome::ack("queue is empty");
                    out.status_changed = true;
                    out.dirty = true;
                    return out;
                };
                self.position_ms = 0;
                self.state = PlaybackState::Playing;
                self.load_current_track(&track, 0, true);
                let mut out = ExecOutcome::ack(format!("{verb} {}", track.display_title()));
                out.status_changed = true;
                out.dirty = true;
                out
            }
            AdvanceOutcome::Stop => {
                self.state = PlaybackState::Stopped;
                self.position_ms = 0;
                self.cancel_online_playback();
                self.backend.command(BackendCommand::Stop);
                let mut out = ExecOutcome::ack("end of queue");
                out.status_changed = true;
                out.dirty = true;
                out
            }
        }
    }

    fn cmd_seek(&mut self, target: SeekSpec) -> Result<ExecOutcome, RpcError> {
        if self.state == PlaybackState::Stopped {
            return Err(RpcError::new(ErrorCode::InvalidState, "nothing is playing"));
        }
        let Some(track) = self.queue.current().cloned() else {
            return Err(RpcError::new(ErrorCode::InvalidState, "nothing is playing"));
        };
        let duration = self.track_duration_ms(&track);
        let mut next = match target {
            SeekSpec::Absolute { ms } => ms,
            SeekSpec::Relative { delta_ms } => {
                let raw = self.position_ms as i128 + delta_ms as i128;
                if raw <= 0 {
                    0
                } else {
                    raw as u64
                }
            }
        };
        if duration > 0 {
            next = next.min(duration);
        }
        self.position_ms = next;
        if let Some(pending) = self.online_playback.pending_current.as_mut() {
            // Remote track still resolving: remember the requested start
            // position so the cache file starts there once ready.
            pending.position_ms = next;
        }
        self.backend.command(BackendCommand::Seek { position_ms: next });
        let mut out = ExecOutcome::ack(format!("position {}", format_mm_ss(next)));
        out.status_changed = true;
        out.dirty = true;
        Ok(out)
    }

    fn cmd_volume(&mut self, value: VolumeSpec) -> Result<ExecOutcome, RpcError> {
        let next = match value {
            VolumeSpec::Set { value } => {
                if value > 100 {
                    return Err(RpcError::new(
                        ErrorCode::InvalidArgument,
                        "volume must be within 0..=100",
                    ));
                }
                value
            }
            VolumeSpec::Adjust { delta } => {
                (self.volume as i32 + delta as i32).clamp(0, 100) as u8
            }
        };
        let mut out = ExecOutcome::ack(format!("volume {next}"));
        if next != self.volume {
            self.volume = next;
            self.backend.command(BackendCommand::SetVolume {
                volume: next,
                muted: self.muted,
            });
            out.status_changed = true;
            out.dirty = true;
        }
        Ok(out)
    }

    fn cmd_mute(&mut self, state: MuteSpec) -> Result<ExecOutcome, RpcError> {
        let next = state.desired(self.muted);
        let mut out = ExecOutcome::ack(format!(
            "mute {}",
            if next { "on" } else { "off" }
        ));
        if next != self.muted {
            self.muted = next;
            self.backend.command(BackendCommand::SetVolume {
                volume: self.volume,
                muted: next,
            });
            out.status_changed = true;
            out.dirty = true;
        }
        Ok(out)
    }

    fn cmd_set_equalizer(&mut self, equalizer: EqualizerDto) -> Result<ExecOutcome, RpcError> {
        let settings = equalizer
            .to_settings()
            .map_err(|message| RpcError::new(ErrorCode::InvalidArgument, message))?;
        self.backend
            .command(BackendCommand::SetEqualizer(settings));
        // Runtime-only: the equalizer is not part of the session snapshot and
        // the daemon never writes config.toml; the settings UI persists it.
        // The applied (canonicalised) snapshot is echoed back to the caller.
        Ok(ExecOutcome::new(RpcResult::Equalizer(
            EqualizerDto::from_settings(&settings),
        )))
    }

    fn cmd_mode(&mut self, preset: crate::core::Preset) -> Result<ExecOutcome, RpcError> {
        self.queue.set_mode(preset.mode());
        let mut out = ExecOutcome::ack(format!("mode {preset}"));
        out.status_changed = true;
        out.queue_changed = true;
        out.dirty = true;
        Ok(out)
    }

    fn cmd_repeat(&mut self, repeat: Repeat) -> Result<ExecOutcome, RpcError> {
        let before = self.queue.repeat();
        // cycle_repeat preserves order and queue order (no rebuild); walk the
        // 3-state cycle until the requested value is reached.
        while self.queue.repeat() != repeat {
            self.queue.cycle_repeat();
        }
        let mut out = ExecOutcome::ack(format!("repeat {repeat}"));
        if before != repeat {
            out.status_changed = true;
            out.queue_changed = true;
            out.dirty = true;
        }
        Ok(out)
    }

    fn cmd_queue(&mut self, action: QueueAction) -> Result<ExecOutcome, RpcError> {
        match action {
            QueueAction::List => Ok(ExecOutcome::new(RpcResult::Queue(self.queue_snapshot()))),
            QueueAction::Add { paths } => {
                let tracks = self.resolve_nonempty(&paths)?;
                let count = tracks.len();
                self.queue.add_many_to_queue(tracks);
                let mut out = ExecOutcome::ack(format!("added {count} track(s) to queue"));
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                Ok(out)
            }
            QueueAction::Next { paths } => {
                let tracks = self.resolve_nonempty(&paths)?;
                let count = tracks.len();
                self.queue.play_next_many(tracks);
                let mut out = ExecOutcome::ack(format!("inserted {count} track(s) after current"));
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                Ok(out)
            }
            QueueAction::Remove { index } => match self.queue.remove(index) {
                RemoveOutcome::NotFound => Err(RpcError::new(
                    ErrorCode::NotFound,
                    format!("queue index {index} out of range"),
                )),
                RemoveOutcome::Removed => {
                    let mut out = ExecOutcome::ack(format!("removed track at {index}"));
                    out.status_changed = true;
                    out.queue_changed = true;
                    out.dirty = true;
                    Ok(out)
                }
                RemoveOutcome::Emptied => {
                    self.consecutive_failures = 0;
                    self.state = PlaybackState::Stopped;
                    self.position_ms = 0;
                    self.cancel_online_playback();
                    self.backend.command(BackendCommand::Stop);
                    let mut out = ExecOutcome::ack("queue cleared");
                    out.status_changed = true;
                    out.queue_changed = true;
                    out.dirty = true;
                    Ok(out)
                }
                RemoveOutcome::CurrentRemoved { next } => {
                    self.consecutive_failures = 0;
                    self.position_ms = 0;
                    match next {
                        Some(_) => {
                            if let Some(track) = self.queue.current().cloned() {
                                match self.state {
                                    PlaybackState::Playing => {
                                        self.load_current_track(&track, 0, true);
                                    }
                                    PlaybackState::Paused => {
                                        self.load_current_track(&track, 0, false);
                                    }
                                    PlaybackState::Stopped => {
                                        self.cancel_online_playback();
                                        self.backend.command(BackendCommand::Stop);
                                    }
                                }
                            }
                        }
                        None => {
                            self.state = PlaybackState::Stopped;
                            self.cancel_online_playback();
                            self.backend.command(BackendCommand::Stop);
                        }
                    }
                    let mut out = ExecOutcome::ack(format!("removed track at {index}"));
                    out.status_changed = true;
                    out.queue_changed = true;
                    out.dirty = true;
                    Ok(out)
                }
            },
            QueueAction::Move { from, to } => {
                if !self.queue.move_to(from, to) {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        format!("queue move out of range: from {from} to {to}"),
                    ));
                }
                let mut out = ExecOutcome::ack(format!("moved queue entry {from} to {to}"));
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                Ok(out)
            }
            QueueAction::Clear => {
                self.queue.clear();
                self.consecutive_failures = 0;
                self.state = PlaybackState::Stopped;
                self.position_ms = 0;
                self.cancel_online_playback();
                self.backend.command(BackendCommand::Stop);
                let mut out = ExecOutcome::ack("queue cleared");
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                Ok(out)
            }
            QueueAction::Play { index } => {
                let Some(outcome) = self.queue.jump_to(index) else {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        format!("queue index {index} out of range"),
                    ));
                };
                self.consecutive_failures = 0;
                Ok(self.apply_advance(outcome, "playing"))
            }
        }
    }

    fn cmd_playlist(&mut self, action: PlaylistAction) -> Result<ExecOutcome, RpcError> {
        let dir = self.paths.playlists_dir();
        match action {
            PlaylistAction::List => Ok(ExecOutcome::new(RpcResult::PlaylistList {
                playlists: playlist::list_playlists(&dir),
            })),
            PlaylistAction::Show { name } => {
                let backend = self.backend.clone();
                let detail = playlist::read_playlist(&dir, &name, &|p| {
                    is_remote_path(p) || backend.exists(p)
                })?;
                Ok(ExecOutcome::new(RpcResult::PlaylistShow(detail)))
            }
            PlaylistAction::Save {
                name,
                force,
                from_library,
            } => {
                let tracks: Vec<Track> = if from_library {
                    self.backend
                        .library_snapshot(&self.library_roots)
                        .tracks
                } else {
                    self.queue.tracks().to_vec()
                };
                let info = playlist::write_playlist(&dir, &name, force, &tracks)?;
                Ok(ExecOutcome::ack(format!(
                    "saved {} track(s) to playlist {}",
                    info.entries, info.name
                )))
            }
            PlaylistAction::Play { name } => {
                let backend = self.backend.clone();
                let detail = playlist::read_playlist(&dir, &name, &|p| {
                    is_remote_path(p) || backend.exists(p)
                })?;
                let mut tracks = Vec::new();
                for entry in detail.entries.iter().filter(|e| e.exists) {
                    let path = PathBuf::from(&entry.path);
                    let mut track = self.backend.track_for_path(&path);
                    if track.title.is_empty() {
                        if let Some(title) = &entry.title {
                            track.title = title.clone();
                        }
                    }
                    if track.duration_ms == 0 {
                        if let Some(duration) = entry.duration_ms {
                            track.duration_ms = duration;
                        }
                    }
                    tracks.push(track);
                }
                if tracks.is_empty() {
                    return Err(RpcError::new(
                        ErrorCode::InvalidState,
                        format!("playlist {name:?} has no playable entries"),
                    ));
                }
                let count = tracks.len();
                self.consecutive_failures = 0;
                let outcome = self.queue.play_selected(tracks, 0);
                let mut out = match outcome {
                    AdvanceOutcome::Play(_) => {
                        let track = self.queue.current().cloned().ok_or_else(|| {
                            RpcError::new(ErrorCode::Internal, "queue lost its current track")
                        })?;
                        self.position_ms = 0;
                        self.state = PlaybackState::Playing;
                        self.load_current_track(&track, 0, true);
                        ExecOutcome::ack(format!(
                            "playing {count} track(s) from playlist {}",
                            detail.name
                        ))
                    }
                    AdvanceOutcome::Stop => {
                        self.state = PlaybackState::Stopped;
                        self.position_ms = 0;
                        self.cancel_online_playback();
                        self.backend.command(BackendCommand::Stop);
                        ExecOutcome::ack("queue cleared")
                    }
                };
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                if detail.missing > 0 {
                    out.notices.push(Notice::new(
                        NoticeKind::MissingFiles,
                        format!(
                            "skipped {} missing track(s) from playlist {}",
                            detail.missing, detail.name
                        ),
                    ));
                }
                Ok(out)
            }
            PlaylistAction::Remove { name } => {
                playlist::remove_playlist(&dir, &name)?;
                Ok(ExecOutcome::ack(format!("removed playlist {}", name.trim())))
            }
        }
    }

    // ---- online integration ---------------------------------------------

    fn flush_online_notices(&mut self) {
        if self.pending_plain_notices.is_empty() && self.pending_online_notices.is_empty() {
            return;
        }
        let plain = std::mem::take(&mut self.pending_plain_notices);
        let online = std::mem::take(&mut self.pending_online_notices);
        for notice in plain {
            self.broadcast_notice(notice);
        }
        for notice in online {
            self.broadcast(&ServerMessage::Event(SessionEvent::online_notice(notice)));
        }
    }

    /// Drain worker events without blocking; called at the top of every actor
    /// loop iteration and every 10 ms while the lazy worker is running.
    fn drain_online_events(&mut self, shared: &Arc<ServerShared>) {
        if !self.online.has_worker() {
            return;
        }
        let mut processed = 0usize;
        let mut drained_all = true;
        while let Some(event) = self.online.poll_event() {
            self.handle_online_event(event, shared);
            processed += 1;
            if processed >= 64 || self.shutdown_reason.is_some() {
                drained_all = false;
                break;
            }
        }
        if drained_all
            && self.shutdown_reason.is_none()
            && self.online.has_worker()
            && !self.online.worker_started()
        {
            // Worker thread exited without delivering Event::Closed: tear it
            // down and fail pending work so the actor does not poll forever.
            self.online.worker_closed();
            self.handle_online_worker_closed(shared);
        }
        self.flush_online_notices();
    }

    fn handle_online_event(&mut self, event: netease::Event, shared: &Arc<ServerShared>) {
        if self.shutdown_reason.is_some() {
            return;
        }
        match event {
            netease::Event::Progress {
                request_id,
                progress,
            } => {
                let rpc_id = self
                    .pending_online_rpcs
                    .get(&request_id)
                    .and_then(|pending| pending.rpc_id);
                // Progress renews the deadline of long transfers.
                if let Some(pending) = self.pending_online_rpcs.get_mut(&request_id) {
                    pending.deadline = Instant::now() + ONLINE_RPC_LONG_TIMEOUT;
                }
                if let Some(pending) = self.online_playback.pending_current.as_mut() {
                    if pending.request_id == request_id {
                        pending.deadline = Instant::now() + ONLINE_RPC_LONG_TIMEOUT;
                    }
                }
                if let Some(pending) = self.online_playback.pending_prefetch.as_mut() {
                    if pending.request_id == request_id {
                        pending.deadline = Instant::now() + ONLINE_RPC_LONG_TIMEOUT;
                    }
                }
                let event = progress_event(request_id, rpc_id, &progress);
                self.broadcast(&ServerMessage::Event(SessionEvent::online_progress(event)));
            }
            netease::Event::AuthChanged { auth } => {
                let update = self.online.record_auth(auth);
                self.apply_online_auth_update(update);
            }
            netease::Event::Closed => {
                self.online.worker_closed();
                self.handle_online_worker_closed(shared);
            }
            netease::Event::Response {
                request_id,
                result,
            } => {
                self.handle_online_response(request_id, result, shared);
            }
        }
    }

    fn apply_online_auth_update(&mut self, update: AuthUpdate) {
        if let Some(detail) = &update.persist_error {
            let (plain, structured) = config_write_notice(detail);
            self.pending_plain_notices.push(plain);
            self.pending_online_notices.push(structured);
        }
        let dto = auth_snapshot_dto(&update.snapshot);
        self.broadcast(&ServerMessage::Event(SessionEvent::online_auth_changed(dto)));
    }

    fn handle_online_worker_closed(&mut self, shared: &Arc<ServerShared>) {
        let pending: Vec<PendingOnlineRpc> = self
            .pending_online_rpcs
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        for pending in pending {
            self.send_response(
                pending.client_id,
                SessionResponse::error(
                    pending.rpc_id,
                    RpcError::new(ErrorCode::OnlineInternal, "online worker stopped"),
                ),
            );
        }
        let pending_current = self.online_playback.pending_current.take();
        self.online_playback.pending_prefetch = None;
        self.online_playback.requests.clear();
        if let Some(pending) = pending_current {
            let request_id = pending.request_id;
            self.handle_current_resolve_failure(
                pending,
                Some(request_id),
                &ProviderError::WorkerUnavailable,
                shared,
            );
        }
        self.buffering = false;
        self.mark_dirty();
        self.broadcast_status(shared);
    }

    fn handle_online_response(
        &mut self,
        request_id: u64,
        result: Result<netease::Response, ProviderError>,
        shared: &Arc<ServerShared>,
    ) {
        if let Some(request) = self.online_playback.requests.remove(&request_id) {
            match request {
                PlaybackRequest::Current { generation } => {
                    self.finish_current_resolve(request_id, generation, result, shared);
                }
                PlaybackRequest::Prefetch { generation } => {
                    self.finish_prefetch_resolve(request_id, generation, result);
                }
            }
            return;
        }
        let Some(pending) = self.pending_online_rpcs.remove(&request_id) else {
            // Internal command ack (SetEnabled/SetSettings/Cancel) or a
            // response for an already superseded request.
            return;
        };
        self.finish_online_rpc(pending, result, shared);
    }

    fn finish_prefetch_resolve(
        &mut self,
        request_id: u64,
        generation: u64,
        result: Result<netease::Response, ProviderError>,
    ) {
        let Some(prefetch) = self.online_playback.pending_prefetch.take() else {
            return;
        };
        if prefetch.request_id != request_id
            || prefetch.generation != generation
            || generation != self.online_playback.generation
        {
            return;
        }
        match result {
            Ok(netease::Response::CachedAudio(_)) => {
                // The cached file now exists on disk: refresh SetNext so the
                // backend can preload it as the gapless successor.
                self.refresh_next_preload();
            }
            Ok(_) => {}
            Err(_) => {
                // Prefetch failures are silent; the real load reports errors.
            }
        }
    }

    fn finish_current_resolve(
        &mut self,
        request_id: u64,
        generation: u64,
        result: Result<netease::Response, ProviderError>,
        shared: &Arc<ServerShared>,
    ) {
        let Some(pending) = self.online_playback.pending_current.take() else {
            return;
        };
        if pending.request_id != request_id
            || pending.generation != generation
            || generation != self.online_playback.generation
        {
            return;
        }
        let Some(current) = self.queue.current().cloned() else {
            return;
        };
        if current.path != pending.track_path {
            return;
        }
        match result {
            Ok(netease::Response::CachedAudio(cached)) => {
                self.online_playback.loaded_generation = Some(generation);
                self.buffering = false;
                // Surface a server-side downgrade so it is never silent; the
                // requested preference itself is left unchanged.
                if cached.downgraded
                    || cached.requested != pending.quality
                    || cached
                        .actual_quality
                        .is_some_and(|actual| actual.is_lower_than(pending.quality))
                {
                    let (plain, structured) = quality_downgrade_notices(
                        pending.track_id,
                        pending.quality,
                        cached.requested,
                        cached.actual_quality,
                        Some(request_id),
                    );
                    self.pending_plain_notices.push(plain);
                    self.pending_online_notices.push(structured);
                }
                let autoplay = pending.autoplay && self.state == PlaybackState::Playing;
                self.backend.command(BackendCommand::LoadCached {
                    track: current,
                    cached_path: cached.path,
                    position_ms: pending.position_ms,
                    autoplay,
                });
                self.broadcast_status(shared);
                self.refresh_next_preload();
            }
            Ok(_) => {
                let err = ProviderError::Internal {
                    detail: "unexpected online cache response".to_string(),
                };
                self.fail_remote_current_async(pending.track_id, Some(request_id), &err, shared);
            }
            Err(err) => {
                self.handle_current_resolve_failure(pending, Some(request_id), &err, shared);
            }
        }
    }

    /// Handle a failed exact-quality resolution for the current remote track:
    /// only worker-unavailable errors (offline/timeout/disabled/worker gone)
    /// fall back to the best other cached tier (with a visible notice);
    /// VIP/copyright/format/auth errors keep the queue item and report the
    /// error without silently switching quality.
    fn handle_current_resolve_failure(
        &mut self,
        pending: PendingCurrentRemote,
        request_id: Option<u64>,
        err: &ProviderError,
        shared: &Arc<ServerShared>,
    ) {
        if pending.generation != self.online_playback.generation {
            return;
        }
        let Some(current) = self.queue.current().cloned() else {
            self.buffering = false;
            return;
        };
        if current.path != pending.track_path {
            self.buffering = false;
            return;
        }
        let allow_fallback = worker_unavailable_allows_fallback(err)
            || (matches!(err, ProviderError::Cancelled) && !self.online.enabled());
        if allow_fallback {
            if let Some(hit) = self
                .online
                .lookup_cached_fallback(pending.track_id, pending.quality)
            {
                self.online_playback.loaded_generation = Some(pending.generation);
                self.buffering = false;
                let (plain, structured) = quality_fallback_notices(
                    pending.track_id,
                    pending.quality,
                    &hit,
                    request_id,
                );
                self.pending_plain_notices.push(plain);
                self.pending_online_notices.push(structured);
                let autoplay = pending.autoplay && self.state == PlaybackState::Playing;
                self.backend.command(BackendCommand::LoadCached {
                    track: current,
                    cached_path: hit.path,
                    position_ms: pending.position_ms,
                    autoplay,
                });
                self.mark_dirty();
                self.broadcast_status(shared);
                self.refresh_next_preload();
                return;
            }
        }
        self.fail_remote_current_async(pending.track_id, request_id, err, shared);
    }

    /// Synchronous counterpart used while executing a command (no shared
    /// broadcast; the caller flags status_changed).
    fn handle_current_resolve_failure_sync(
        &mut self,
        pending: &PendingCurrentRemote,
        err: &ProviderError,
    ) {
        let allow_fallback = worker_unavailable_allows_fallback(err)
            || (matches!(err, ProviderError::Cancelled) && !self.online.enabled());
        if allow_fallback {
            if let Some(hit) = self
                .online
                .lookup_cached_fallback(pending.track_id, pending.quality)
            {
                if let Some(current) = self.queue.current().cloned() {
                    if current.path == pending.track_path {
                        self.play_remote_fallback(
                            &current,
                            &hit,
                            pending.quality,
                            pending.position_ms,
                            pending.autoplay,
                            None,
                        );
                        return;
                    }
                }
            }
        }
        self.buffering = false;
        self.fail_remote_current_sync(pending.track_id, err);
    }

    /// Hand an already-resolved cached file to the backend as a remote track
    /// load (queue/status keep the remote URI; the backend maps engine events
    /// back through the cached-path alias).
    fn play_remote_cached(
        &mut self,
        track: &Track,
        hit: &netease::CachedAudio,
        position_ms: u64,
        autoplay: bool,
    ) {
        self.online_playback.loaded_generation = Some(self.online_playback.generation);
        self.buffering = false;
        self.backend.command(BackendCommand::LoadCached {
            track: track.clone(),
            cached_path: hit.path.clone(),
            position_ms,
            autoplay,
        });
    }

    fn play_remote_fallback(
        &mut self,
        track: &Track,
        hit: &netease::CachedAudio,
        requested: WorkerQuality,
        position_ms: u64,
        autoplay: bool,
        request_id: Option<u64>,
    ) {
        let (plain, structured) =
            quality_fallback_notices(hit.track_id, requested, hit, request_id);
        self.pending_plain_notices.push(plain);
        self.pending_online_notices.push(structured);
        self.play_remote_cached(track, hit, position_ms, autoplay);
    }


    fn remote_failure_notice(
        &self,
        track_id: i64,
        request_id: Option<u64>,
        err: &ProviderError,
    ) -> OnlineNoticeEvent {
        let mut notice = online_notice_from_error(err, Some(track_id), request_id);
        if matches!(err, ProviderError::Cancelled) && !self.online.enabled() {
            notice.code = "not_enabled".to_string();
            notice.message = "online provider is disabled".to_string();
            notice.needs_login = false;
            notice.retryable = false;
        }
        notice
    }

    fn fail_remote_current_sync(&mut self, track_id: i64, err: &ProviderError) {
        self.online_playback.loaded_generation = None;
        self.buffering = false;
        if self.state != PlaybackState::Stopped {
            self.state = PlaybackState::Paused;
        }
        self.position_ms = 0;
        let notice = self.remote_failure_notice(track_id, None, err);
        self.pending_plain_notices.push(Notice::new(
            NoticeKind::Error,
            format!("online playback unavailable: {}", notice.message),
        ));
        self.pending_online_notices.push(notice);
    }

    fn fail_remote_current_async(
        &mut self,
        track_id: i64,
        request_id: Option<u64>,
        err: &ProviderError,
        shared: &Arc<ServerShared>,
    ) {
        self.online_playback.loaded_generation = None;
        self.buffering = false;
        if self.state == PlaybackState::Playing {
            self.state = PlaybackState::Paused;
        }
        let notice = self.remote_failure_notice(track_id, request_id, err);
        self.pending_plain_notices.push(Notice::new(
            NoticeKind::Error,
            format!("online playback unavailable: {}", notice.message),
        ));
        self.pending_online_notices.push(notice);
        self.mark_dirty();
        self.broadcast_status(shared);
        self.refresh_next_preload();
    }

    /// Cancel pending remote resolution/prefetch requests and bump the
    /// playback generation. Optionally keep one request (promoted prefetch).
    fn cancel_online_playback_except(&mut self, keep_request: Option<u64>) {
        self.online_playback.generation = self.online_playback.generation.wrapping_add(1);
        if let Some(pending) = self.online_playback.pending_current.take() {
            if Some(pending.request_id) != keep_request {
                self.online_playback.requests.remove(&pending.request_id);
                self.online.cancel_request(pending.request_id);
            }
        }
        if let Some(prefetch) = self.online_playback.pending_prefetch.take() {
            if Some(prefetch.request_id) != keep_request {
                if self.online_playback.requests.remove(&prefetch.request_id).is_some() {
                    self.online.cancel_request(prefetch.request_id);
                }
            }
        }
        self.online_playback
            .requests
            .retain(|request_id, _| Some(*request_id) == keep_request);
        self.online_playback.loaded_generation = None;
        self.buffering = false;
    }

    fn cancel_online_playback(&mut self) {
        self.cancel_online_playback_except(None);
    }

    /// Start playback of a track: local files go straight to the engine;
    /// remote tracks use the exact cached tier when present (offline-capable,
    /// zero network), otherwise resolve the exact tier through the lazy worker,
    /// and only fall back to another cached tier when the worker cannot
    /// resolve exact quality (disabled/no credentials/offline/timeout/not
    /// enabled), always surfacing the requested-vs-actual notice.
    fn load_current_track(&mut self, track: &Track, position_ms: u64, autoplay: bool) {
        let mut reused: Option<PendingPrefetch> = None;
        if let Some(track_id) = netease_song_id(&track.path) {
            let quality = self.online.quality();
            if self.online.lookup_cached_exact(track_id, quality).is_none() {
                if let Some(prefetch) = self.online_playback.pending_prefetch.as_ref() {
                    if prefetch.track_id == track_id
                        && prefetch.quality == quality
                        && self.online_playback.requests.contains_key(&prefetch.request_id)
                    {
                        reused = self.online_playback.pending_prefetch.take();
                    }
                }
            }
        }
        self.cancel_online_playback_except(reused.as_ref().map(|p| p.request_id));
        if let Some(track_id) = netease_song_id(&track.path) {
            let quality = self.online.quality();
            // 1) Exact cached tier: local-first, zero worker/network.
            if let Some(hit) = self.online.lookup_cached_exact(track_id, quality) {
                self.play_remote_cached(track, &hit, position_ms, autoplay);
                return;
            }
            let can_resolve_exact = self.online.can_resolve_exact();
            // 2) Worker unavailable (disabled or no credential session):
            // fall back to the best other cached tier with a visible notice.
            if !can_resolve_exact {
                if let Some(hit) = self.online.lookup_cached_fallback(track_id, quality) {
                    self.play_remote_fallback(
                        track,
                        &hit,
                        quality,
                        position_ms,
                        autoplay,
                        None,
                    );
                    return;
                }
            }
            // 3) Exact-quality resolution through the lazy worker (a local
            // cache hit inside the worker answers immediately with no
            // network; otherwise the exact tier is fetched).
            let generation = self.online_playback.generation;
            if let Some(prefetch) = reused {
                self.online_playback
                    .requests
                    .insert(prefetch.request_id, PlaybackRequest::Current { generation });
                self.online_playback.pending_current = Some(PendingCurrentRemote {
                    generation,
                    track_path: track.path.clone(),
                    track_id,
                    quality,
                    request_id: prefetch.request_id,
                    position_ms,
                    autoplay,
                    deadline: Instant::now() + ONLINE_RPC_LONG_TIMEOUT,
                });
                self.buffering = true;
                return;
            }
            let meta = online_track_meta_from_track(track, track_id);
            match self.online.send(
                OnlineCommand::CacheAudio {
                    track_id,
                    quality,
                    track: Some(meta),
                },
                false,
            ) {
                Ok(request_id) => {
                    self.online_playback
                        .requests
                        .insert(request_id, PlaybackRequest::Current { generation });
                    self.online_playback.pending_current = Some(PendingCurrentRemote {
                        generation,
                        track_path: track.path.clone(),
                        track_id,
                        quality,
                        request_id,
                        position_ms,
                        autoplay,
                        deadline: Instant::now() + ONLINE_RPC_LONG_TIMEOUT,
                    });
                    self.buffering = true;
                }
                Err(err) => {
                    let pending = PendingCurrentRemote {
                        generation,
                        track_path: track.path.clone(),
                        track_id,
                        quality,
                        request_id: 0,
                        position_ms,
                        autoplay,
                        deadline: Instant::now(),
                    };
                    self.handle_current_resolve_failure_sync(&pending, &err);
                }
            }
            return;
        }
        self.buffering = false;
        self.backend.command(BackendCommand::Load {
            track: track.clone(),
            position_ms,
            autoplay,
        });
    }

    /// Resume from paused: a remote track whose cached file was never handed
    /// to the engine (resolve failed / restored uncached) retries resolution.
    fn resume_current(&mut self) {
        self.consecutive_failures = 0;
        self.state = PlaybackState::Playing;
        let Some(track) = self.queue.current().cloned() else {
            self.backend.command(BackendCommand::Play);
            return;
        };
        if track_is_remote(&track)
            && self.online_playback.loaded_generation != Some(self.online_playback.generation)
        {
            if let Some(pending) = self.online_playback.pending_current.as_mut() {
                pending.autoplay = true;
            } else {
                let position_ms = self.position_ms;
                self.load_current_track(&track, position_ms, true);
            }
        } else {
            self.backend.command(BackendCommand::Play);
        }
    }

    /// True when an online RPC must be dispatched asynchronously to the
    /// worker instead of being answered synchronously inside `execute`.
    fn needs_async_online(&self, command: &RpcCommand) -> bool {
        match command {
            RpcCommand::OnlineRefreshAccount => true,
            RpcCommand::OnlineLogout => self.online.worker_started(),
            RpcCommand::OnlineCacheAudio {
                track_id, quality, ..
            } => {
                let quality = quality
                    .map(online_host::online_quality)
                    .unwrap_or_else(|| self.online.quality());
                *track_id > 0 && self.online.lookup_cached_exact(*track_id, quality).is_none()
            }
            RpcCommand::OnlineLyrics { track_id, refresh } => {
                *track_id > 0 && (*refresh || self.online.cached_lyrics(*track_id).is_none())
            }
            RpcCommand::OnlineCover {
                track_id, refresh, ..
            } => *track_id > 0 && (*refresh || self.online.cached_cover(*track_id).is_none()),
            RpcCommand::OnlinePlaylistCover {
                playlist_id, refresh, ..
            } => {
                *playlist_id > 0
                    && (*refresh || self.online.cached_playlist_cover(*playlist_id).is_none())
            }
            RpcCommand::OnlineCleanupCache
            | RpcCommand::OnlineClearCache
            | RpcCommand::OnlineClearDownloads { .. } => {
                if let RpcCommand::OnlineClearDownloads { confirm } = command {
                    if !*confirm {
                        return false;
                    }
                }
                self.online.worker_started()
            }
            RpcCommand::OnlineLoginQrStart
            | RpcCommand::OnlineLoginQrPoll { .. }
            | RpcCommand::OnlineLoginQrCancel { .. }
            | RpcCommand::OnlineLoginEmail { .. }
            | RpcCommand::OnlineLoginPhoneSendCode { .. }
            | RpcCommand::OnlineLoginPhoneSubmit { .. }
            | RpcCommand::OnlineLoginCookie { .. }
            | RpcCommand::OnlineSearch { .. }
            | RpcCommand::OnlineUserPlaylists { .. }
            | RpcCommand::OnlineRecommendPlaylists { .. }
            | RpcCommand::OnlineDailySongs { .. }
            | RpcCommand::OnlinePersonalFm
            | RpcCommand::OnlineLikedSongs
            | RpcCommand::OnlineSetSongLike { .. }
            | RpcCommand::OnlinePlaylistDetail { .. }
            | RpcCommand::OnlinePlaylistTracks { .. }
            | RpcCommand::OnlineAlbum { .. }
            | RpcCommand::OnlineArtist { .. }
            | RpcCommand::OnlineArtistSongs { .. }
            | RpcCommand::OnlineArtistAlbums { .. }
            | RpcCommand::OnlineResolveAudio { .. }
            | RpcCommand::OnlineDownloadAudio { .. } => true,
            _ => false,
        }
    }

    /// Forward one async online RPC to the worker (or answer immediately when
    /// validation or the lazy-start gate rejects it).
    fn start_online_rpc(&mut self, client_id: u64, rpc_id: Option<u64>, command: RpcCommand) {
        if matches!(
            command,
            RpcCommand::OnlineLoginQrPoll { .. } | RpcCommand::OnlineLoginQrCancel { .. }
        ) && !self.online.worker_started()
        {
            self.send_response(
                client_id,
                SessionResponse::error(
                    rpc_id,
                    RpcError::new(
                        ErrorCode::InvalidState,
                        "no active QR login; start a new login",
                    ),
                ),
            );
            return;
        }
        let default_quality = self.online.quality();
        let (worker_command, force_start, kind, track_id_hint) = match command {
            RpcCommand::OnlineRefreshAccount => {
                (OnlineCommand::RefreshAccount, false, OnlineRpcKind::Auth, None)
            }
            RpcCommand::OnlineLogout => (OnlineCommand::Logout, false, OnlineRpcKind::Logout, None),
            RpcCommand::OnlineLoginQrStart => {
                (OnlineCommand::LoginQrStart, true, OnlineRpcKind::QrStart, None)
            }
            RpcCommand::OnlineLoginQrPoll { key } => (
                OnlineCommand::LoginQrPoll {
                    key: key.expose().to_string(),
                },
                false,
                OnlineRpcKind::QrPoll,
                None,
            ),
            RpcCommand::OnlineLoginQrCancel { key } => (
                OnlineCommand::LoginQrCancel {
                    key: key.map(|key| key.expose().to_string()),
                },
                false,
                OnlineRpcKind::Ack,
                None,
            ),
            RpcCommand::OnlineLoginEmail { email, password } => (
                OnlineCommand::LoginEmail {
                    email,
                    password: password.expose().to_string(),
                },
                true,
                OnlineRpcKind::Auth,
                None,
            ),
            RpcCommand::OnlineLoginPhoneSendCode {
                phone,
                country_code,
            } => (
                OnlineCommand::LoginPhoneSendCode {
                    phone: phone.expose().to_string(),
                    country_code: normalize_country_code(&country_code),
                },
                true,
                OnlineRpcKind::Ack,
                None,
            ),
            RpcCommand::OnlineLoginPhoneSubmit {
                phone,
                captcha,
                country_code,
            } => (
                OnlineCommand::LoginPhoneSubmit {
                    phone: phone.expose().to_string(),
                    captcha: captcha.expose().to_string(),
                    country_code: normalize_country_code(&country_code),
                },
                true,
                OnlineRpcKind::Auth,
                None,
            ),
            RpcCommand::OnlineLoginCookie { cookie } => (
                OnlineCommand::LoginCookie {
                    cookie: cookie.expose().to_string(),
                },
                true,
                OnlineRpcKind::Auth,
                None,
            ),
            RpcCommand::OnlineSearch {
                query,
                kind,
                limit,
                offset,
            } => (
                OnlineCommand::Search {
                    query,
                    kind: online_host::online_search_kind(kind),
                    limit,
                    offset,
                },
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineUserPlaylists {
                uid,
                limit,
                offset,
            } => (
                OnlineCommand::UserPlaylists {
                    uid,
                    limit,
                    offset,
                },
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineRecommendPlaylists { limit } => (
                OnlineCommand::RecommendedPlaylists { limit },
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineDailySongs { .. } => (
                OnlineCommand::DailySongs,
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlinePersonalFm => (
                OnlineCommand::PersonalFm,
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineLikedSongs => (
                OnlineCommand::LikedSongs,
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineSetSongLike { track_id, like } => {
                if track_id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(ErrorCode::InvalidArgument, "track id must be positive"),
                        ),
                    );
                    return;
                }
                (
                    OnlineCommand::SetSongLike { track_id, like },
                    false,
                    OnlineRpcKind::Plain,
                    Some(track_id),
                )
            }
            RpcCommand::OnlinePlaylistDetail { playlist_id } => (
                OnlineCommand::PlaylistDetail { playlist_id },
                false,
                OnlineRpcKind::Plain,
                Some(playlist_id),
            ),
            RpcCommand::OnlinePlaylistTracks {
                playlist_id,
                limit,
                offset,
            } => (
                OnlineCommand::PlaylistTracks {
                    playlist_id,
                    limit,
                    offset,
                },
                false,
                OnlineRpcKind::Plain,
                Some(playlist_id),
            ),
            RpcCommand::OnlineAlbum { album_id } => (
                OnlineCommand::AlbumDetail { album_id },
                false,
                OnlineRpcKind::Plain,
                Some(album_id),
            ),
            RpcCommand::OnlineArtist { artist_id } => (
                OnlineCommand::ArtistDetail { artist_id },
                false,
                OnlineRpcKind::Plain,
                Some(artist_id),
            ),
            RpcCommand::OnlineArtistSongs {
                artist_id,
                limit,
                offset,
                order,
            } => (
                OnlineCommand::ArtistSongs {
                    artist_id,
                    limit,
                    offset,
                    order: online_host::online_artist_order(order),
                },
                false,
                OnlineRpcKind::Plain,
                Some(artist_id),
            ),
            RpcCommand::OnlineArtistAlbums {
                artist_id,
                limit,
                offset,
            } => (
                OnlineCommand::ArtistAlbums {
                    artist_id,
                    limit,
                    offset,
                },
                false,
                OnlineRpcKind::Plain,
                Some(artist_id),
            ),
            RpcCommand::OnlineResolveAudio { track_id, quality } => {
                if track_id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(ErrorCode::InvalidArgument, "track id must be positive"),
                        ),
                    );
                    return;
                }
                (
                    OnlineCommand::ResolveAudio {
                        track_id,
                        quality: quality
                            .map(online_host::online_quality)
                            .unwrap_or(default_quality),
                    },
                    false,
                    OnlineRpcKind::Plain,
                    Some(track_id),
                )
            }
            RpcCommand::OnlineCacheAudio {
                track_id,
                quality,
                track,
            } => {
                if track_id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(ErrorCode::InvalidArgument, "track id must be positive"),
                        ),
                    );
                    return;
                }
                (
                    OnlineCommand::CacheAudio {
                        track_id,
                        quality: quality
                            .map(online_host::online_quality)
                            .unwrap_or(default_quality),
                        track: track.map(|dto| netease::OnlineTrack::from(&dto)),
                    },
                    false,
                    OnlineRpcKind::Plain,
                    Some(track_id),
                )
            }
            RpcCommand::OnlineDownloadAudio {
                track,
                quality,
                include_cover,
                include_lyrics,
            } => {
                let online_track = netease::OnlineTrack::from(&track);
                if online_track.id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(ErrorCode::InvalidArgument, "track id must be positive"),
                        ),
                    );
                    return;
                }
                let id = online_track.id;
                (
                    OnlineCommand::DownloadAudio {
                        track: online_track,
                        quality: quality
                            .map(online_host::online_quality)
                            .unwrap_or(default_quality),
                        include_cover,
                        include_lyrics,
                    },
                    false,
                    OnlineRpcKind::Plain,
                    Some(id),
                )
            }
            RpcCommand::OnlineLyrics { track_id, refresh } => {
                if track_id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(ErrorCode::InvalidArgument, "track id must be positive"),
                        ),
                    );
                    return;
                }
                (
                    OnlineCommand::FetchLyrics { track_id, refresh },
                    false,
                    OnlineRpcKind::Plain,
                    Some(track_id),
                )
            }
            RpcCommand::OnlineCover {
                track_id,
                url,
                refresh,
            } => {
                if track_id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(ErrorCode::InvalidArgument, "track id must be positive"),
                        ),
                    );
                    return;
                }
                (
                    OnlineCommand::FetchCover {
                        track_id,
                        url,
                        refresh,
                    },
                    false,
                    OnlineRpcKind::Plain,
                    Some(track_id),
                )
            }
            RpcCommand::OnlinePlaylistCover {
                playlist_id,
                url,
                refresh,
            } => {
                if playlist_id <= 0 {
                    self.send_response(
                        client_id,
                        SessionResponse::error(
                            rpc_id,
                            RpcError::new(
                                ErrorCode::InvalidArgument,
                                "playlist id must be positive",
                            ),
                        ),
                    );
                    return;
                }
                (
                    OnlineCommand::FetchPlaylistCover {
                        playlist_id,
                        url,
                        refresh,
                    },
                    false,
                    OnlineRpcKind::Plain,
                    Some(playlist_id),
                )
            }
            RpcCommand::OnlineCleanupCache => (
                OnlineCommand::CleanupCache {
                    protected_tracks: self.online_protected_track_ids(),
                },
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineClearCache => (
                OnlineCommand::ClearCache {
                    protected_tracks: self.online_protected_track_ids(),
                },
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            RpcCommand::OnlineClearDownloads { .. } => (
                OnlineCommand::ClearDownloads {
                    protected_dirs: self.online_pending_download_dirs(),
                },
                false,
                OnlineRpcKind::Plain,
                None,
            ),
            _ => {
                self.send_response(
                    client_id,
                    SessionResponse::error(
                        rpc_id,
                        RpcError::new(ErrorCode::Internal, "not an async online command"),
                    ),
                );
                return;
            }
        };
        let deadline = Instant::now() + online_command_timeout(&worker_command);
        let download_dir = match &worker_command {
            OnlineCommand::DownloadAudio { track, .. } => {
                let layout =
                    netease::cache::DownloadLayout::new(&self.online.paths().download_dir);
                Some(layout.album_dir(&track.artist_display(), &track.album_display()))
            }
            _ => None,
        };
        match self.online.send(worker_command, force_start) {
            Ok(request_id) => {
                self.pending_online_rpcs.insert(
                    request_id,
                    PendingOnlineRpc {
                        client_id,
                        rpc_id,
                        kind,
                        track_id_hint,
                        deadline,
                        download_dir,
                    },
                );
            }
            Err(err) => {
                self.send_response(
                    client_id,
                    SessionResponse::error(rpc_id, rpc_error_from_provider(&err)),
                );
            }
        }
    }

    fn cleanup_online_after_logout(&mut self, shared: &Arc<ServerShared>) {
        let pending_current = self.online_playback.pending_current.take();
        self.online_playback.pending_prefetch = None;
        self.online_playback.requests.clear();
        if let Some(pending) = pending_current {
            if pending.generation == self.online_playback.generation {
                self.fail_remote_current_async(
                    pending.track_id,
                    Some(pending.request_id),
                    &ProviderError::Cancelled,
                    shared,
                );
            }
        }
    }

    fn finish_online_rpc(
        &mut self,
        pending: PendingOnlineRpc,
        result: Result<netease::Response, ProviderError>,
        shared: &Arc<ServerShared>,
    ) {
        let outcome: Result<RpcResult, RpcError> = match result {
            Err(err) => {
                if pending.kind == OnlineRpcKind::Logout {
                    // W4 logout clears the in-memory session even when credential
                    // deletion reports a storage error; stop the worker anyway.
                    self.online.stop_worker();
                    self.cleanup_online_after_logout(shared);
                }
                Err(rpc_error_from_provider(&err))
            }
            Ok(response) => match pending.kind {
                OnlineRpcKind::Plain => {
                    let downloaded = matches!(&response, netease::Response::Download(_));
                    let converted = response_to_rpc_result(response, pending.track_id_hint);
                    if downloaded
                        && converted.is_ok()
                        && self.config.providers.netease.download.add_to_library
                    {
                        self.add_downloads_to_library();
                    }
                    converted
                }
                OnlineRpcKind::Ack => match response {
                    netease::Response::Ack => Ok(RpcResult::ack_silent()),
                    other => response_to_rpc_result(other, pending.track_id_hint),
                },
                OnlineRpcKind::Auth => match response {
                    netease::Response::Auth(snapshot) => {
                        let update = self.online.record_auth(snapshot);
                        self.apply_online_auth_update(update);
                        let current = self.online.current_auth_snapshot();
                        Ok(RpcResult::OnlineAuth(auth_snapshot_dto(&current)))
                    }
                    _ => Err(RpcError::new(
                        ErrorCode::OnlineInternal,
                        "unexpected online auth response",
                    )),
                },
                OnlineRpcKind::QrStart => match response {
                    netease::Response::LoginQrStart(start) => Ok(RpcResult::OnlineLoginQrStart(
                        OnlineLoginQrStartDto::from(&start),
                    )),
                    _ => Err(RpcError::new(
                        ErrorCode::OnlineInternal,
                        "unexpected QR login response",
                    )),
                },
                OnlineRpcKind::QrPoll => match response {
                    netease::Response::LoginQr(outcome) => {
                        if let Some(auth) = &outcome.auth {
                            let update = self.online.record_auth(auth.clone());
                            self.apply_online_auth_update(update);
                        }
                        Ok(RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto::from(
                            &outcome,
                        )))
                    }
                    _ => Err(RpcError::new(
                        ErrorCode::OnlineInternal,
                        "unexpected QR login response",
                    )),
                },
                OnlineRpcKind::Logout => match response {
                    netease::Response::Auth(snapshot) => {
                        let update = self.online.record_auth(snapshot);
                        self.apply_online_auth_update(update);
                        self.online.stop_worker();
                        self.cleanup_online_after_logout(shared);
                        let current = self.online.current_auth_snapshot();
                        Ok(RpcResult::OnlineAuth(auth_snapshot_dto(&current)))
                    }
                    _ => Err(RpcError::new(
                        ErrorCode::OnlineInternal,
                        "unexpected online logout response",
                    )),
                },
            },
        };
        let response = match outcome {
            Ok(result) => SessionResponse::ok(pending.rpc_id, result),
            Err(error) => SessionResponse::error(pending.rpc_id, error),
        };
        self.send_response(pending.client_id, response);
    }

    fn cmd_online_set_enabled(&mut self, enabled: bool) -> Result<ExecOutcome, RpcError> {
        let was_running = self.online.worker_started();
        if let Err(detail) = self.online.set_enabled(enabled) {
            let (plain, structured) = config_write_notice(&detail);
            self.pending_plain_notices.push(plain);
            self.pending_online_notices.push(structured);
        }
        if !was_running {
            let snapshot = self.online.current_auth_snapshot();
            let dto = auth_snapshot_dto(&snapshot);
            self.broadcast(&ServerMessage::Event(SessionEvent::online_auth_changed(dto)));
        }
        let dto = self.online.status_dto(self.config.playback.prefetch_next);
        Ok(ExecOutcome::new(RpcResult::OnlineStatus(dto)))
    }

    fn cmd_online_set_quality(&mut self, quality: OnlineQuality) -> Result<ExecOutcome, RpcError> {
        let worker_quality = online_host::online_quality(quality);
        if let Err(detail) = self.online.set_quality(worker_quality) {
            let (plain, structured) = config_write_notice(&detail);
            self.pending_plain_notices.push(plain);
            self.pending_online_notices.push(structured);
        }
        // Keep the backend's fallback resolver in sync with the new tier.
        self.backend.command(BackendCommand::SetOnlineQuality {
            quality: worker_quality,
        });
        // If the current remote track is mid-resolution, cancel the old
        // request and restart resolution with the new tier. (The obsolete
        // prefetch is cancelled/restarted by refresh_next_preload after this
        // command returns.)
        let pending = self
            .online_playback
            .pending_current
            .as_ref()
            .map(|p| (p.position_ms, p.autoplay));
        if let Some((position_ms, autoplay)) = pending {
            if let Some(track) = self.queue.current().cloned() {
                if track_is_remote(&track) {
                    self.load_current_track(&track, position_ms, autoplay);
                }
            }
        }
        let dto = self.online.status_dto(self.config.playback.prefetch_next);
        Ok(ExecOutcome::new(RpcResult::OnlineStatus(dto)))
    }

    /// `online_set_prefs`: apply only the provided fields to the in-memory
    /// config + online host (no config.toml write, no worker start). The
    /// following `refresh_next_preload` after this command applies
    /// `prefetch_next` immediately.
    fn cmd_online_set_prefs(
        &mut self,
        prefetch_next: Option<bool>,
        cache_max_mb: Option<u32>,
        cache_max_age_days: Option<u32>,
        clean_on_startup: Option<bool>,
        add_to_library: Option<bool>,
    ) -> Result<ExecOutcome, RpcError> {
        if let Some(value) = cache_max_mb {
            if !(64..=65536).contains(&value) {
                return Err(RpcError::new(
                    ErrorCode::InvalidArgument,
                    "cache_max_mb must be between 64 and 65536",
                ));
            }
        }
        if let Some(value) = cache_max_age_days {
            if !(1..=3650).contains(&value) {
                return Err(RpcError::new(
                    ErrorCode::InvalidArgument,
                    "cache_max_age_days must be between 1 and 3650",
                ));
            }
        }
        if let Some(value) = prefetch_next {
            self.config.playback.prefetch_next = value;
        }
        if let Some(value) = cache_max_mb {
            self.config.providers.netease.cache.max_size_mb = value;
        }
        if let Some(value) = cache_max_age_days {
            self.config.providers.netease.cache.max_age_days = value;
        }
        if let Some(value) = clean_on_startup {
            self.config.providers.netease.cache.clean_on_startup = value;
        }
        if let Some(value) = add_to_library {
            self.config.providers.netease.download.add_to_library = value;
        }
        self.online.set_prefs(
            cache_max_mb,
            cache_max_age_days,
            clean_on_startup,
            add_to_library,
        );
        let dto = self.online.status_dto(self.config.playback.prefetch_next);
        Ok(ExecOutcome::new(RpcResult::OnlineStatus(dto)))
    }

    /// `download.add_to_library`: after a successful download, make sure the
    /// configured downloads directory is part of the browsing library roots
    /// and let the backend rescan. Existing roots are preserved and the root
    /// is only added once; playback and the queue are never touched.
    fn add_downloads_to_library(&mut self) {
        let download_dir = absolutize(&self.online.paths().download_dir);
        let mut roots = self.backend.library_snapshot(&self.library_roots).roots;
        if roots.is_empty() {
            roots = self.library_roots.clone();
        }
        if roots.iter().any(|root| *root == download_dir) {
            return;
        }
        roots.push(download_dir);
        self.library_roots = roots.clone();
        self.backend.command(BackendCommand::SetLibraryRoots { roots });
        self.mark_dirty();
        self.broadcast_library();
    }

    fn cmd_online_logout_offline(&mut self) -> Result<ExecOutcome, RpcError> {
        match self.online.offline_logout() {
            Ok(update) => {
                self.apply_online_auth_update(update);
                let snapshot = self.online.current_auth_snapshot();
                Ok(ExecOutcome::new(RpcResult::OnlineAuth(auth_snapshot_dto(
                    &snapshot,
                ))))
            }
            Err(err) => Err(rpc_error_from_provider(&err)),
        }
    }

    fn cmd_online_cache_audio_sync(
        &mut self,
        id: i64,
        quality: Option<OnlineQuality>,
    ) -> Result<ExecOutcome, RpcError> {
        if id <= 0 {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "track id must be positive",
            ));
        }
        let quality = quality
            .map(online_host::online_quality)
            .unwrap_or_else(|| self.online.quality());
        if let Some(hit) = self.online.lookup_cached_exact(id, quality) {
            return Ok(ExecOutcome::new(RpcResult::OnlineCachedAudio(
                OnlineCachedAudioDto::from(&hit),
            )));
        }
        Err(RpcError::new(
            ErrorCode::OnlineInternal,
            "online cache request requires async dispatch",
        ))
    }

    fn cmd_online_lyrics_sync(&mut self, id: i64, refresh: bool) -> Result<ExecOutcome, RpcError> {
        if id <= 0 {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "track id must be positive",
            ));
        }
        if !refresh {
            if let Some(payload) = self.online.cached_lyrics(id) {
                return Ok(ExecOutcome::new(RpcResult::OnlineLyrics(
                    online_host::lyrics_dto(id, &payload),
                )));
            }
        }
        Err(RpcError::new(
            ErrorCode::OnlineInternal,
            "online lyrics request requires async dispatch",
        ))
    }

    fn cmd_online_cover_sync(&mut self, id: i64, refresh: bool) -> Result<ExecOutcome, RpcError> {
        if id <= 0 {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "track id must be positive",
            ));
        }
        if !refresh {
            if let Some((path, file_type)) = self.online.cached_cover(id) {
                let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                let dto = OnlineCoverDto {
                    track_id: id,
                    path: path.to_string_lossy().into_owned(),
                    file_type,
                    size,
                    cache_hit: true,
                };
                return Ok(ExecOutcome::new(RpcResult::OnlineCover(dto)));
            }
        }
        Err(RpcError::new(
            ErrorCode::OnlineInternal,
            "online cover request requires async dispatch",
        ))
    }

    fn cmd_online_playlist_cover_sync(
        &mut self,
        playlist_id: i64,
        refresh: bool,
    ) -> Result<ExecOutcome, RpcError> {
        if playlist_id <= 0 {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "playlist id must be positive",
            ));
        }
        if !refresh {
            if let Some((path, file_type)) = self.online.cached_playlist_cover(playlist_id) {
                let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                let dto = OnlinePlaylistCoverDto {
                    playlist_id,
                    path: path.to_string_lossy().into_owned(),
                    file_type,
                    size,
                    cache_hit: true,
                };
                return Ok(ExecOutcome::new(RpcResult::OnlinePlaylistCover(dto)));
            }
        }
        Err(RpcError::new(
            ErrorCode::OnlineInternal,
            "online playlist cover request requires async dispatch",
        ))
    }

    fn cmd_online_sweep_sync(
        &mut self,
        sweep: CacheSweep,
        confirm: bool,
    ) -> Result<ExecOutcome, RpcError> {
        if sweep == CacheSweep::ClearDownloads && !confirm {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "clearing downloads requires explicit confirmation (confirm = true)",
            ));
        }
        let protected = self.online_protected_track_ids();
        let report = self
            .online
            .local_sweep(sweep, &protected, &[])
            .map_err(|err| rpc_error_from_provider(&err))?;
        let dto = OnlineCacheReportDto::from(&report);
        let result = match sweep {
            CacheSweep::ClearDownloads => RpcResult::OnlineDownloadsCleared(dto),
            CacheSweep::Cleanup | CacheSweep::ClearCache => RpcResult::OnlineCacheReport(dto),
        };
        Ok(ExecOutcome::new(result))
    }

    fn online_protected_track_ids(&self) -> HashSet<i64> {
        let mut ids = HashSet::new();
        if self.state != PlaybackState::Stopped {
            if let Some(track) = self.queue.current() {
                if let Some(id) = netease_song_id(&track.path) {
                    ids.insert(id);
                }
            }
            if let Some(next) = self.next_after_current() {
                if let Some(id) = netease_song_id(&next.path) {
                    ids.insert(id);
                }
            }
        }
        if let Some(pending) = &self.online_playback.pending_current {
            ids.insert(pending.track_id);
        }
        if let Some(prefetch) = &self.online_playback.pending_prefetch {
            ids.insert(prefetch.track_id);
        }
        ids
    }

    /// Album directories of in-flight `online_download_audio` RPCs passed to
    /// the worker so `online_clear_downloads` never deletes active output.
    fn online_pending_download_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .pending_online_rpcs
            .values()
            .filter_map(|pending| pending.download_dir.clone())
            .collect();
        dirs.sort();
        dirs.dedup();
        dirs
    }

    fn cmd_online_play(
        &mut self,
        action: OnlineQueueAction,
        tracks: Vec<OnlineTrackDto>,
        index: Option<usize>,
        autoplay: bool,
    ) -> Result<ExecOutcome, RpcError> {
        if tracks.is_empty() {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "no online tracks given",
            ));
        }
        let cache_dir = self.online.paths().cache_dir.clone();
        let converted: Vec<Track> = tracks
            .iter()
            .map(|dto| {
                let online_track = netease::OnlineTrack::from(dto);
                online_track_to_track(&online_track, Some(&cache_dir))
            })
            .collect();
        let added = converted.len();
        match action {
            OnlineQueueAction::Replace => {
                self.consecutive_failures = 0;
                let outcome = self.queue.play_selected(converted, index.unwrap_or(0));
                let mut out = match outcome {
                    AdvanceOutcome::Play(_) => {
                        let track = self.queue.current().cloned().ok_or_else(|| {
                            RpcError::new(ErrorCode::Internal, "queue lost its current track")
                        })?;
                        self.position_ms = 0;
                        self.state = if autoplay {
                            PlaybackState::Playing
                        } else {
                            PlaybackState::Paused
                        };
                        self.load_current_track(&track, 0, autoplay);
                        let result = self.online_queue_result(action, added, true);
                        ExecOutcome::new(RpcResult::OnlineQueue(result))
                    }
                    AdvanceOutcome::Stop => {
                        self.state = PlaybackState::Stopped;
                        self.position_ms = 0;
                        self.cancel_online_playback();
                        self.backend.command(BackendCommand::Stop);
                        let result = self.online_queue_result(action, added, false);
                        ExecOutcome::new(RpcResult::OnlineQueue(result))
                    }
                };
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                Ok(out)
            }
            OnlineQueueAction::Next | OnlineQueueAction::Append => {
                let first = match action {
                    OnlineQueueAction::Next => self.queue.play_next_many(converted),
                    OnlineQueueAction::Append => self.queue.add_many_to_queue(converted),
                    OnlineQueueAction::Replace => unreachable!(),
                };
                if self.queue.current().is_none() && autoplay {
                    if let Some(first_index) = first {
                        self.consecutive_failures = 0;
                        let advance = self
                            .queue
                            .jump_to(first_index)
                            .unwrap_or(AdvanceOutcome::Stop);
                        let mut out = self.apply_advance(advance, "playing");
                        let result = self.online_queue_result(action, added, true);
                        out.result = RpcResult::OnlineQueue(result);
                        out.status_changed = true;
                        out.queue_changed = true;
                        out.dirty = true;
                        return Ok(out);
                    }
                }
                let result = self.online_queue_result(action, added, false);
                let mut out = ExecOutcome::new(RpcResult::OnlineQueue(result));
                out.status_changed = true;
                out.queue_changed = true;
                out.dirty = true;
                Ok(out)
            }
        }
    }

    fn online_queue_result(
        &self,
        action: OnlineQueueAction,
        added: usize,
        started: bool,
    ) -> OnlineQueueResult {
        OnlineQueueResult {
            action,
            added,
            queue_len: self.queue.len(),
            queue_pos: self.queue.pos(),
            started,
            current: self.queue.current().map(|track| self.track_info(track)),
        }
    }

    // ---- state helpers --------------------------------------------------

    /// Predict the entry natural gapless playback advances to without
    /// touching the live queue (clone + advance_natural keeps shuffle order,
    /// history and repeat rules identical to the real transition).
    fn next_after_current(&self) -> Option<Track> {
        let mut probe = self.queue.clone();
        match probe.advance_natural() {
            AdvanceOutcome::Play(_) => probe.current().cloned(),
            AdvanceOutcome::Stop => None,
        }
    }

    /// Tell the backend which track follows the current one so gapless-enabled
    /// engines can preload it, and drive the online prefetch of the next
    /// remote track.
    fn refresh_next_preload(&mut self) {
        let track = if self.shutdown_reason.is_some() || self.state == PlaybackState::Stopped {
            None
        } else {
            self.next_after_current()
        };
        self.update_online_prefetch(track.as_ref());
        match track {
            Some(track) if track_is_remote(&track) => {
                if let Some(cached_path) = self.next_preload_cached_path(&track) {
                    self.backend
                        .command(BackendCommand::SetNextCached { track, cached_path });
                } else {
                    self.backend.command(BackendCommand::SetNext { track: None });
                }
            }
            other => self.backend.command(BackendCommand::SetNext { track: other }),
        }
    }

    /// Cached file the actor approves for preloading the next remote track:
    /// exact tier first, and the best fallback only when the worker cannot
    /// resolve exact quality. While an exact prefetch is pending this is None
    /// so the backend never preloads a lower tier behind the actor's back.
    fn next_preload_cached_path(&self, track: &Track) -> Option<PathBuf> {
        let track_id = netease_song_id(&track.path)?;
        let quality = self.online.quality();
        if let Some(hit) = self.online.lookup_cached_exact(track_id, quality) {
            return Some(hit.path);
        }
        if !self.online.can_resolve_exact() {
            return self
                .online
                .lookup_cached_fallback(track_id, quality)
                .map(|hit| hit.path);
        }
        None
    }

    /// Start/keep/cancel the background cache prefetch for the next remote
    /// track (only while playing and `playback.prefetch_next` is true).
    fn update_online_prefetch(&mut self, next: Option<&Track>) {
        let want = match next {
            Some(track)
                if self.state == PlaybackState::Playing
                    && self.config.playback.prefetch_next =>
            {
                if let Some(track_id) = netease_song_id(&track.path) {
                    let quality = self.online.quality();
                    let exact_cached = self.online.lookup_cached_exact(track_id, quality).is_some();
                    if !exact_cached && self.online.can_resolve_exact() {
                        Some((
                            track_id,
                            quality,
                            track.path.clone(),
                            online_track_meta_from_track(track, track_id),
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((track_id, quality, _, _)) = &want {
            if let Some(pref) = &self.online_playback.pending_prefetch {
                if pref.track_id == *track_id
                    && pref.quality == *quality
                    && pref.generation == self.online_playback.generation
                    && self.online_playback.requests.contains_key(&pref.request_id)
                {
                    return;
                }
            }
        }
        // Drop/cancel an obsolete prefetch.
        if let Some(pref) = self.online_playback.pending_prefetch.take() {
            if self.online_playback.requests.remove(&pref.request_id).is_some() {
                self.online.cancel_request(pref.request_id);
            }
        }
        let Some((track_id, quality, path, meta)) = want else {
            return;
        };
        if let Some(cur) = &self.online_playback.pending_current {
            if cur.track_id == track_id
                && cur.quality == quality
                && cur.generation == self.online_playback.generation
            {
                return;
            }
        }
        let generation = self.online_playback.generation;
        let command = OnlineCommand::CacheAudio {
            track_id,
            quality,
            track: Some(meta),
        };
        match self.online.send(command, false) {
            Ok(request_id) => {
                self.online_playback
                    .requests
                    .insert(request_id, PlaybackRequest::Prefetch { generation });
                self.online_playback.pending_prefetch = Some(PendingPrefetch {
                    generation,
                    track_path: path,
                    track_id,
                    quality,
                    request_id,
                    deadline: Instant::now() + ONLINE_RPC_LONG_TIMEOUT,
                });
            }
            Err(_) => {
                // Disabled / no credentials / worker unavailable: prefetch is
                // silent and never starts a worker when the gate fails.
            }
        }
    }

    fn track_duration_ms(&self, track: &Track) -> u64 {
        self.backend
            .duration_ms(track)
            .filter(|d| *d > 0)
            .unwrap_or(track.duration_ms)
    }

    fn track_info(&self, track: &Track) -> TrackInfo {
        TrackInfo::from_track(track, self.track_duration_ms(track))
    }

    fn ui_clients(&self) -> usize {
        self.clients
            .values()
            .filter(|c| c.role == ClientRole::Ui)
            .count()
    }

    fn status_snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            session: self.session.clone(),
            state: self.state,
            track: self.queue.current().map(|t| self.track_info(t)),
            position_ms: self.position_ms,
            volume: self.volume,
            muted: self.muted,
            order: self.queue.order(),
            repeat: self.queue.repeat(),
            queue_len: self.queue.len(),
            queue_pos: self.queue.pos(),
            shuffle: self.queue.order() == PlaybackOrder::Shuffle,
            ui_clients: self.ui_clients(),
            pid: self.pid,
            buffering: self.buffering,
        }
    }

    fn queue_snapshot(&self) -> QueueSnapshot {
        let pos = self.queue.pos();
        let items = self
            .queue
            .tracks()
            .iter()
            .enumerate()
            .map(|(index, track)| QueueEntry {
                index,
                current: pos == Some(index),
                track: self.track_info(track),
            })
            .collect();
        QueueSnapshot {
            session: self.session.clone(),
            queue_len: self.queue.len(),
            queue_pos: pos,
            order: self.queue.order(),
            repeat: self.queue.repeat(),
            shuffle: self.queue.order() == PlaybackOrder::Shuffle,
            items,
        }
    }

    fn library_view(&self) -> LibraryView {
        let snapshot = self.backend.library_snapshot(&self.library_roots);
        let roots = snapshot
            .roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let tracks = snapshot
            .tracks
            .iter()
            .map(LibraryTrack::from_track)
            .collect();
        LibraryView {
            session: self.session.clone(),
            roots,
            tracks,
            scanning: self.backend.library_scanning(),
            errors: self.backend.library_errors(),
        }
    }

    fn library_update(&self) -> LibraryUpdate {
        let snapshot = self.backend.library_snapshot(&self.library_roots);
        LibraryUpdate {
            roots: snapshot
                .roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            track_count: snapshot.tracks.len(),
            errors: self.backend.library_errors(),
            scanning: self.backend.library_scanning(),
        }
    }

    fn broadcast_library(&self) {
        let update = self.library_update();
        let line = Self::encode(&ServerMessage::Event(SessionEvent::library(update)));
        for client in self.clients.values() {
            if client.role == ClientRole::Ui {
                let _ = client.tx.send(line.clone());
            }
        }
    }

    /// Forward one spectrum frame to role=ui clients only.
    fn broadcast_spectrum(&self, bands: Vec<f32>) {
        if self.ui_clients() == 0 {
            return;
        }
        let line = Self::encode(&ServerMessage::Event(SessionEvent::spectrum(bands)));
        for client in self.clients.values() {
            if client.role == ClientRole::Ui {
                let _ = client.tx.send(line.clone());
            }
        }
    }

    /// Keep the backend spectrum pump in sync with the UI/playback state:
    /// analysing audio only makes sense while a UI is attached and playing.
    fn sync_spectrum(&mut self) {
        let wanted = self.shutdown_reason.is_none()
            && self.ui_clients() > 0
            && self.state == PlaybackState::Playing;
        if wanted == self.spectrum_active {
            return;
        }
        self.spectrum_active = wanted;
        self.backend
            .command(BackendCommand::SetSpectrumActive(wanted));
    }

    fn resolve_paths(&self, paths: &[String]) -> Result<Vec<Track>, RpcError> {
        let has_remote = paths.iter().any(|raw| is_remote_uri(raw));
        if !has_remote {
            // Local-only input keeps the exact existing backend behaviour.
            let raw: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            return self
                .backend
                .resolve_tracks(&raw)
                .map_err(|message| RpcError::new(ErrorCode::InvalidArgument, message));
        }
        // Mixed input: remote URIs become remote Tracks (cache metadata or
        // placeholder); local entries still go through the backend.
        let cache_dir = self.online.paths().cache_dir.clone();
        let mut out: Vec<Track> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for raw in paths {
            if is_remote_uri(raw) {
                let path = PathBuf::from(raw);
                let track = track_for_remote_uri(&path, &cache_dir);
                if seen.insert(track.path.clone()) {
                    out.push(track);
                }
            } else {
                let tracks = self
                    .backend
                    .resolve_tracks(&[PathBuf::from(raw)])
                    .map_err(|message| RpcError::new(ErrorCode::InvalidArgument, message))?;
                for track in tracks {
                    if seen.insert(track.path.clone()) {
                        out.push(track);
                    }
                }
            }
        }
        Ok(out)
    }

    fn resolve_nonempty(&self, paths: &[String]) -> Result<Vec<Track>, RpcError> {
        if paths.is_empty() {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "no paths given",
            ));
        }
        let tracks = self.resolve_paths(paths)?;
        if tracks.is_empty() {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "no playable tracks found",
            ));
        }
        Ok(tracks)
    }

    fn mark_dirty(&mut self) {
        if self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    // ---- persistence -----------------------------------------------------

    fn build_snapshot(&self) -> SessionSnapshot {
        let mut remote_tracks: BTreeMap<String, Track> = BTreeMap::new();
        for track in self.queue.tracks() {
            if track_is_remote(track) {
                remote_tracks.insert(track.path.to_string_lossy().into_owned(), track.clone());
            }
        }
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            library_roots: self
                .library_roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            queue: self
                .queue
                .tracks()
                .iter()
                .map(|t| t.path.to_string_lossy().into_owned())
                .collect(),
            queue_pos: self.queue.pos(),
            order: self.queue.order(),
            repeat: self.queue.repeat(),
            now: self
                .queue
                .current()
                .map(|t| t.path.to_string_lossy().into_owned()),
            position_ms: self.position_ms,
            volume: self.volume,
            muted: self.muted,
            updated_at: now_rfc3339(),
            remote_tracks,
        }
    }

    /// Write the snapshot now. Failures only log + notice, never crash.
    fn save_now(&mut self, shared: &ServerShared) -> bool {
        let snapshot = self.build_snapshot();
        let path = self.paths.session_state(&self.session);
        match save_snapshot(&path, &snapshot) {
            Ok(()) => {
                self.dirty_since = None;
                self.save_warned = false;
                shared.set_status(self.status_snapshot());
                true
            }
            Err(e) => {
                if !self.save_warned {
                    self.save_warned = true;
                    let notice = Notice::new(
                        NoticeKind::Warning,
                        format!("failed to save session state to {}: {e}", path.display()),
                    );
                    eprintln!("ymp daemon: {}", notice.message);
                    self.broadcast_notice(notice);
                }
                false
            }
        }
    }

    fn prepare_shutdown(&mut self, reason: ShutdownReason, shared: &ServerShared) {
        if self.shutdown_reason.is_some() {
            return;
        }
        self.shutdown_reason = Some(reason);
        shared.set_exit_reason(reason);
        // Normal exits always save; failures do not prevent the exit.
        let _ = self.save_now(shared);
    }

    // ---- outbound messages -----------------------------------------------

    fn encode(message: &ServerMessage) -> String {
        let mut line = match serde_json::to_string(message) {
            Ok(text) => text,
            Err(_) => "{\"type\":\"event\",\"v\":2,\"event\":\"notice\",\"kind\":\"error\",\"message\":\"encoding failure\"}".to_string(),
        };
        line.push('\n');
        line
    }

    fn send_to_tx(&self, tx: &Sender<String>, message: &ServerMessage) {
        let _ = tx.send(Self::encode(message));
    }

    fn send_response(&self, client_id: u64, response: SessionResponse) {
        if let Some(client) = self.clients.get(&client_id) {
            let _ = client
                .tx
                .send(Self::encode(&ServerMessage::Response(response)));
        }
    }

    fn broadcast(&self, message: &ServerMessage) {
        let line = Self::encode(message);
        for client in self.clients.values() {
            let _ = client.tx.send(line.clone());
        }
    }

    fn broadcast_status(&self, shared: &ServerShared) {
        let status = self.status_snapshot();
        shared.set_status(status.clone());
        self.broadcast(&ServerMessage::Event(SessionEvent::status(status)));
    }

    fn broadcast_notice(&self, notice: Notice) {
        self.broadcast(&ServerMessage::Event(SessionEvent::notice(notice)));
    }

    fn broadcast_shutdown(&self, reason: ShutdownReason) {
        self.broadcast(&ServerMessage::Event(SessionEvent::shutdown(reason)));
    }
}

/// Worker failures that mean exact-quality resolution is unavailable and the
/// actor may fall back to the best other cached tier (with a visible notice).
fn worker_unavailable_allows_fallback(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Offline
            | ProviderError::Timeout
            | ProviderError::NotEnabled
            | ProviderError::WorkerUnavailable
    )
}

/// Build the plain + structured notices for a cached-quality fallback. The
/// message always names both the requested and actual tier, and explicitly
/// says "downgraded" when the actual tier is lower.
fn quality_fallback_notices(
    track_id: i64,
    requested: WorkerQuality,
    hit: &netease::CachedAudio,
    request_id: Option<u64>,
) -> (Notice, OnlineNoticeEvent) {
    let actual = hit.actual_quality.unwrap_or(hit.requested);
    let downgraded = actual.is_lower_than(requested);
    let message = if downgraded {
        format!(
            "requested {} quality is unavailable for track {track_id}; downgraded to cached {} quality",
            requested.as_str(),
            actual.as_str()
        )
    } else {
        format!(
            "requested {} quality is unavailable for track {track_id}; playing cached {} quality",
            requested.as_str(),
            actual.as_str()
        )
    };
    let structured = OnlineNoticeEvent {
        kind: NoticeKind::Warning,
        code: "quality_fallback".to_string(),
        message: message.clone(),
        track_id: Some(track_id),
        request_id,
        retryable: false,
        needs_login: false,
    };
    (Notice::new(NoticeKind::Warning, message), structured)
}

/// Build notices for a server-side downgrade reported by a successful
/// `CacheAudio` response (requested preference is never rewritten).
fn quality_downgrade_notices(
    track_id: i64,
    requested: WorkerQuality,
    cached_tier: WorkerQuality,
    actual_quality: Option<WorkerQuality>,
    request_id: Option<u64>,
) -> (Notice, OnlineNoticeEvent) {
    let actual = actual_quality.unwrap_or(cached_tier);
    let message = format!(
        "requested {} quality for track {track_id}; service provided {} quality (downgraded)",
        requested.as_str(),
        actual.as_str()
    );
    let structured = OnlineNoticeEvent {
        kind: NoticeKind::Warning,
        code: "quality_downgraded".to_string(),
        message: message.clone(),
        track_id: Some(track_id),
        request_id,
        retryable: false,
        needs_login: false,
    };
    (Notice::new(NoticeKind::Warning, message), structured)
}

/// Deadline budget for one async online RPC, derived from the worker command.
fn online_command_timeout(command: &OnlineCommand) -> Duration {
    match command {
        OnlineCommand::CacheAudio { .. }
        | OnlineCommand::DownloadAudio { .. }
        | OnlineCommand::CleanupCache { .. }
        | OnlineCommand::ClearCache { .. }
        | OnlineCommand::ClearDownloads { .. } => ONLINE_RPC_LONG_TIMEOUT,
        _ => ONLINE_RPC_TIMEOUT,
    }
}

/// Phone login country code: trimmed digits, default "86" (NetEase mainland).
fn normalize_country_code(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('+').trim();
    if trimmed.is_empty() {
        "86".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn fallback_allowed_only_for_worker_unavailable_errors() {
        for err in [
            ProviderError::Offline,
            ProviderError::Timeout,
            ProviderError::NotEnabled,
            ProviderError::WorkerUnavailable,
        ] {
            assert!(worker_unavailable_allows_fallback(&err), "{err:?}");
        }
        for err in [
            ProviderError::VipRequired,
            ProviderError::CopyrightRestricted,
            ProviderError::RegionRestricted,
            ProviderError::LoginExpired,
            ProviderError::NotAuthenticated,
            ProviderError::UnsupportedFormat {
                format: "ncm".into(),
            },
            ProviderError::RateLimited {
                retry_after_ms: None,
            },
            ProviderError::Internal {
                detail: "x".into(),
            },
            ProviderError::EmptyUrl {
                track_id: 1,
                requested: WorkerQuality::Hires,
                reason: netease::AudioUnavailableReason::VipRequired,
            },
        ] {
            assert!(!worker_unavailable_allows_fallback(&err), "{err:?}");
        }
    }

    #[test]
    fn online_command_timeouts_classify_transfers_and_sweeps_as_long() {
        let long = [
            OnlineCommand::CacheAudio {
                track_id: 1,
                quality: WorkerQuality::Hires,
                track: None,
            },
            OnlineCommand::DownloadAudio {
                track: netease::OnlineTrack::default(),
                quality: WorkerQuality::Hires,
                include_cover: false,
                include_lyrics: false,
            },
            OnlineCommand::CleanupCache {
                protected_tracks: HashSet::new(),
            },
            OnlineCommand::ClearCache {
                protected_tracks: HashSet::new(),
            },
            OnlineCommand::ClearDownloads {
                protected_dirs: Vec::new(),
            },
        ];
        for command in long {
            assert_eq!(
                online_command_timeout(&command),
                ONLINE_RPC_LONG_TIMEOUT,
                "{command:?}"
            );
        }
        let short = OnlineCommand::Search {
            query: "q".into(),
            kind: netease::SearchKind::Song,
            limit: 10,
            offset: 0,
        };
        assert_eq!(online_command_timeout(&short), ONLINE_RPC_TIMEOUT);
        assert!(ONLINE_RPC_TIMEOUT < ONLINE_RPC_LONG_TIMEOUT);
    }
}
