//! Real session backend: AudioEngine + cached/scanned library index.
//!
//! The daemon actor owns queue/state decisions; this module connects it to the
//! real CoreAudio engine (injectable virtual output for tests/smoke) and to
//! the library scanner/index cache (T3/T5 integration).
//!
//! Notes:
//! - The library snapshot is kept behind its own lock and never touches the
//!   playback queue. Background rescans only replace the browsing library.
//! - Gapless: the actor sends SetNext { track }; when the engine reports
//!   Ended for the current track it transitions to the preloaded successor by
//!   itself. The actor then confirms the queue advance with a Load for the
//!   same path at position 0 — the backend recognises that confirmation and
//!   does not reload the already-playing successor.
//! - Positions are bridged from the engine's atomic bool position_ms() at a
//!   modest cadence (the engine has no Position event).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{
    AudioEngine, AudioErrorKind, AudioEvent, NextTrack, PlaybackState as EnginePlaybackState,
    TrackGain, VirtualOutputConfig,
};
use crate::config::{Config, Paths};
use crate::core::library::{
    discover_audio_files, find_loose_cover, folder_of, load_cached_snapshot, read_track_metadata,
    resolve_default_root, scan_and_cache, sort_tracks, ScanSettings,
};
use crate::core::playlist;
use crate::core::{CoverProbeStats, LibrarySnapshot, Track};
use crate::core::track_source::{is_remote_path, netease_song_id};
use crate::daemon::backend::{
    absolutize, BackendCommand, BackendEvent, BackendEventTx, SessionBackend,
};
use crate::daemon::online::{
    default_home_for_paths, lookup_cached_audio_in, online_paths_from_config,
    online_settings_from_config, track_for_remote_uri,
};
use crate::daemon::spectrum::{Analyzer, SpectrumSettings};
use crate::online::cache::CacheLayout;
use crate::online::Quality as OnlineQualityTier;

/// Environment switch used by the process smoke test (and useful for headless
/// debugging): YMP_AUDIO_VIRTUAL=1 replaces CoreAudio with the virtual sink
/// and drives it with a background pump thread.
pub const VIRTUAL_AUDIO_ENV: &str = "YMP_AUDIO_VIRTUAL";

const POSITION_POLL_INTERVAL: Duration = Duration::from_millis(80);
const EVENT_WAIT: Duration = Duration::from_millis(20);
/// Sleep between checks while the spectrum pump is idle (no UI attached
/// or not playing): no tapping and no FFT happen in that state.
const SPECTRUM_IDLE_WAIT: Duration = Duration::from_millis(50);

struct LibraryState {
    generation: u64,
    snapshot: LibrarySnapshot,
    scanning: bool,
    errors: usize,
}

struct BridgeState {
    /// Path we last handed to the engine as the gapless successor.
    next_requested: Option<PathBuf>,
    /// Successor the engine has already transitioned into; the actor's next
    /// Load for this path is a confirmation, not a reload request.
    seamless_target: Option<PathBuf>,
    /// While Some(id), suppress position reports until the engine allocates a
    /// different track id (avoids stale positions right after a Load).
    loading_from_track_id: Option<u64>,
    last_position_ms: u64,
    /// Path whose mid-stream failure already produced an Error; the matching
    /// segment-close Ended event must not reach the actor as a natural end.
    suppress_ended_for: Option<PathBuf>,
}

impl BridgeState {
    fn new() -> Self {
        Self {
            next_requested: None,
            seamless_target: None,
            loading_from_track_id: None,
            last_position_ms: u64::MAX,
            suppress_ended_for: None,
        }
    }
}

pub struct RealSessionBackend {
    engine: Arc<AudioEngine>,
    paths: Paths,
    session: String,
    settings: ScanSettings,
    gapless: bool,
    default_root: PathBuf,
    roots: Arc<RwLock<Vec<PathBuf>>>,
    library: Arc<RwLock<LibraryState>>,
    extra_tracks: Arc<RwLock<HashMap<PathBuf, Track>>>,
    scan_needed: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    events: Arc<Mutex<Option<BackendEventTx>>>,
    playback: Arc<Mutex<BridgeState>>,
    bridge: Mutex<Option<JoinHandle<()>>>,
    pump: Mutex<Option<JoinHandle<()>>>,
    spectrum: Mutex<Option<JoinHandle<()>>>,
    spectrum_settings: SpectrumSettings,
    spectrum_active: Arc<AtomicBool>,
    spectrum_frames: Arc<AtomicU64>,
    /// Resolved online cache directory (online provider integration).
    online_cache_dir: PathBuf,
    online_cache: CacheLayout,
    /// Current online quality tier (kept in sync with `online_set_quality`).
    online_quality: RwLock<OnlineQualityTier>,
    /// Maps local cached files back to their remote URI so engine errors for a
    /// remote track are reported with the track's real (remote) path.
    playback_aliases: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
}

impl RealSessionBackend {
    /// Build the backend for the real daemon. Uses cpal/CoreAudio unless the
    /// YMP_AUDIO_VIRTUAL=1 smoke/debug switch is set.
    pub fn from_config(
        config: Config,
        paths: Paths,
        session: impl Into<String>,
        initial_roots: Vec<PathBuf>,
    ) -> Arc<Self> {
        let virtual_output = std::env::var(VIRTUAL_AUDIO_ENV)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if virtual_output {
            let (engine, sink) = AudioEngine::spawn_virtual(&config, VirtualOutputConfig::default());
            let backend = Self::with_engine(config, paths, session, initial_roots, engine);
            let weak = Arc::downgrade(&backend.engine);
            let stop = backend.stop.clone();
            let handle = thread::Builder::new()
                .name("ymp-virtual-pump".to_string())
                .spawn(move || virtual_pump(weak, sink, stop))
                .ok();
            *backend.pump.lock().unwrap() = handle;
            backend
        } else {
            let engine = AudioEngine::spawn(&config);
            Self::with_engine(config, paths, session, initial_roots, engine)
        }
    }

