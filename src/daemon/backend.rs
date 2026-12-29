//! Integration seam for the real audio engine and library index (T3/T5).
//!
//! The session actor owns the pure state machine (queue, status, persistence)
//! and talks to the outside world only through SessionBackend:
//! - synchronous queries: path resolution, metadata/duration, file existence;
//! - fire-and-forget control commands: BackendCommand;
//! - asynchronous engine events: BackendEvent via BackendEventTx.
//!
//! PlaceholderBackend is the default until the audio engine and library index
//! are wired in; it resolves individual existing files, reports durations
//! recorded on the Track, and ignores commands.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use crate::config::EqualizerSettings;
use crate::core::{LibrarySnapshot, Track};
use crate::online::Quality as OnlineQualityTier;
use super::actor::ActorMsg;

/// Control commands the actor sends to the playback engine.
/// Not Eq: SetEqualizer carries f32 gains.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendCommand {
    /// Load a track into the engine. position_ms is the starting position;
    /// autoplay=false loads it paused. This is the only command that changes
    /// the current track.
    Load {
        track: Track,
        position_ms: u64,
        autoplay: bool,
    },
    /// Load a remote track from the cached audio file the actor already
    /// resolved (keeps cache-tier selection in one place so the backend never
    /// picks a different quality than the actor/worker decided).
    LoadCached {
        track: Track,
        cached_path: PathBuf,
        position_ms: u64,
        autoplay: bool,
    },
    Play,
    Pause,
    Stop,
    Seek { position_ms: u64 },
    SetVolume { volume: u8, muted: bool },
    /// Apply a validated equalizer snapshot at runtime (no config write; the
    /// caller persists it to config.toml).
    SetEqualizer(EqualizerSettings),
    /// Preload the queue's next track for gapless playback (None clears it).
    SetNext { track: Option<Track> },
    /// Preload an actor-resolved cached file for a remote successor.
    SetNextCached { track: Track, cached_path: PathBuf },
    /// Update the online quality tier used when a remote track is resolved
    /// directly by the backend (kept in sync by `online_set_quality`).
    SetOnlineQuality { quality: OnlineQualityTier },
    /// Update the effective library roots (CLI paths / restored snapshot).
    /// Implementations refresh their index without touching the playback queue.
    SetLibraryRoots { roots: Vec<PathBuf> },
    /// Enable/disable the spectrum pump. The actor sends true only while at
    /// least one role=ui client is attached and playback is playing; a
    /// backend must not tap or analyse audio while this is false.
    SetSpectrumActive(bool),
    Shutdown,
}

/// Asynchronous events the playback engine reports back to the actor.
/// Not Eq: the spectrum payload carries f32 band levels.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendEvent {
    /// Audible position update; the actor clamps it to the track duration,
    /// marks the snapshot dirty and broadcasts a Status event.
    Position { position_ms: u64 },
    /// A track became audible on the output timeline. Resets the actor's
    /// consecutive-failure counter.
    Started { path: PathBuf },
    /// Natural end of the current track. The actor calls
    /// Queue::advance_natural and starts the next track (or stops).
    Ended,
    /// Audio/decoder failure; surfaced as a Notice. `track_error` is true
    /// for track-level failures (open/decode/seek) that may be skipped, and
    /// false for output device failures which must never advance the queue.
    /// `path` identifies the failing track when known (None for device
    /// errors); errors for a preloaded successor do not match the current
    /// track and therefore do not interrupt it.
    Error {
        message: String,
        track_error: bool,
        path: Option<PathBuf>,
    },
    /// Output device changed; surfaced as an informational Notice.
    DeviceChanged { name: String },
    /// Non-fatal engine warning; surfaced as a Warning Notice.
    Warning { message: String },
    /// Background library scan/cache refresh finished. Never affects the
    /// playback queue; the actor queries SessionBackend::library_snapshot /
    /// library_scanning / library_errors and broadcasts `library_updated`.
    /// Scan errors are also surfaced as a Notice.
    LibraryUpdated { tracks: usize, errors: usize },
    /// Engine underrun / buffering state changed. The actor mirrors it into
    /// StatusSnapshot.buffering and broadcasts a status event on change.
    Buffering { buffering: bool },
    /// One spectrum frame (bands normalised to 0.0..=1.0, low frequency
    /// first). The actor forwards it to role=ui clients only.
    Spectrum { bands: Vec<f32> },
}

