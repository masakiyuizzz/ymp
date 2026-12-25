//! Session actor: single-threaded owner of the queue, playback state and
//! persistence. RPC commands, backend events and shutdown requests all arrive
//! through one channel, so every state transition is serialized here.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{Config, Paths};
use crate::core::{
    AdvanceOutcome, PlaybackMode, PlaybackOrder, Queue, RemoveOutcome, Repeat, Track,
};

use super::backend::{
    absolutize, BackendCommand, BackendEvent, SessionBackend,
};
use super::fsutil::now_rfc3339;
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
        if let Some((track, autoplay)) = load_plan {
            backend.command(BackendCommand::Load {
                track,
                position_ms,
                autoplay,
            });
        }

        let actor = Self {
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
        };
        actor.refresh_next_preload();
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
        wait.max(Duration::from_millis(1))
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
        // Client set / playback state / shutdown may have changed: keep the
        // backend spectrum pump in sync with them.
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
                self.broadcast_notice(Notice::new(NoticeKind::Error, message));
                // Output-device failures (track_error=false) never advance the
                // queue: the engine reconnects and keeps the current track.
                if !track_error || self.state != PlaybackState::Playing {
                    return;
                }
                // Ignore errors for other tracks (for example a preloaded
                // successor that failed to open while the current one plays).
                let current_path = self.queue.current().map(|t| t.path.clone());
                let is_current = match (&path, &current_path) {
                    (Some(failed), Some(current)) => failed == current,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if !is_current {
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
                    self.consecutive_failures = 0;
                    self.state = PlaybackState::Playing;
                    self.backend.command(BackendCommand::Play);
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
                    self.backend.command(BackendCommand::Load {
                        track: track.clone(),
                        position_ms: 0,
                        autoplay,
                    });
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
                self.consecutive_failures = 0;
                self.state = PlaybackState::Playing;
                self.backend.command(BackendCommand::Play);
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
                    self.backend.command(BackendCommand::Stop);
                    let mut out = ExecOutcome::ack("queue is empty");
                    out.status_changed = true;
                    out.dirty = true;
                    return out;
                };
                self.position_ms = 0;
                self.state = PlaybackState::Playing;
                self.backend.command(BackendCommand::Load {
                    track: track.clone(),
                    position_ms: 0,
                    autoplay: true,
                });
                let mut out = ExecOutcome::ack(format!("{verb} {}", track.display_title()));
                out.status_changed = true;
                out.dirty = true;
                out
            }
            AdvanceOutcome::Stop => {
                self.state = PlaybackState::Stopped;
                self.position_ms = 0;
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
                                        self.backend.command(BackendCommand::Load {
                                            track,
                                            position_ms: 0,
                                            autoplay: true,
                                        });
                                    }
                                    PlaybackState::Paused => {
                                        self.backend.command(BackendCommand::Load {
                                            track,
                                            position_ms: 0,
                                            autoplay: false,
                                        });
                                    }
                                    PlaybackState::Stopped => {
                                        self.backend.command(BackendCommand::Stop);
                                    }
                                }
                            }
                        }
                        None => {
                            self.state = PlaybackState::Stopped;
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
                let detail = playlist::read_playlist(&dir, &name, &|p| backend.exists(p))?;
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
                let detail = playlist::read_playlist(&dir, &name, &|p| backend.exists(p))?;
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
                        self.backend.command(BackendCommand::Load {
                            track,
                            position_ms: 0,
                            autoplay: true,
                        });
                        ExecOutcome::ack(format!(
                            "playing {count} track(s) from playlist {}",
                            detail.name
                        ))
                    }
                    AdvanceOutcome::Stop => {
                        self.state = PlaybackState::Stopped;
                        self.position_ms = 0;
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
    /// engines can preload it.
    fn refresh_next_preload(&self) {
        let track = if self.shutdown_reason.is_some() || self.state == PlaybackState::Stopped {
            None
        } else {
            self.next_after_current()
        };
        self.backend.command(BackendCommand::SetNext { track });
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
        let raw: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        self.backend
            .resolve_tracks(&raw)
            .map_err(|message| RpcError::new(ErrorCode::InvalidArgument, message))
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
            Err(_) => "{\"type\":\"event\",\"v\":1,\"event\":\"notice\",\"kind\":\"error\",\"message\":\"encoding failure\"}".to_string(),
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