    /// Build with an injected engine (virtual output in tests). The cached
    /// library snapshot is loaded immediately so queries work before start().
    pub fn with_engine(
        config: Config,
        paths: Paths,
        session: impl Into<String>,
        initial_roots: Vec<PathBuf>,
        engine: AudioEngine,
    ) -> Arc<Self> {
        let settings = ScanSettings::from_config(&config.library);
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let default_root = resolve_default_root(&config.library.default_dir, &cwd, home.as_deref());
        let roots = effective_roots_for(&default_root, &initial_roots);
        let snapshot = initial_snapshot(&settings, &paths, &roots);
        let gapless = config.playback.gapless;
        let online_home = default_home_for_paths(&paths);
        let online_paths = online_paths_from_config(&config, &paths, online_home.as_deref(), &cwd);
        let online_settings = online_settings_from_config(&config);
        let online_cache = CacheLayout::new(&online_paths.cache_dir);
        Arc::new(Self {
            engine: Arc::new(engine),
            paths,
            session: session.into(),
            settings,
            gapless,
            default_root,
            roots: Arc::new(RwLock::new(roots)),
            library: Arc::new(RwLock::new(LibraryState {
                generation: 1,
                snapshot,
                scanning: false,
                errors: 0,
            })),
            extra_tracks: Arc::new(RwLock::new(HashMap::new())),
            scan_needed: Arc::new(AtomicBool::new(true)),
            started: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            events: Arc::new(Mutex::new(None)),
            playback: Arc::new(Mutex::new(BridgeState::new())),
            bridge: Mutex::new(None),
            pump: Mutex::new(None),
            spectrum: Mutex::new(None),
            spectrum_settings: SpectrumSettings::from_config(&config.graphics),
            spectrum_active: Arc::new(AtomicBool::new(false)),
            spectrum_frames: Arc::new(AtomicU64::new(0)),
            online_cache_dir: online_paths.cache_dir,
            online_cache,
            online_quality: RwLock::new(online_settings.quality),
            playback_aliases: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Engine handle (diagnostics/tests: decoder_open_count, position_ms...).
    #[allow(dead_code)]
    pub fn engine(&self) -> Arc<AudioEngine> {
        self.engine.clone()
    }

    /// Number of spectrum frames analysed so far. Stays flat while no UI
    /// client is attached or playback is not playing (diagnostics/tests).
    #[allow(dead_code)]
    pub fn spectrum_frames(&self) -> u64 {
        self.spectrum_frames.load(Ordering::Relaxed)
    }

    /// Snapshot currently held by the backend (before any roots filtering).
    pub fn library_snapshot_now(&self) -> LibrarySnapshot {
        self.library
            .read()
            .map(|s| s.snapshot.clone())
            .unwrap_or_else(|e| e.into_inner().snapshot.clone())
    }

    /// Effective roots currently tracked for browsing/scans.
    pub fn current_roots(&self) -> Vec<PathBuf> {
        self.roots
            .read()
            .map(|r| r.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn effective_roots(&self, roots: &[PathBuf]) -> Vec<PathBuf> {
        effective_roots_for(&self.default_root, roots)
    }

    fn emit(&self, event: BackendEvent) {
        if let Ok(guard) = self.events.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(event);
            }
        }
    }

    fn maybe_spawn_scan(&self) {
        if self.started.load(Ordering::Acquire) && self.scan_needed.swap(false, Ordering::SeqCst) {
            self.spawn_scan();
        }
    }

    fn spawn_scan(&self) {
        let roots = self.current_roots();
        let settings = self.settings.clone();
        let cache_path = self.paths.index_cache();
        let use_cache = settings.index_cache;
        let state = self.library.clone();
        let events = self.events.clone();
        let stop = self.stop.clone();
        let generation = {
            let mut st = match state.write() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            st.generation = st.generation.wrapping_add(1);
            st.scanning = true;
            st.generation
        };
        if use_cache {
            if let Some(parent) = cache_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let _ = thread::Builder::new()
            .name("ymp-library-scan".to_string())
            .spawn(move || {
                let cache_arg = if use_cache {
                    Some(cache_path.as_path())
                } else {
                    None
                };
                let outcome = scan_and_cache(&roots, &settings, cache_arg, None);
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let tracks = outcome.snapshot.len();
                let errors = outcome.stats.errors;
                let updated = {
                    let mut st = match state.write() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    if st.generation != generation {
                        false
                    } else {
                        st.snapshot = outcome.snapshot;
                        st.errors = errors;
                        st.scanning = false;
                        true
                    }
                };
                if !updated {
                    return;
                }
                if let Ok(guard) = events.lock() {
                    if let Some(tx) = guard.as_ref() {
                        let _ = tx.send(BackendEvent::LibraryUpdated { tracks, errors });
                    }
                }
            });
    }

    fn cmd_set_roots(&self, roots: Vec<PathBuf>) {
        let new_roots = self.effective_roots(&roots);
        let changed = match self.roots.read() {
            Ok(cur) => *cur != new_roots,
            Err(e) => *e.into_inner() != new_roots,
        };
        if !changed {
            return;
        }
        match self.roots.write() {
            Ok(mut cur) => *cur = new_roots.clone(),
            Err(e) => *e.into_inner() = new_roots.clone(),
        }
        let snapshot = initial_snapshot(&self.settings, &self.paths, &new_roots);
        {
            let mut st = match self.library.write() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            st.generation = st.generation.wrapping_add(1);
            st.snapshot = snapshot;
            st.errors = 0;
            st.scanning = false;
        }
        self.scan_needed.store(true, Ordering::SeqCst);
        self.maybe_spawn_scan();
    }

    fn online_quality(&self) -> OnlineQualityTier {
        match self.online_quality.read() {
            Ok(guard) => *guard,
            Err(poison) => *poison.into_inner(),
        }
    }

    fn set_online_quality(&self, quality: OnlineQualityTier) {
        match self.online_quality.write() {
            Ok(mut guard) => *guard = quality,
            Err(poison) => *poison.into_inner() = quality,
        }
    }

    /// Register the cached-file -> remote-URI alias used to translate engine
    /// events (Started/Error) back to the queue's remote track path.
    fn register_alias(&self, cached_path: &Path, remote_path: &Path) {
        if let Ok(mut aliases) = self.playback_aliases.lock() {
            aliases.insert(cached_path.to_path_buf(), remote_path.to_path_buf());
        }
    }

    /// Map a track path to the file handed to the audio engine: local paths
    /// are unchanged; remote URIs resolve to the cached audio file (exact
    /// configured quality first, then the best cached fallback tier). Returns
    /// None when a remote track has no cached audio yet.
    fn resolve_playback_path(&self, track_path: &Path) -> Option<PathBuf> {
        if !is_remote_path(track_path) {
            return Some(track_path.to_path_buf());
        }
        let track_id = netease_song_id(track_path)?;
        let cached =
            lookup_cached_audio_in(&self.online_cache, track_id, self.online_quality())?;
        self.register_alias(&cached.path, track_path);
        Some(cached.path)
    }

    fn track_for_remote_path(&self, uri: &Path) -> Track {
        track_for_remote_uri(uri, &self.online_cache_dir)
    }

    fn cmd_load(&self, track: Track, position_ms: u64, autoplay: bool) {
        let Some(path) = self.resolve_playback_path(&track.path) else {
            // Remote track not cached yet: report a track-level error carrying
            // the remote URI. The actor keeps remote items on failure (never
            // auto-skips them) and pauses with a structured notice.
            self.emit(BackendEvent::Error {
                message: format!(
                    "online track has no cached audio yet: {}",
                    track.path.display()
                ),
                track_error: true,
                path: Some(track.path.clone()),
            });
            return;
        };
        self.cmd_load_resolved(path, position_ms, autoplay);
    }

    /// Load a remote track from the cache file already chosen by the actor.
    fn cmd_load_cached(
        &self,
        track: Track,
        cached_path: PathBuf,
        position_ms: u64,
        autoplay: bool,
    ) {
        self.register_alias(&cached_path, &track.path);
        self.cmd_load_resolved(cached_path, position_ms, autoplay);
    }

    fn cmd_load_resolved(&self, path: PathBuf, position_ms: u64, autoplay: bool) {
        let seamless = {
            let mut st = match self.playback.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let confirmed = st.seamless_target.as_deref() == Some(path.as_path())
                && position_ms == 0
                && autoplay;
            if confirmed {
                st.seamless_target = None;
                st.loading_from_track_id = None;
                st.last_position_ms = u64::MAX;
                true
            } else {
                st.seamless_target = None;
                st.next_requested = None;
                st.loading_from_track_id = Some(self.engine.track_id());
                st.last_position_ms = u64::MAX;
                false
            }
        };
        if !seamless {
            self.engine
                .load_with(path, position_ms, autoplay, TrackGain::Auto);
        }
    }

    fn cmd_set_next(&self, track: Option<Track>) {
        if !self.gapless {
            return;
        }
        // Remote tracks are preloaded only once their cached file exists;
        // otherwise the successor slot is cleared until the cache is ready.
        let path = track.and_then(|t| self.resolve_playback_path(&t.path));
        self.set_next_path(path);
    }

    /// Preload the actor-resolved cached file for a remote successor.
    fn cmd_set_next_cached(&self, track: Track, cached_path: PathBuf) {
        if !self.gapless {
            return;
        }
        self.register_alias(&cached_path, &track.path);
        self.set_next_path(Some(cached_path));
    }

    fn set_next_path(&self, path: Option<PathBuf>) {
        let mut st = match self.playback.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if st.next_requested == path {
            return;
        }
        st.next_requested = path.clone();
        drop(st);
        self.engine.set_next(path.map(NextTrack::new));
    }

    fn handle_command(&self, command: BackendCommand) {
        match command {
            BackendCommand::Load {
                track,
                position_ms,
                autoplay,
            } => self.cmd_load(track, position_ms, autoplay),
            BackendCommand::LoadCached {
                track,
                cached_path,
                position_ms,
                autoplay,
            } => self.cmd_load_cached(track, cached_path, position_ms, autoplay),
            BackendCommand::Play => self.engine.play(),
            BackendCommand::Pause => self.engine.pause(),
            BackendCommand::Stop => {
                {
                    let mut st = match self.playback.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    st.next_requested = None;
                    st.seamless_target = None;
                    st.loading_from_track_id = None;
                    st.suppress_ended_for = None;
                    st.last_position_ms = u64::MAX;
                }
                self.engine.stop();
            }
            BackendCommand::Seek { position_ms } => {
                self.engine.seek_ms(position_ms);
            }
            BackendCommand::SetVolume { volume, muted } => {
                self.engine.set_volume(volume);
                self.engine.set_muted(muted);
            }
            BackendCommand::SetEqualizer(equalizer) => {
                self.engine.set_equalizer(&equalizer);
            }
            BackendCommand::SetNext { track } => self.cmd_set_next(track),
            BackendCommand::SetNextCached {
                track,
                cached_path,
            } => self.cmd_set_next_cached(track, cached_path),
            BackendCommand::SetOnlineQuality { quality } => self.set_online_quality(quality),
            BackendCommand::SetLibraryRoots { roots } => self.cmd_set_roots(roots),
            BackendCommand::SetSpectrumActive(active) => {
                self.spectrum_active.store(active, Ordering::SeqCst);
            }
            BackendCommand::Shutdown => {
                self.stop.store(true, Ordering::SeqCst);
                self.engine.shutdown();
            }
        }
    }

    fn lookup_cached(&self, abs: &Path) -> Option<Track> {
        {
            let lib = match self.library.read() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if let Some(track) = lib.snapshot.find_by_path(abs) {
                return Some(track.clone());
            }
        }
        let extra = match self.extra_tracks.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        extra.get(abs).cloned()
    }

    fn read_metadata(&self, abs: &Path) -> Track {
        let folder = folder_of(abs);
        let loose = find_loose_cover(&folder, &self.settings);
        let mut stats = CoverProbeStats::default();
        read_track_metadata(abs, loose.as_deref(), &mut stats)
    }
}

fn virtual_pump(weak: Weak<AudioEngine>, sink: crate::audio::VirtualSink, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let Some(engine) = weak.upgrade() else {
            break;
        };
        let alive = engine.is_alive();
        drop(engine);
        if !alive {
            break;
        }
        let _ = sink.fill(480, None);
        thread::sleep(Duration::from_millis(2));
    }
}

fn effective_roots_for(default_root: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    if roots.is_empty() {
        return vec![absolutize(default_root)];
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in roots {
        let abs = absolutize(raw);
        if !out.contains(&abs) {
            out.push(abs);
        }
    }
    out
}

fn roots_match(a: &[PathBuf], b: &[PathBuf]) -> bool {
    let mut a: Vec<&PathBuf> = a.iter().collect();
    let mut b: Vec<&PathBuf> = b.iter().collect();
    a.sort();
    b.sort();
    a == b
}

fn path_under_any(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path == root || path.starts_with(root))
}

fn restrict_snapshot(snapshot: LibrarySnapshot, roots: &[PathBuf]) -> LibrarySnapshot {
    if roots_match(&snapshot.roots, roots) {
        return LibrarySnapshot::new(roots.to_vec(), snapshot.tracks);
    }
    let tracks = snapshot
        .tracks
        .into_iter()
        .filter(|track| path_under_any(&track.path, roots))
        .collect();
    LibrarySnapshot::new(roots.to_vec(), tracks)
}

fn initial_snapshot(settings: &ScanSettings, paths: &Paths, roots: &[PathBuf]) -> LibrarySnapshot {
    if settings.index_cache {
        if let Some(cached) = load_cached_snapshot(&paths.index_cache()) {
            return restrict_snapshot(cached, roots);
        }
    }
    LibrarySnapshot::new(roots.to_vec(), Vec::new())
}

fn is_playlist_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("m3u") || ext.eq_ignore_ascii_case("m3u8"))
        .unwrap_or(false)
}

fn error_kind_str(kind: AudioErrorKind) -> &'static str {
    match kind {
        AudioErrorKind::Open => "open",
        AudioErrorKind::Decode => "decode",
        AudioErrorKind::Seek => "seek",
        AudioErrorKind::Output => "output",
    }
}

