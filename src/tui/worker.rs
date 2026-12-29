//! Background worker threads for online RPCs (UI-2 / H-2).
//!
//! The TUI event loop must never block on network-backed RPCs. Two dedicated
//! lanes own separate Ctl connections to the same daemon session:
//!
//! - **interactive** — status, search, detail, lyrics, cover, resolve, login,
//!   logout, enable/quality/prefs and other quick requests;
//! - **transfer** — long-running batch work such as downloads, cache audio and
//!   cache/download sweeps.
//!
//! A batch download therefore never queues searches, lyrics, covers, login
//! polls or cancellations behind it. Results are matched by the globally unique
//! request id, so the UI outbox / pending / generation semantics are unchanged.
//!
//! Each lane drains and discards broadcasts received on its own connection
//! after every job (the UI connection owns event handling), reconnects lazily
//! after a disconnect, and only replays requests once when they are read-only
//! or idempotent — downloads, cache audio and login requests are never
//! replayed automatically (L-8).

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::Paths;
use crate::daemon::{ClientError, RpcCommand, RpcResult, SessionClient};

pub struct OnlineJob {
    pub id: u64,
    pub command: RpcCommand,
    pub timeout_secs: u64,
}

pub struct OnlineJobResult {
    pub id: u64,
    pub result: Result<RpcResult, ClientError>,
}

enum WorkerMsg {
    Job(OnlineJob),
    Stop,
}

/// Which worker lane executes one RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Interactive,
    Transfer,
}

/// Long-running / batch online commands go to the transfer lane.
pub fn lane_for(command: &RpcCommand) -> Lane {
    match command {
        RpcCommand::OnlineDownloadAudio { .. }
        | RpcCommand::OnlineCacheAudio { .. }
        | RpcCommand::OnlineCleanupCache
        | RpcCommand::OnlineClearCache
        | RpcCommand::OnlineClearDownloads { .. } => Lane::Transfer,
        _ => Lane::Interactive,
    }
}

/// Whether a request can be safely replayed once after the daemon closed an
/// idle connection. Only read-only queries and idempotent local state updates
/// qualify; downloads, cache audio, login, playback and clear/sweep requests
/// are never replayed automatically.
pub fn replay_safe(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::OnlineStatus
            | RpcCommand::OnlineSetEnabled { .. }
            | RpcCommand::OnlineSetQuality { .. }
            | RpcCommand::OnlineSetPrefs { .. }
            | RpcCommand::OnlineSearch { .. }
            | RpcCommand::OnlineUserPlaylists { .. }
            | RpcCommand::OnlineRecommendPlaylists { .. }
            | RpcCommand::OnlineDailySongs { .. }
            | RpcCommand::OnlinePersonalFm
            | RpcCommand::OnlineLikedSongs
            | RpcCommand::OnlinePlaylistCover { .. }
            | RpcCommand::OnlinePlaylistDetail { .. }
            | RpcCommand::OnlinePlaylistTracks { .. }
            | RpcCommand::OnlineAlbum { .. }
            | RpcCommand::OnlineArtist { .. }
            | RpcCommand::OnlineArtistSongs { .. }
            | RpcCommand::OnlineArtistAlbums { .. }
            | RpcCommand::OnlineResolveAudio { .. }
            | RpcCommand::OnlineLyrics { .. }
            | RpcCommand::OnlineCover { .. }
    )
}

/// Handle owned by the App loop. Dropping it does not block the UI.
pub struct OnlineWorker {
    interactive_tx: Sender<WorkerMsg>,
    transfer_tx: Sender<WorkerMsg>,
    rx: Receiver<OnlineJobResult>,
    handles: Vec<JoinHandle<()>>,
    done_rx: Receiver<()>,
}