/// Handle given to the backend (and to tests or the signal thread) to inject
/// BackendEvents into the session actor. Cloning is cheap; send returns false
/// once the session has stopped.
#[derive(Clone)]
pub struct BackendEventTx {
    pub(crate) tx: Sender<ActorMsg>,
}

impl BackendEventTx {
    pub(crate) fn new(tx: Sender<ActorMsg>) -> Self {
        Self { tx }
    }

    pub fn send(&self, event: BackendEvent) -> bool {
        self.tx.send(ActorMsg::Backend(event)).is_ok()
    }
}

/// Seam between the session actor and the audio/library implementation.
/// Every method has a safe default so a test or placeholder backend only has
/// to override what it needs.
pub trait SessionBackend: Send + Sync {
    /// Resolve CLI/UI paths into tracks (files, directories, playlists).
    /// The default placeholder implementation handles existing regular files
    /// and rejects directories until the library scanner is integrated.
    fn resolve_tracks(&self, paths: &[PathBuf]) -> Result<Vec<Track>, String>;

    /// Metadata for a path (used when restoring snapshots, reading playlists
    /// and probing session lists). Default: Track::new(path).
    fn track_for_path(&self, path: &Path) -> Track {
        Track::new(path)
    }

    /// Known duration in milliseconds (None when unknown). Default uses the
    /// duration already stored on the Track.
    fn duration_ms(&self, track: &Track) -> Option<u64> {
        if track.duration_ms > 0 {
            Some(track.duration_ms)
        } else {
            None
        }
    }

    /// Whether the file still exists (snapshot restore pruning, playlist
    /// checks). Default checks the filesystem.
    fn exists(&self, path: &Path) -> bool {
        path.is_file()
    }

    /// Library contents for browsing / playlist save --from-library.
    /// Default: roots with no tracks (no scanning).
    fn library_snapshot(&self, roots: &[PathBuf]) -> LibrarySnapshot {
        LibrarySnapshot::new(roots.to_vec(), Vec::new())
    }

    /// Whether a background library scan is currently running. Default: false.
    fn library_scanning(&self) -> bool {
        false
    }

    /// Number of files flagged with errors by the last completed scan.
    /// Default: 0.
    fn library_errors(&self) -> usize {
        0
    }

    /// Fire-and-forget control command for the audio engine.
    fn command(&self, command: BackendCommand) {
        let _ = command;
    }

    /// Called once when the session event loop starts. Store the tx and send
    /// BackendEvents from the engine thread.
    fn start(&self, events: BackendEventTx) {
        let _ = events;
    }

    /// Called when the session ends (after the final Shutdown command).
    fn shutdown(&self) {}
}

/// Turn a possibly relative path into an absolute one without resolving
/// symlinks (keeps snapshot paths stable and matches what the user passed).
pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Default backend until T3 (audio) and T5 (library index) are integrated.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlaceholderBackend;

impl SessionBackend for PlaceholderBackend {
    fn resolve_tracks(&self, paths: &[PathBuf]) -> Result<Vec<Track>, String> {
        let mut out = Vec::new();
        for raw in paths {
            let path = absolutize(raw);
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => out.push(Track::new(path)),
                Ok(meta) if meta.is_dir() => {
                    return Err(format!(
                        "directory scanning is not available until the library backend is integrated: {}",
                        path.display()
                    ))
                }
                Ok(_) => {
                    return Err(format!(
                        "path is neither a regular file nor a directory: {}",
                        path.display()
                    ))
                }
                Err(e) => return Err(format!("cannot access {}: {e}", path.display())),
            }
        }
        Ok(out)
    }
}