impl SessionBackend for RealSessionBackend {
    fn resolve_tracks(&self, paths: &[PathBuf]) -> Result<Vec<Track>, String> {
        let mut out: Vec<Track> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for raw in paths {
            if is_remote_path(raw) {
                let track = self.track_for_remote_path(raw);
                if seen.insert(track.path.clone()) {
                    out.push(track);
                }
                continue;
            }
            let abs = absolutize(raw);
            let meta = std::fs::metadata(&abs).map_err(|e| {
                format!("cannot access {}: {e}", abs.display())
            })?;
            let mut tracks: Vec<Track> = Vec::new();
            if meta.is_dir() {
                let files = discover_audio_files(std::slice::from_ref(&abs), &self.settings);
                for file in files {
                    tracks.push(self.track_for_path(&file));
                }
                sort_tracks(&mut tracks, self.settings.sort, self.settings.sort_reverse);
            } else if meta.is_file() {
                if is_playlist_path(&abs) {
                    let loaded = playlist::load_playlist_file(&abs)
                        .map_err(|e| format!("cannot read playlist {}: {e}", abs.display()))?;
                    if !loaded.missing.is_empty() {
                        self.emit(BackendEvent::Warning {
                            message: format!(
                                "skipped {} missing file(s) from playlist {}",
                                loaded.missing.len(),
                                loaded.name
                            ),
                        });
                    }
                    for entry in &loaded.entries {
                        let mut track = self.track_for_path(&entry.path);
                        if track.duration_ms == 0 {
                            if let Some(duration) = entry.duration_ms {
                                track.duration_ms = duration;
                            }
                        }
                        tracks.push(track);
                    }
                } else if self.settings.is_audio(&abs) {
                    tracks.push(self.track_for_path(&abs));
                } else {
                    return Err(format!("not an audio file: {}", abs.display()));
                }
            } else {
                return Err(format!(
                    "path is neither a regular file nor a directory: {}",
                    abs.display()
                ));
            }
            for track in tracks {
                if seen.insert(track.path.clone()) {
                    out.push(track);
                }
            }
        }
        Ok(out)
    }

    fn track_for_path(&self, path: &Path) -> Track {
        if is_remote_path(path) {
            return self.track_for_remote_path(path);
        }
        let abs = absolutize(path);
        if let Some(track) = self.lookup_cached(&abs) {
            return track;
        }
        let track = self.read_metadata(&abs);
        if let Ok(mut extra) = self.extra_tracks.write() {
            extra.insert(abs, track.clone());
        }
        track
    }

    fn duration_ms(&self, track: &Track) -> Option<u64> {
        if track.duration_ms > 0 {
            return Some(track.duration_ms);
        }
        if is_remote_path(&track.path) {
            return None;
        }
        let abs = absolutize(&track.path);
        if let Some(found) = self.lookup_cached(&abs) {
            if found.duration_ms > 0 {
                return Some(found.duration_ms);
            }
        }
        None
    }

    fn exists(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn library_snapshot(&self, roots: &[PathBuf]) -> LibrarySnapshot {
        let effective = self.effective_roots(roots);
        let current = self.library_snapshot_now();
        if roots_match(&current.roots, &effective) {
            return LibrarySnapshot::new(effective, current.tracks);
        }
        let tracks = current
            .tracks
            .into_iter()
            .filter(|track| path_under_any(&track.path, &effective))
            .collect();
        LibrarySnapshot::new(effective, tracks)
    }

    fn library_scanning(&self) -> bool {
        match self.library.read() {
            Ok(g) => g.scanning,
            Err(e) => e.into_inner().scanning,
        }
    }

    fn library_errors(&self) -> usize {
        match self.library.read() {
            Ok(g) => g.errors,
            Err(e) => e.into_inner().errors,
        }
    }

    fn command(&self, command: BackendCommand) {
        self.handle_command(command);
    }

    fn start(&self, events: BackendEventTx) {
        if let Ok(mut guard) = self.events.lock() {
            *guard = Some(events);
        }
        if self.started.swap(true, Ordering::SeqCst) {
            self.maybe_spawn_scan();
            return;
        }
        let weak = Arc::downgrade(&self.engine);
        let events_arc = self.events.clone();
        let playback = self.playback.clone();
        let stop = self.stop.clone();
        let aliases = self.playback_aliases.clone();
        if let Ok(handle) = thread::Builder::new()
            .name(format!("ymp-backend-{}", self.session))
            .spawn(move || bridge_loop(weak, events_arc, playback, stop, aliases))
        {
            if let Ok(mut slot) = self.bridge.lock() {
                *slot = Some(handle);
            }
        }
        if self.spectrum_settings.enabled {
            let spectrum_weak = Arc::downgrade(&self.engine);
            let spectrum_events = self.events.clone();
            let spectrum_active = self.spectrum_active.clone();
            let spectrum_stop = self.stop.clone();
            let spectrum_settings = self.spectrum_settings;
            let spectrum_frames = self.spectrum_frames.clone();
            if let Ok(handle) = thread::Builder::new()
                .name(format!("ymp-spectrum-{}", self.session))
                .spawn(move || {
                    spectrum_loop(
                        spectrum_weak,
                        spectrum_events,
                        spectrum_active,
                        spectrum_stop,
                        spectrum_settings,
                        spectrum_frames,
                    )
                })
            {
                if let Ok(mut slot) = self.spectrum.lock() {
                    *slot = Some(handle);
                }
            }
        }
        self.maybe_spawn_scan();
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Invalidate any in-flight scan result.
        {
            let mut st = match self.library.write() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            st.generation = st.generation.wrapping_add(1);
            st.scanning = false;
        }
        self.engine.shutdown();
        if let Ok(mut slot) = self.bridge.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut slot) = self.pump.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut slot) = self.spectrum.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for RealSessionBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn send_event(events: &Arc<Mutex<Option<BackendEventTx>>>, event: BackendEvent) {
    if let Ok(guard) = events.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(event);
        }
    }
}