impl OnlineWorker {
    /// Spawn the two lane threads. Each connects lazily on its first job.
    pub fn spawn(paths: &Paths, session: &str) -> Self {
        let (interactive_tx, interactive_rx) = mpsc::channel::<WorkerMsg>();
        let (transfer_tx, transfer_rx) = mpsc::channel::<WorkerMsg>();
        let (res_tx, res_rx) = mpsc::channel::<OnlineJobResult>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut handles = Vec::new();
        let mut spawn_lane = |name: &str, rx: Receiver<WorkerMsg>| {
            let paths = paths.clone();
            let session = session.to_string();
            let res = res_tx.clone();
            let done = done_tx.clone();
            match thread::Builder::new()
                .name(name.to_string())
                .spawn(move || worker_loop(paths, session, rx, res, done))
            {
                Ok(handle) => handles.push(handle),
                Err(_) => {}
            }
        };
        spawn_lane("ymp-ui-online", interactive_rx);
        spawn_lane("ymp-ui-transfer", transfer_rx);
        drop(res_tx);
        drop(done_tx);
        Self {
            interactive_tx,
            transfer_tx,
            rx: res_rx,
            handles,
            done_rx,
        }
    }

    pub fn submit(&self, job: OnlineJob) -> bool {
        let tx = match lane_for(&job.command) {
            Lane::Interactive => &self.interactive_tx,
            Lane::Transfer => &self.transfer_tx,
        };
        tx.send(WorkerMsg::Job(job)).is_ok()
    }

    pub fn try_recv(&self) -> Option<OnlineJobResult> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }

    /// Ask both lanes to stop and join the threads that finish within a short
    /// grace period. A lane blocked inside a long transfer request is detached
    /// (its own per-request timeout bounds it) so quitting never hangs the UI.
    pub fn shutdown(mut self) {
        let _ = self.interactive_tx.send(WorkerMsg::Stop);
        let _ = self.transfer_tx.send(WorkerMsg::Stop);
        let expected = self.handles.len();
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut finished = 0usize;
        while finished < expected {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.done_rx.recv_timeout(remaining) {
                Ok(()) => finished += 1,
                Err(_) => break,
            }
        }
        let handles = std::mem::take(&mut self.handles);
        for handle in handles {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for OnlineWorker {
    fn drop(&mut self) {
        let _ = self.interactive_tx.send(WorkerMsg::Stop);
        let _ = self.transfer_tx.send(WorkerMsg::Stop);
    }
}

fn worker_loop(
    paths: Paths,
    session: String,
    rx: Receiver<WorkerMsg>,
    tx: Sender<OnlineJobResult>,
    done: Sender<()>,
) {
    let mut client: Option<SessionClient> = None;
    loop {
        let msg = match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            WorkerMsg::Stop => break,
            WorkerMsg::Job(job) => {
                let result = run_job(&paths, &session, &mut client, job.command, job.timeout_secs);
                if tx.send(OnlineJobResult { id: job.id, result }).is_err() {
                    break;
                }
            }
        }
    }
    // Close this lane's Ctl connection (joins its reader thread) before exit.
    drop(client);
    let _ = done.send(());
}

fn connection_lost(result: &Result<RpcResult, ClientError>) -> bool {
    matches!(
        result,
        Err(ClientError::NoSession { .. })
            | Err(ClientError::Disconnected { .. })
            | Err(ClientError::Io(_))
    )
}

fn run_job(
    paths: &Paths,
    session: &str,
    client: &mut Option<SessionClient>,
    command: RpcCommand,
    timeout_secs: u64,
) -> Result<RpcResult, ClientError> {
    if client.is_none() {
        match SessionClient::connect_ctl(paths, session) {
            Ok(c) => *client = Some(c),
            Err(error) => return Err(error),
        }
    }
    let Some(conn) = client.as_mut() else {
        return Err(ClientError::Protocol("online worker has no connection".to_string()));
    };
    let timeout = Duration::from_secs(timeout_secs.clamp(1, 600));
    let outcome = conn.request_timeout(command.clone(), timeout);
    // Drain and discard broadcasts received on this connection (the UI
    // connection owns event handling and receives the same broadcasts).
    while let Ok(Some(_)) = conn.try_next_event() {}
    if !connection_lost(&outcome) {
        return outcome;
    }
    *client = None;
    // The daemon restarted or dropped an idle connection. Replay only when the
    // request is read-only or idempotent; downloads / cache audio / login
    // requests are never repeated automatically (L-8).
    if !replay_safe(&command) {
        return outcome;
    }
    match SessionClient::connect_ctl(paths, session) {
        Ok(mut fresh) => {
            let retry = fresh.request_timeout(command, timeout);
            while let Ok(Some(_)) = fresh.try_next_event() {}
            if !connection_lost(&retry) {
                *client = Some(fresh);
            }
            retry
        }
        Err(_) => outcome,
    }
}