fn bridge_loop(
    weak: Weak<AudioEngine>,
    events: Arc<Mutex<Option<BackendEventTx>>>,
    playback: Arc<Mutex<BridgeState>>,
    stop: Arc<AtomicBool>,
    aliases: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
) {
    let Some(first) = weak.upgrade() else {
        return;
    };
    let rx = first.events();
    drop(first);
    let mut last_poll = Instant::now() - POSITION_POLL_INTERVAL;
    let mut pending: Vec<AudioEvent> = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(engine) = weak.upgrade() else {
            break;
        };
        if let Some(ev) = rx.recv_timeout(EVENT_WAIT) {
            pending.push(ev);
        }
        for _ in 0..256 {
            match rx.try_recv() {
                Some(ev) => pending.push(ev),
                None => break,
            }
        }
        let alive = engine.is_alive();
        for ev in pending.drain(..) {
            handle_audio_event(ev, &events, &playback, &aliases);
        }
        if last_poll.elapsed() >= POSITION_POLL_INTERVAL {
            last_poll = Instant::now();
            poll_position(&engine, &events, &playback);
        }
        drop(engine);
        if !alive {
            break;
        }
    }
}

/// Translate a cached-file path back to its remote URI when the engine path
/// came from a remote track resolution (no-op for local files).
fn alias_path(
    aliases: &Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
    path: &Path,
) -> PathBuf {
    aliases
        .lock()
        .ok()
        .and_then(|map| map.get(path).cloned())
        .unwrap_or_else(|| path.to_path_buf())
}

fn handle_audio_event(
    event: AudioEvent,
    events: &Arc<Mutex<Option<BackendEventTx>>>,
    playback: &Arc<Mutex<BridgeState>>,
    aliases: &Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
) {
    match event {
        AudioEvent::Started { path, .. } => {
            let reported = alias_path(aliases, &path);
            let mut st = match playback.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if st.seamless_target.as_deref() != Some(path.as_path()) {
                st.seamless_target = None;
            }
            if st.suppress_ended_for.as_deref() == Some(path.as_path()) {
                st.suppress_ended_for = None;
            }
            st.loading_from_track_id = None;
            st.last_position_ms = u64::MAX;
            drop(st);
            send_event(events, BackendEvent::Started { path: reported });
        }
        AudioEvent::Ended { path, .. } => {
            let mut st = match playback.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if st.suppress_ended_for.take().as_deref() == Some(path.as_path()) {
                // Segment close of a track that already failed mid-stream:
                // the actor advanced on the error, so never report a second
                // natural end for the same path.
                st.last_position_ms = u64::MAX;
                return;
            }
            if let Some(next) = st.next_requested.take() {
                st.seamless_target = Some(next);
            }
            st.last_position_ms = u64::MAX;
            drop(st);
            send_event(events, BackendEvent::Ended);
        }
        AudioEvent::Seeked { actual_ms, .. } => {
            let mut st = match playback.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            st.last_position_ms = actual_ms;
            drop(st);
            send_event(events, BackendEvent::Position { position_ms: actual_ms });
        }
        AudioEvent::PlaybackStateChanged(_) => {}
        AudioEvent::Buffering(buffering) => {
            send_event(events, BackendEvent::Buffering { buffering });
        }
        AudioEvent::DeviceChanged {
            backend,
            device,
            sample_rate,
            channels,
        } => {
            send_event(
                events,
                BackendEvent::DeviceChanged {
                    name: format!("{device} ({sample_rate} Hz, {channels} ch, {backend})"),
                },
            );
        }
        AudioEvent::Warning(message) => {
            send_event(events, BackendEvent::Warning { message });
        }
        AudioEvent::Error {
            path, kind, message, ..
        } => {
            let formatted = match &path {
                Some(p) => format!(
                    "playback error ({}): {}: {message}",
                    error_kind_str(kind),
                    p.display()
                ),
                None => format!("audio error ({}): {message}", error_kind_str(kind)),
            };
            // Output-device failures are retried by the engine and must never
            // make the actor skip the current track.
            let track_error = kind != AudioErrorKind::Output;
            if track_error {
                if let Some(failed) = path.as_deref() {
                    let mut st = match playback.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    // A preloaded successor that failed to open is not a
                    // gapless transition the engine already made.
                    if st.next_requested.as_deref() == Some(failed) {
                        st.next_requested = None;
                    }
                    if st.seamless_target.as_deref() == Some(failed) {
                        st.seamless_target = None;
                    }
                    // Mid-stream decode failures are followed by a segment
                    // close (Ended) for the same path; suppress that one.
                    st.suppress_ended_for = Some(failed.to_path_buf());
                    st.last_position_ms = u64::MAX;
                }
            }
            send_event(
                events,
                BackendEvent::Error {
                    message: formatted,
                    track_error,
                    path: path.map(|p| alias_path(aliases, &p)),
                },
            );
        }
    }
}

fn poll_position(
    engine: &AudioEngine,
    events: &Arc<Mutex<Option<BackendEventTx>>>,
    playback: &Arc<Mutex<BridgeState>>,
) {
    let mut st = match playback.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if let Some(old_id) = st.loading_from_track_id {
        if engine.track_id() == old_id {
            return;
        }
        st.loading_from_track_id = None;
    }
    let state = engine.state();
    if state.state == EnginePlaybackState::Stopped {
        return;
    }
    let pos = state.position_ms;
    if pos == st.last_position_ms {
        return;
    }
    st.last_position_ms = pos;
    drop(st);
    send_event(events, BackendEvent::Position { position_ms: pos });
}

/// Spectrum pump: taps the engine and emits one BackendEvent::Spectrum per
/// frame while the actor has the pump enabled (UI attached + playing).
/// When disabled or not playing it only sleeps: no tap, no FFT.
fn spectrum_loop(
    weak: Weak<AudioEngine>,
    events: Arc<Mutex<Option<BackendEventTx>>>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    settings: SpectrumSettings,
    frames: Arc<AtomicU64>,
) {
    let mut analyzer = Analyzer::new(settings);
    let interval = settings.frame_interval();
    let mut samples: Vec<f32> = Vec::new();
    let mut next_frame = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(engine) = weak.upgrade() else {
            break;
        };
        let alive = engine.is_alive();
        if !alive || !active.load(Ordering::Acquire) || !engine.is_playing() {
            drop(engine);
            if !alive {
                break;
            }
            thread::sleep(SPECTRUM_IDLE_WAIT);
            next_frame = Instant::now();
            continue;
        }
        let now = Instant::now();
        if now < next_frame {
            let wait = next_frame - now;
            drop(engine);
            thread::sleep(wait);
            continue;
        }
        next_frame = now + interval;
        samples.clear();
        engine.tap(&mut samples);
        let rate = engine.output_rate() as f32;
        drop(engine);
        if samples.is_empty() {
            continue;
        }
        frames.fetch_add(1, Ordering::Relaxed);
        let bands = analyzer.update(&samples, rate).to_vec();
        send_event(&events, BackendEvent::Spectrum { bands });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;
    use std::fs;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use crate::audio::{AudioEngine, VirtualOutputConfig, VirtualSink};
    use crate::core::mode::{Preset, Repeat};
    use crate::daemon::client::SessionClient;
    use crate::daemon::protocol::{
        self as proto, MuteSpec, PlaylistAction, QueueAction, RpcCommand, RpcResult, SeekSpec,
        VolumeSpec,
    };
    use crate::daemon::server::{ServerOptions, SessionServer};
    use crate::daemon::SessionBackend;

    fn write_wav(path: &Path, rate: u32, secs: f64, freq: f64) {
        let frames = (rate as f64 * secs).round() as usize;
        let mut samples: Vec<i16> = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / rate as f64;
            let s = (2.0 * PI * freq * t).sin() * 0.3;
            let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            samples.push(v);
            samples.push(v);
        }
        let data_len = (samples.len() * 2) as u32;
        let mut buf = Vec::with_capacity(44 + samples.len() * 2);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_len).to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&(rate * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        fs::write(path, buf).unwrap();
    }

    fn virtual_cfg() -> VirtualOutputConfig {
        VirtualOutputConfig {
            default_rate: 48_000,
            supported_rate_range: Some((8_000, 96_000)),
            ..VirtualOutputConfig::default()
        }
    }

    fn base_config(gapless: bool) -> Config {
        let mut cfg = Config::default();
        cfg.playback.gapless = gapless;
        cfg.playback.preload = true;
        cfg.session.idle_exit_secs = 0;
        cfg.session.autosave_secs = 10;
        cfg.library.metadata_threads = 1;
        cfg
    }

    fn make_backend(
        cfg: &Config,
        paths: &Paths,
        roots: Vec<PathBuf>,
    ) -> (Arc<RealSessionBackend>, VirtualSink) {
        let (engine, sink) = AudioEngine::spawn_virtual(cfg, virtual_cfg());
        let backend = RealSessionBackend::with_engine(
            cfg.clone(),
            paths.clone(),
            "test",
            roots,
            engine,
        );
        (backend, sink)
    }

    fn start_server(
        cfg: &Config,
        paths: &Paths,
        backend: Arc<RealSessionBackend>,
        session: &str,
        roots: Vec<PathBuf>,
    ) -> SessionServer {
        let backend_dyn: Arc<dyn SessionBackend> = backend;
        SessionServer::start(
            ServerOptions::new(paths.clone(), session, cfg.clone())
                .with_backend(backend_dyn)
                .with_restore(false)
                .with_library_roots(roots),
        )
        .unwrap()
    }

    fn ctl(paths: &Paths, session: &str) -> SessionClient {
        SessionClient::connect_ctl(paths, session).unwrap()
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
            thread::sleep(Duration::from_millis(10));
        }
    }

    struct Pump {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl Pump {
        fn start(sink: &VirtualSink, sleep_ms: u64) -> Self {
            let sink = sink.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = stop.clone();
            let handle = thread::spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    let _ = sink.fill(480, None);
                    thread::sleep(Duration::from_millis(sleep_ms));
                }
            });
            Self {
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for Pump {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn set_equalizer_rpc_reaches_real_backend_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let cfg = base_config(false);
        let (backend, _sink) = make_backend(&cfg, &paths, Vec::new());
        let engine = backend.engine();
        let mut server = start_server(&cfg, &paths, backend.clone(), "eq", Vec::new());
        let mut client = ctl(&paths, "eq");

        let dto = proto::EqualizerDto {
            enabled: true,
            preset: "bass".into(),
            preamp_db: -2.0,
            bands_db: [5.0, 5.0, 4.0, 2.5, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        };
        let applied = client.set_equalizer(&dto).unwrap();
        assert_eq!(applied, dto);
        assert!(engine.is_alive(), "set_equalizer must keep the engine running");

        let bad = proto::EqualizerDto {
            preset: "nope".into(),
            ..dto.clone()
        };
        match client.set_equalizer(&bad) {
            Err(crate::daemon::ClientError::Rpc(err)) => {
                assert_eq!(err.code, proto::ErrorCode::InvalidArgument);
            }
            other => panic!("expected invalid_argument, got {other:?}"),
        }
        assert!(engine.is_alive());

        drop(client);
        server.stop();
    }

    #[test]
    fn resolve_tracks_files_dirs_playlists_dedupe_and_nonrecursive() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(music.join("sub")).unwrap();
        let a = music.join("a.wav");
        let b = music.join("b.wav");
        let c = music.join("sub").join("c.wav");
        write_wav(&a, 44_100, 0.1, 440.0);
        write_wav(&b, 44_100, 0.1, 550.0);
        write_wav(&c, 44_100, 0.1, 660.0);
        let notes = music.join("notes.txt");
        fs::write(&notes, b"not audio").unwrap();
        let m3u = music.join("mix.m3u8");
        fs::write(
            &m3u,
            "#EXTM3U\n#EXTINF:0,Missing\nmissing.wav\na.wav\n#EXTINF:1,Sea\nsub/c.wav\n",
        )
        .unwrap();

        let cfg = base_config(true);
        let (backend, _sink) = make_backend(&cfg, &paths, vec![music.clone()]);

        let all = backend.resolve_tracks(std::slice::from_ref(&music)).unwrap();
        assert_eq!(all.len(), 3, "recursive directory should yield 3 tracks");
        let set: HashSet<PathBuf> = all.iter().map(|t| t.path.clone()).collect();
        assert!(set.contains(&a) && set.contains(&b) && set.contains(&c));

        let single = backend.resolve_tracks(std::slice::from_ref(&a)).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].path, a);

        let playlist_tracks = backend.resolve_tracks(std::slice::from_ref(&m3u)).unwrap();
        assert_eq!(
            playlist_tracks
                .iter()
                .map(|t| t.path.clone())
                .collect::<Vec<_>>(),
            vec![a.clone(), c.clone()],
            "playlist keeps order and skips missing files"
        );

        let merged = backend
            .resolve_tracks(&[music.clone(), b.clone(), a.clone()])
            .unwrap();
        assert_eq!(merged.len(), 3, "multiple paths merge and de-duplicate");

        assert!(backend.resolve_tracks(std::slice::from_ref(&notes)).is_err());
        assert!(backend
            .resolve_tracks(&[music.join("nope.wav")])
            .is_err());

        let meta = backend.track_for_path(&a);
        assert_eq!(meta.path, a);
        assert!(!meta.title.is_empty());

        let mut cfg2 = base_config(true);
        cfg2.library.recursive = false;
        let (backend2, _sink2) = make_backend(&cfg2, &paths, vec![music.clone()]);
        let top = backend2.resolve_tracks(&[music.clone()]).unwrap();
        assert_eq!(top.len(), 2, "non-recursive scan only sees direct children");
        assert!(top
            .iter()
            .all(|t| t.path.parent() == Some(music.as_path())));

        backend.shutdown();
        backend2.shutdown();
    }

    #[test]
    fn library_scan_cache_and_set_roots_do_not_touch_playback_queue() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(music.join("sub")).unwrap();
        let a = music.join("a.wav");
        let b = music.join("b.wav");
        let c = music.join("sub").join("c.wav");
        write_wav(&a, 44_100, 0.2, 440.0);
        write_wav(&b, 44_100, 0.2, 550.0);
        write_wav(&c, 44_100, 0.2, 660.0);

        let cfg = base_config(false);
        let (backend, _sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "lib",
            vec![music.clone()],
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                backend.library_snapshot_now().len() == 3
            }),
            "background scan did not populate the snapshot: {}",
            backend.library_snapshot_now().len()
        );

        let cache = paths.index_cache();
        assert!(
            cache.exists(),
            "index cache should be written at {}",
            cache.display()
        );
        let cached = crate::core::load_cached_snapshot(&cache).expect("cache snapshot");
        assert_eq!(cached.len(), 3);

        // A second backend gets the cached snapshot immediately, before any scan.
        let (backend2, _sink2) = make_backend(&cfg, &paths, vec![music.clone()]);
        let immediate = backend2.library_snapshot(&[music.clone()]);
        assert_eq!(immediate.len(), 3, "cached snapshot must load immediately");

        let mut client = ctl(&paths, "lib");
        client
            .request(RpcCommand::Play {
                paths: vec![a.to_string_lossy().into_owned()],
                autoplay: true,
            })
            .unwrap();
        let status = client.status().unwrap();
        assert_eq!(status.state, proto::PlaybackState::Playing);
        assert_eq!(status.track.as_ref().unwrap().path, a.to_string_lossy());
        assert_eq!(status.queue_len, 1);

        // Changing library roots rescans/updates the library only; the queue
        // and current track stay untouched.
        let dir2 = dir.path().join("music2");
        fs::create_dir_all(&dir2).unwrap();
        let d = dir2.join("d.wav");
        write_wav(&d, 44_100, 0.2, 770.0);
        client
            .request(RpcCommand::SetLibraryRoots {
                paths: vec![dir2.to_string_lossy().into_owned()],
            })
            .unwrap();
        assert!(
            wait_until(Duration::from_secs(5), || {
                backend.library_snapshot(&[dir2.clone()]).len() == 1
            }),
            "rescan of new roots did not finish"
        );
        let status2 = client.status().unwrap();
        assert_eq!(status2.queue_len, 1);
        assert_eq!(status2.queue_pos, Some(0));
        assert_eq!(status2.track.as_ref().unwrap().path, a.to_string_lossy());
        assert_eq!(status2.state, proto::PlaybackState::Playing);

        drop(client);
        server.stop();
        backend2.shutdown();
    }

    #[test]
    fn server_controls_roundtrip_with_real_backend() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let a = music.join("a.wav");
        let b = music.join("b.wav");
        let c = music.join("c.wav");
        let d = music.join("d.wav");
        for (path, freq) in [(&a, 440.0), (&b, 550.0), (&c, 660.0), (&d, 770.0)] {
            write_wav(path, 44_100, 1.0, freq);
        }

        let cfg = base_config(true);
        let (backend, _sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "ctl",
            vec![music.clone()],
        );
        let mut client = ctl(&paths, "ctl");
        let str_paths = |paths: &[PathBuf]| -> Vec<String> {
            paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        };

        // play / pause / toggle / seek
        client
            .request(RpcCommand::Play {
                paths: str_paths(&[a.clone(), b.clone()]),
                autoplay: true,
            })
            .unwrap();
        let status = client.status().unwrap();
        assert_eq!(status.state, proto::PlaybackState::Playing);
        assert_eq!(status.queue_len, 2);
        assert_eq!(status.queue_pos, Some(0));
        assert_eq!(status.track.as_ref().unwrap().path, a.to_string_lossy());

        client.request(RpcCommand::Pause).unwrap();
        assert_eq!(client.status().unwrap().state, proto::PlaybackState::Paused);
        client
            .request(RpcCommand::Seek {
                target: SeekSpec::absolute(700),
            })
            .unwrap();
        assert_eq!(client.status().unwrap().position_ms, 700);
        client
            .request(RpcCommand::Seek {
                target: SeekSpec::relative(-200),
            })
            .unwrap();
        assert_eq!(client.status().unwrap().position_ms, 500);
        client.request(RpcCommand::Toggle).unwrap();
        assert_eq!(client.status().unwrap().state, proto::PlaybackState::Playing);
        client.request(RpcCommand::Stop).unwrap();
        assert_eq!(client.status().unwrap().state, proto::PlaybackState::Stopped);
        assert_eq!(client.status().unwrap().position_ms, 0);

        // volume / mute / mode / repeat
        client
            .request(RpcCommand::Volume {
                value: VolumeSpec::set(55),
            })
            .unwrap();
        assert_eq!(client.status().unwrap().volume, 55);
        client
            .request(RpcCommand::Volume {
                value: VolumeSpec::adjust(5),
            })
            .unwrap();
        assert_eq!(client.status().unwrap().volume, 60);
        client
            .request(RpcCommand::Mute {
                state: MuteSpec::On,
            })
            .unwrap();
        assert!(client.status().unwrap().muted);
        client
            .request(RpcCommand::Mute {
                state: MuteSpec::Off,
            })
            .unwrap();
        assert!(!client.status().unwrap().muted);
        client
            .request(RpcCommand::Mode {
                preset: Preset::Shuffle,
            })
            .unwrap();
        let status = client.status().unwrap();
        assert_eq!(status.order, crate::core::PlaybackOrder::Shuffle);
        assert!(status.shuffle);
        client
            .request(RpcCommand::Repeat {
                repeat: Repeat::All,
            })
            .unwrap();
        assert_eq!(client.status().unwrap().repeat, Repeat::All);
        client
            .request(RpcCommand::Mode {
                preset: Preset::Seq,
            })
            .unwrap();
        client
            .request(RpcCommand::Repeat {
                repeat: Repeat::Off,
            })
            .unwrap();

        // queue edits
        client
            .request(RpcCommand::Queue {
                action: QueueAction::Add {
                    paths: str_paths(&[c.clone()]),
                },
            })
            .unwrap();
        let queue = client.queue_snapshot().unwrap();
        assert_eq!(queue.queue_len, 3);
        client
            .request(RpcCommand::Queue {
                action: QueueAction::Next {
                    paths: str_paths(&[d.clone()]),
                },
            })
            .unwrap();
        let queue = client.queue_snapshot().unwrap();
        assert_eq!(queue.queue_len, 4);
        client
            .request(RpcCommand::Queue {
                action: QueueAction::Move { from: 0, to: 2 },
            })
            .unwrap();
        assert_eq!(client.queue_snapshot().unwrap().queue_len, 4);
        client
            .request(RpcCommand::Queue {
                action: QueueAction::Remove { index: 1 },
            })
            .unwrap();
        let queue = client.queue_snapshot().unwrap();
        assert_eq!(queue.queue_len, 3);
        assert_eq!(queue.items.len(), 3);

        // playlists: save current queue, list, show, play, remove
        client
            .request(RpcCommand::Playlist {
                action: PlaylistAction::Save {
                    name: "mix".into(),
                    force: false,
                    from_library: false,
                },
            })
            .unwrap();
        assert!(paths.playlists_dir().join("mix.m3u8").exists());
        match client
            .request(RpcCommand::Playlist {
                action: PlaylistAction::List,
            })
            .unwrap()
        {
            RpcResult::PlaylistList { playlists } => {
                assert_eq!(playlists.len(), 1);
                assert_eq!(playlists[0].name, "mix");
                assert_eq!(playlists[0].entries, 3);
            }
            other => panic!("unexpected playlist list result: {other:?}"),
        }
        match client
            .request(RpcCommand::Playlist {
                action: PlaylistAction::Show { name: "mix".into() },
            })
            .unwrap()
        {
            RpcResult::PlaylistShow(detail) => {
                assert_eq!(detail.entries.len(), 3);
                assert_eq!(detail.missing, 0);
            }
            other => panic!("unexpected playlist show result: {other:?}"),
        }
        client
            .request(RpcCommand::Playlist {
                action: PlaylistAction::Play { name: "mix".into() },
            })
            .unwrap();
        let status = client.status().unwrap();
        assert_eq!(status.state, proto::PlaybackState::Playing);
        assert_eq!(status.queue_len, 3);
        client
            .request(RpcCommand::Playlist {
                action: PlaylistAction::Remove { name: "mix".into() },
            })
            .unwrap();
        assert!(!paths.playlists_dir().join("mix.m3u8").exists());

        // clear queue, then quit cleans up and stops the server
        client
            .request(RpcCommand::Queue {
                action: QueueAction::Clear,
            })
            .unwrap();
        assert_eq!(client.queue_snapshot().unwrap().queue_len, 0);
        let ack = client
            .request(RpcCommand::Quit { all: false })
            .unwrap();
        assert!(matches!(ack, RpcResult::Ack { .. }));
        assert!(wait_until(Duration::from_secs(4), || server.is_stopped()));
        drop(client);
        server.stop();
        assert!(!paths.session_socket("ctl").exists());
        assert!(!paths.session_lock("ctl").exists());
    }

    #[test]
    fn gapless_queue_advance_reuses_preloaded_next_track() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let a = music.join("a.wav");
        let b = music.join("b.wav");
        write_wav(&a, 44_100, 0.65, 440.0);
        write_wav(&b, 44_100, 0.5, 660.0);

        let cfg = base_config(true);
        let (backend, sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let engine = backend.engine();
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "gapless",
            vec![music.clone()],
        );
        let pump = Pump::start(&sink, 4);
        let mut client = ctl(&paths, "gapless");
        client
            .request(RpcCommand::Play {
                paths: vec![
                    a.to_string_lossy().into_owned(),
                    b.to_string_lossy().into_owned(),
                ],
                autoplay: true,
            })
            .unwrap();
        let first = client.status().unwrap();
        assert_eq!(first.state, proto::PlaybackState::Playing);
        assert_eq!(first.queue_pos, Some(0));
        assert_eq!(first.track.as_ref().unwrap().path, a.to_string_lossy());

        let mut saw_position = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut final_status = None;
        while Instant::now() < deadline {
            let status = client.status().unwrap();
            if status.position_ms > 0 {
                saw_position = true;
            }
            if status.queue_pos == Some(1) && status.state == proto::PlaybackState::Stopped {
                final_status = Some(status);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let status = final_status.expect("playback should advance to b and stop at queue end");
        assert_eq!(status.track.as_ref().unwrap().path, b.to_string_lossy());
        assert_eq!(status.queue_len, 2);
        assert!(saw_position, "the event bridge should publish position updates");
        assert_eq!(
            engine.decoder_open_count(),
            2,
            "gapless transition must not reload the preloaded next track"
        );

        drop(pump);
        drop(client);
        server.stop();
        backend.shutdown();
    }

    #[test]
    fn library_rpc_and_library_updated_events_with_real_backend() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let a = music.join("a.wav");
        let b = music.join("b.wav");
        write_wav(&a, 44_100, 0.25, 440.0);
        write_wav(&b, 44_100, 0.25, 550.0);
        let cover = music.join("cover.png");
        fs::write(&cover, b"fake cover bytes").unwrap();

        let cfg = base_config(false);
        let (backend, _sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "libreal",
            vec![music.clone()],
        );
        let mut ui = SessionClient::connect_ui(&paths, "libreal").unwrap();

        assert!(
            wait_until(Duration::from_secs(5), || {
                backend.library_snapshot_now().len() == 2 && !backend.library_scanning()
            }),
            "background scan did not finish: {} track(s), scanning={}",
            backend.library_snapshot_now().len(),
            backend.library_scanning()
        );

        let view = ui.library().unwrap();
        let music_str = music.to_string_lossy().into_owned();
        assert_eq!(view.session, "libreal");
        assert_eq!(view.roots, vec![music_str.clone()]);
        assert_eq!(view.tracks.len(), 2);
        assert!(!view.scanning);
        assert_eq!(view.errors, 0);
        for track in &view.tracks {
            assert!(track.path.starts_with(&music_str), "{}", track.path);
            assert!(!track.title.is_empty());
            assert!(track.artist.len() + track.album_artist.len() + track.album.len() > 0);
            assert!(track.duration_ms > 0);
            assert_eq!(track.cover_ref, crate::core::CoverRef::loose(cover.clone()));
        }
        // Required UI-facing fields are present in the wire JSON.
        let json = serde_json::to_value(&view).unwrap();
        for key in [
            "path",
            "title",
            "artist",
            "album_artist",
            "album",
            "disc_no",
            "track_no",
            "year",
            "duration_ms",
            "cover_ref",
        ] {
            assert!(
                json["tracks"][0].get(key).is_some(),
                "library track JSON missing {key}: {}",
                json["tracks"][0]
            );
        }
        assert_eq!(json["tracks"][0]["cover_ref"]["kind"], "loose");

        // Playing a track, then asking for the library, leaves playback and
        // the queue untouched (library is read-only and never rescans).
        let a_str = a.to_string_lossy().into_owned();
        ui.request(RpcCommand::Play {
            paths: vec![a_str.clone()],
            autoplay: true,
        })
        .unwrap();
        let before = ui.status().unwrap();
        assert_eq!(before.state, proto::PlaybackState::Playing);
        assert_eq!(before.queue_len, 1);
        assert_eq!(before.queue_pos, Some(0));
        assert_eq!(before.track.as_ref().unwrap().path, a_str);
        let view_again = ui.library().unwrap();
        assert_eq!(view_again.tracks.len(), 2);
        let after_library = ui.status().unwrap();
        assert_eq!(after_library.state, before.state);
        assert_eq!(after_library.track, before.track);
        assert_eq!(after_library.queue_len, 1);
        assert_eq!(after_library.queue_pos, Some(0));

        // SetLibraryRoots triggers a rescan and broadcasts library_updated
        // for both the root change and the scan completion.
        let dir2 = dir.path().join("music2");
        fs::create_dir_all(&dir2).unwrap();
        let c = dir2.join("c.wav");
        write_wav(&c, 44_100, 0.25, 660.0);
        let dir2_str = dir2.to_string_lossy().into_owned();
        ui.request(RpcCommand::SetLibraryRoots {
            paths: vec![dir2_str.clone()],
        })
        .unwrap();
        let mut seen_completion = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match ui.wait_for_library_update(Some(remaining)) {
                Ok(Some(update)) => {
                    // The initial scan's update may still be queued ahead of
                    // the root-change event; keep waiting for the new roots.
                    if update.roots != vec![dir2_str.clone()] {
                        continue;
                    }
                    if update.track_count == 1 && !update.scanning {
                        assert_eq!(update.errors, 0);
                        seen_completion = true;
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => panic!("waiting for library_updated failed: {e}"),
            }
        }
        assert!(
            seen_completion,
            "expected library_updated after the new-roots scan finished"
        );
        let view2 = ui.library().unwrap();
        assert_eq!(view2.roots, vec![dir2_str]);
        assert_eq!(view2.tracks.len(), 1);
        let c_str = c.to_string_lossy().into_owned();
        assert_eq!(view2.tracks[0].path, c_str);
        assert!(!view2.scanning);
        assert_eq!(view2.errors, 0);

        let after_roots = ui.status().unwrap();
        assert_eq!(after_roots.state, proto::PlaybackState::Playing);
        assert_eq!(after_roots.queue_len, 1);
        assert_eq!(after_roots.queue_pos, Some(0));
        assert_eq!(after_roots.track.as_ref().unwrap().path, a_str);

        drop(ui);
        server.stop();
        backend.shutdown();
    }

    #[test]
    fn playback_auto_skips_unplayable_file_and_continues_with_real_backend() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let a = music.join("a.wav");
        let bad = music.join("bad.wav");
        let c = music.join("c.wav");
        write_wav(&a, 44_100, 0.4, 440.0);
        fs::write(&bad, b"RIFF-not-a-real-wav").unwrap();
        write_wav(&c, 44_100, 2.0, 660.0);

        let cfg = base_config(true);
        let (backend, sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "skipreal",
            vec![music.clone()],
        );
        let pump = Pump::start(&sink, 3);
        let mut client = ctl(&paths, "skipreal");
        let a_str = a.to_string_lossy().into_owned();
        let bad_str = bad.to_string_lossy().into_owned();
        let c_str = c.to_string_lossy().into_owned();
        client
            .request(RpcCommand::Play {
                paths: vec![a_str, bad_str.clone(), c_str.clone()],
                autoplay: true,
            })
            .unwrap();

        let mut saw_bad_error = false;
        let mut reached_c = None;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            for event in client.drain_events() {
                if let proto::SessionEventKind::Notice(n) = event.kind {
                    if n.kind == proto::NoticeKind::Error && n.message.contains(&bad_str) {
                        saw_bad_error = true;
                    }
                }
            }
            let status = client.status().unwrap();
            let on_c = status.track.as_ref().map(|t| t.path.as_str()) == Some(c_str.as_str());
            if on_c
                && (status.state == proto::PlaybackState::Playing
                    || status.state == proto::PlaybackState::Stopped)
            {
                reached_c = Some(status);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let status =
            reached_c.expect("playback should skip the bad file and continue to the next good track");
        assert_eq!(status.queue_len, 3);
        assert_eq!(status.queue_pos, Some(2));
        assert!(
            saw_bad_error,
            "expected an error notice mentioning the unplayable file"
        );

        drop(pump);
        drop(client);
        server.stop();
        backend.shutdown();
    }

    #[test]
    fn all_bad_queue_stops_bounded_with_real_backend() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let bad1 = music.join("bad1.wav");
        let bad2 = music.join("bad2.wav");
        fs::write(&bad1, b"not audio at all").unwrap();
        fs::write(&bad2, b"still not audio").unwrap();

        let cfg = base_config(false);
        let (backend, sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "allbadreal",
            vec![music.clone()],
        );
        let pump = Pump::start(&sink, 3);
        let mut client = ctl(&paths, "allbadreal");
        let bad1_str = bad1.to_string_lossy().into_owned();
        let bad2_str = bad2.to_string_lossy().into_owned();
        client
            .request(RpcCommand::Play {
                paths: vec![bad1_str.clone(), bad2_str.clone()],
                autoplay: true,
            })
            .unwrap();

        let mut error_notices: Vec<String> = Vec::new();
        let mut stop_warning = false;
        let collect = |client: &mut SessionClient,
                       errors: &mut Vec<String>,
                       warning: &mut bool| {
            for event in client.drain_events() {
                if let proto::SessionEventKind::Notice(n) = event.kind {
                    if n.kind == proto::NoticeKind::Error {
                        errors.push(n.message);
                    } else if n.kind == proto::NoticeKind::Warning
                        && n.message.contains("consecutive")
                    {
                        *warning = true;
                    }
                }
            }
        };
        let mut final_status = None;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            collect(&mut client, &mut error_notices, &mut stop_warning);
            let status = client.status().unwrap();
            if status.state == proto::PlaybackState::Stopped {
                collect(&mut client, &mut error_notices, &mut stop_warning);
                final_status = Some(status);
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let status = final_status.expect("all-bad queue must stop without hanging");
        assert_eq!(status.queue_len, 2);
        assert_eq!(status.track.as_ref().unwrap().path, bad2_str);
        assert!(
            error_notices.iter().any(|m| m.contains(&bad1_str)),
            "missing error notice for {bad1_str}: {error_notices:?}"
        );
        assert!(
            error_notices.iter().any(|m| m.contains(&bad2_str)),
            "missing error notice for {bad2_str}: {error_notices:?}"
        );
        assert!(stop_warning, "missing bounded-failure stop notice");

        drop(pump);
        drop(client);
        server.stop();
        backend.shutdown();
    }

    fn wait_for_spectrum(client: &mut SessionClient, timeout: Duration) -> Option<Vec<f32>> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match client.next_event(Some(remaining)) {
                Ok(Some(event)) => {
                    if let proto::SessionEventKind::Spectrum { bands } = event.kind {
                        return Some(bands);
                    }
                }
                _ => return None,
            }
        }
    }

    #[test]
    fn spectrum_frames_reach_ui_only_while_playing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let track = music.join("tone.wav");
        write_wav(&track, 48_000, 4.0, 440.0);

        let mut cfg = base_config(true);
        cfg.graphics.spectrum = true;
        cfg.graphics.spectrum_bands = 24;
        cfg.graphics.spectrum_fps = 30;
        cfg.graphics.spectrum_smoothing = 0.3;
        let (backend, sink) = make_backend(&cfg, &paths, vec![music.clone()]);
        let pump = Pump::start(&sink, 2);
        let mut server = start_server(
            &cfg,
            &paths,
            backend.clone(),
            "spec",
            vec![music.clone()],
        );

        // ctl only: without a UI client nothing may be analysed.
        let mut c = ctl(&paths, "spec");
        c.request_ack(RpcCommand::Play {
            paths: vec![track.to_string_lossy().into_owned()],
            autoplay: true,
        })
        .unwrap();
        assert!(
            wait_until(Duration::from_secs(8), || c.status().unwrap().state
                == proto::PlaybackState::Playing),
            "playback did not start"
        );
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            backend.spectrum_frames(),
            0,
            "no UI attached must not analyse audio"
        );

        // A UI client attaches: frames flow and reach the UI only.
        let mut ui = SessionClient::connect_ui(&paths, "spec").unwrap();
        let bands = wait_for_spectrum(&mut ui, Duration::from_secs(8))
            .expect("ui should receive spectrum frames");
        assert_eq!(bands.len(), 24);
        assert!(bands.iter().all(|v| (0.0..=1.0).contains(v)), "{bands:?}");
        assert!(backend.spectrum_frames() > 0);
        let leaked = c
            .drain_events()
            .iter()
            .any(|event| matches!(event.kind, proto::SessionEventKind::Spectrum { .. }));
        assert!(!leaked, "ctl clients must not receive spectrum frames");

        // Pausing stops the analysis.
        c.request_ack(RpcCommand::Pause).unwrap();
        assert!(
            wait_until(Duration::from_secs(8), || c.status().unwrap().state
                == proto::PlaybackState::Paused),
            "pause did not take effect"
        );
        thread::sleep(Duration::from_millis(200));
        let frozen = backend.spectrum_frames();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            backend.spectrum_frames(),
            frozen,
            "paused playback must not analyse audio"
        );

        drop(ui);
        drop(pump);
        drop(c);
        server.stop();
        backend.shutdown();
    }

    #[test]
    fn remote_track_plays_from_cache_with_online_disabled_and_virtual_sink() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let cache_dir = dir.path().join("cache");
        let audio_dir = cache_dir.join("netease/audio/4242");
        fs::create_dir_all(&audio_dir).unwrap();
        // Cached at hires even though the configured tier is standard: the
        // offline fallback (any cached quality) must find and play it.
        write_wav(&audio_dir.join("hires.wav"), 48_000, 1.0, 440.0);

        let mut cfg = base_config(true);
        cfg.providers.netease.enabled = false;
        cfg.providers.netease.quality = crate::config::NeteaseQuality::Standard;
        cfg.providers.netease.cache.directory = cache_dir.to_string_lossy().into_owned();
        cfg.providers.netease.download.directory =
            dir.path().join("downloads").to_string_lossy().into_owned();
        let (backend, sink) = make_backend(&cfg, &paths, vec![]);
        let pump = Pump::start(&sink, 2);
        let mut server = start_server(&cfg, &paths, backend.clone(), "remote", vec![]);
        let mut c = ctl(&paths, "remote");

        let played = c
            .online_play(
                proto::OnlineQueueAction::Replace,
                vec![proto::OnlineTrackDto {
                    id: 4242,
                    title: "Cached Remote".into(),
                    duration_ms: 1000,
                    ..proto::OnlineTrackDto::default()
                }],
                Some(0),
                true,
            )
            .unwrap();
        assert_eq!(played.queue_len, 1);
        let status = c.status().unwrap();
        assert_eq!(status.state, proto::PlaybackState::Playing);
        assert_eq!(
            status.track.as_ref().unwrap().path,
            "online://netease/song/4242"
        );
        assert_eq!(status.track.as_ref().unwrap().title, "Cached Remote");
        // The engine must actually play the cached WAV (position advances).
        assert!(
            wait_until(Duration::from_secs(5), || c
                .status()
                .map(|s| s.position_ms > 0)
                .unwrap_or(false)),
            "remote cached track never started producing positions"
        );
        let online = c.online_status().unwrap();
        assert!(
            !online.worker_started,
            "cached playback must not start the online worker"
        );
        assert_eq!(online.requests_sent, 0);
        // Queue/status keep exposing the remote URI; the cache file is internal.
        let queue = c.queue_snapshot().unwrap();
        assert_eq!(queue.items[0].track.path, "online://netease/song/4242");

        // Pause/resume keeps using the loaded cache file through the engine.
        c.request_ack(RpcCommand::Pause).unwrap();
        assert_eq!(c.status().unwrap().state, proto::PlaybackState::Paused);
        c.request_ack(RpcCommand::Play {
            paths: vec![],
            autoplay: true,
        })
        .unwrap();
        assert_eq!(c.status().unwrap().state, proto::PlaybackState::Playing);

        drop(pump);
        drop(c);
        server.stop();
        backend.shutdown();
    }

    #[test]
    fn backend_online_quality_update_and_resolved_cache_selection() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let cache_dir = dir.path().join("cache");
        let audio_dir = cache_dir.join("netease/audio/4242");
        fs::create_dir_all(&audio_dir).unwrap();
        let exhigh = audio_dir.join("exhigh.wav");
        let hires = audio_dir.join("hires.wav");
        write_wav(&exhigh, 48_000, 1.0, 440.0);
        write_wav(&hires, 48_000, 1.0, 660.0);

        let mut cfg = base_config(true);
        cfg.providers.netease.enabled = false;
        cfg.providers.netease.quality = crate::config::NeteaseQuality::Exhigh;
        cfg.providers.netease.cache.directory = cache_dir.to_string_lossy().into_owned();
        cfg.providers.netease.download.directory =
            dir.path().join("downloads").to_string_lossy().into_owned();
        let (backend, _sink) = make_backend(&cfg, &paths, vec![]);
        let remote = PathBuf::from("online://netease/song/4242");

        // Initial configured quality resolves the exhigh cache file.
        assert_eq!(
            backend.resolve_playback_path(&remote),
            Some(exhigh.clone())
        );

        // Runtime quality update (mirrors online_set_quality) is honored for
        // both Load and SetNext fallback resolution.
        backend.command(BackendCommand::SetOnlineQuality {
            quality: OnlineQualityTier::Hires,
        });
        assert_eq!(
            backend.resolve_playback_path(&remote),
            Some(hires.clone())
        );
        let track = Track::new(&remote);
        backend.command(BackendCommand::SetNext {
            track: Some(track.clone()),
        });
        assert_eq!(
            backend.playback.lock().unwrap().next_requested.as_deref(),
            Some(hires.as_path())
        );

        // Actor-resolved cached paths are used verbatim regardless of the
        // backend's configured quality tier.
        backend.command(BackendCommand::SetOnlineQuality {
            quality: OnlineQualityTier::Standard,
        });
        backend.command(BackendCommand::LoadCached {
            track: track.clone(),
            cached_path: exhigh.clone(),
            position_ms: 0,
            autoplay: false,
        });
        assert!(backend
            .playback_aliases
            .lock()
            .unwrap()
            .get(&exhigh)
            .is_some_and(|uri| uri == &remote));
        backend.command(BackendCommand::SetNextCached {
            track,
            cached_path: hires.clone(),
        });
        assert_eq!(
            backend.playback.lock().unwrap().next_requested.as_deref(),
            Some(hires.as_path())
        );
        backend.shutdown();
    }
}


