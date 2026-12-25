//! Library scanning, metadata extraction and the incremental index
//! (docs/ymp.md section 7, YMP-SCAN-01..04).
//!
//! Design highlights:
//! - Only truly decodable extensions are listed (SUPPORTED_EXTENSIONS); the
//!   configured [library] extensions list is intersected with that whitelist,
//!   so the old wv/ape/mpc/mka defaults can never leak back in.
//! - Metadata comes from lofty with read_cover_art(false): cover refs are
//!   recorded, cover bytes are never loaded. Embedded-cover *presence* is
//!   detected by container-header probing (cover_probe) that seeks over
//!   picture payloads and counts every byte read (ScanStats::cover_probe_bytes).
//! - Loose covers are looked up once per folder and cached as paths.
//! - Metadata extraction runs on a bounded thread pool (metadata_threads);
//!   results are placed back by file index before sorting, so output is
//!   deterministic regardless of thread count.
//! - The index cache is keyed by path + (mtime, size): unchanged files are
//!   reused, changed/new files are re-extracted, vanished files are dropped.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

use lofty::config::ParseOptions;
use lofty::file::TaggedFile;
use lofty::prelude::*;
use lofty::probe::Probe;
use walkdir::WalkDir;

use crate::config::{LibraryConfig, LibrarySort};
use crate::core::cover_probe::{has_embedded_cover, CoverProbeStats};
use crate::core::index::{FileFingerprint, IndexCache, IndexEntry, INDEX_SCHEMA_VERSION};
use crate::core::lyrics::find_sidecar_lrc;
use crate::core::track::{CoverRef, LibrarySnapshot, Track};

pub use crate::core::index::load_cached_snapshot;

/// Extensions that the audio back end can actually decode. Extensions outside
/// this list are never scanned, even if present in [library] extensions.
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "aac", "alac", "wav", "aiff", "ogg", "oga", "opus",
];

/// Fallback artist used when a file has no artist/album-artist tag.
pub const UNKNOWN_ARTIST: &str = "Unknown Artist";
/// Fallback album name used when a track has no album tag and no folder name.
pub const UNKNOWN_ALBUM: &str = "Unknown Album";
/// Upper bound for automatic worker threads (metadata_threads = 0).
pub const MAX_AUTO_METADATA_THREADS: usize = 8;
/// Debounce used by a future FSEvents watcher (library.watch, section 7).
pub const WATCH_DEBOUNCE_MS: u64 = 500;

/// Returns whether the path has one of the decodable audio extensions.
pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let ext = ext.to_ascii_lowercase();
            SUPPORTED_EXTENSIONS.iter().any(|s| *s == ext)
        })
        .unwrap_or(false)
}

/// Expand a leading tilde / tilde-slash using the supplied home (kept
/// injectable so tests never read the real HOME).
pub fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        if let Some(home) = home {
            return home.to_path_buf();
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Resolve [library] default_dir: empty means the current directory, tilde
/// expands against home, relative paths resolve against cwd.
pub fn resolve_default_root(default_dir: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let raw = default_dir.trim();
    if raw.is_empty() {
        return cwd.to_path_buf();
    }
    let expanded = expand_tilde(raw, home);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

/// Scanner configuration derived from [library].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanSettings {
    pub recursive: bool,
    pub max_depth: u32,
    pub follow_symlinks: bool,
    pub ignore_hidden: bool,
    pub ignore_dirs: Vec<String>,
    /// Effective extension whitelist (lowercase, already intersected with
    /// SUPPORTED_EXTENSIONS).
    pub extensions: Vec<String>,
    pub cover_names: Vec<String>,
    pub cover_extensions: Vec<String>,
    pub sort: LibrarySort,
    pub sort_reverse: bool,
    pub index_cache: bool,
    pub metadata_threads: u32,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self::from_config(&LibraryConfig::default())
    }
}

impl ScanSettings {
    /// Build effective settings from [library]: normalize extensions and drop
    /// anything that is not decodable.
    pub fn from_config(cfg: &LibraryConfig) -> Self {
        let mut extensions: Vec<String> = Vec::new();
        for ext in &cfg.extensions {
            let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if SUPPORTED_EXTENSIONS.contains(&ext.as_str()) && !extensions.contains(&ext) {
                extensions.push(ext);
            }
        }
        Self {
            recursive: cfg.recursive,
            max_depth: cfg.max_depth.max(1),
            follow_symlinks: cfg.follow_symlinks,
            ignore_hidden: cfg.ignore_hidden,
            ignore_dirs: cfg
                .ignore_dirs
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            extensions,
            cover_names: cfg
                .cover_names
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            cover_extensions: cfg
                .cover_extensions
                .iter()
                .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            sort: cfg.sort,
            sort_reverse: cfg.sort_reverse,
            index_cache: cfg.index_cache,
            metadata_threads: cfg.metadata_threads.min(64),
        }
    }

    /// True when the path has an extension enabled by configuration *and*
    /// supported by the decoder whitelist.
    pub fn is_audio(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|ext| {
                let ext = ext.to_ascii_lowercase();
                self.extensions.iter().any(|e| *e == ext)
            })
            .unwrap_or(false)
    }

    /// Walk depth passed to walkdir (root is depth 0, direct children depth 1).
    pub fn walk_depth(&self) -> usize {
        if self.recursive {
            self.max_depth.max(1) as usize
        } else {
            1
        }
    }

    /// Effective worker count: configured value, or an automatic fraction of
    /// the CPU count capped at MAX_AUTO_METADATA_THREADS.
    pub fn effective_threads(&self) -> usize {
        if self.metadata_threads > 0 {
            self.metadata_threads as usize
        } else {
            let auto = std::thread::available_parallelism()
                .map(|n| (n.get() / 2).max(1))
                .unwrap_or(1);
            auto.min(MAX_AUTO_METADATA_THREADS)
        }
    }
}

/// Folder containing the path ("." when there is no parent).
pub fn folder_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Display name of a folder: its final component, or the full path for roots.
pub fn folder_display_name(folder: &Path) -> String {
    folder
        .file_name()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| folder.display().to_string())
}

fn file_stem_or_unknown(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown".to_string())
}

/// Artist used for grouping/sorting: album_artist wins when present, then
/// artist, then UNKNOWN_ARTIST.
pub fn effective_artist(track: &Track) -> &str {
    let album_artist = track.album_artist.trim();
    if !album_artist.is_empty() {
        return album_artist;
    }
    let artist = track.artist.trim();
    if !artist.is_empty() {
        return artist;
    }
    UNKNOWN_ARTIST
}

/// A track carrying only fallback metadata (used for unreadable/bad files).
pub fn fallback_track(path: &Path) -> Track {
    let folder = folder_of(path);
    let mut track = Track::new(path.to_path_buf());
    track.title = file_stem_or_unknown(path);
    track.album = folder_display_name(&folder);
    track.artist = UNKNOWN_ARTIST.to_string();
    track
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

fn entry_allowed(entry: &walkdir::DirEntry, settings: &ScanSettings) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let name = entry.file_name().to_string_lossy();
    if settings.ignore_hidden && name.starts_with('.') {
        return false;
    }
    let is_dir = entry.file_type().is_dir()
        || (settings.follow_symlinks && entry.path().is_dir());
    if is_dir && settings.ignore_dirs.iter().any(|d| d == name.as_ref()) {
        return false;
    }
    true
}

/// Drop duplicate roots and roots already covered by another directory root
/// (for example [dir, dir, dir/a.flac] -> [dir]).
fn normalize_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        if out.contains(root) {
            continue;
        }
        let covered = roots.iter().enumerate().any(|(other_index, other)| {
            other_index != index
                && other != root
                && root.starts_with(other)
                && fs::metadata(other).map(|m| m.is_dir()).unwrap_or(false)
        });
        if covered {
            continue;
        }
        out.push(root.clone());
    }
    out
}

/// Discover audio files under the roots following [library] scope rules.
/// The result is sorted and deduplicated so later stages are deterministic.
pub fn discover_audio_files(roots: &[PathBuf], settings: &ScanSettings) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    for root in roots {
        match fs::metadata(root) {
            Ok(meta) if meta.is_file() => {
                // An explicitly passed file is always considered (even hidden),
                // but must still have a decodable extension.
                if settings.is_audio(root) {
                    files.push(root.clone());
                }
            }
            Ok(meta) if meta.is_dir() => {
                let walker = WalkDir::new(root)
                    .max_depth(settings.walk_depth())
                    .follow_links(settings.follow_symlinks)
                    .into_iter()
                    .filter_entry(|entry| entry_allowed(entry, settings));
                for entry in walker.flatten() {
                    if entry.depth() == 0 {
                        continue;
                    }
                    let is_file = entry.file_type().is_file()
                        || (settings.follow_symlinks && entry.path().is_file());
                    if is_file && settings.is_audio(entry.path()) {
                        files.push(entry.path().to_path_buf());
                    }
                }
            }
            _ => {}
        }
    }
    files.sort();
    files.dedup();
    files
}

// ---------------------------------------------------------------------------
// Cover refs
// ---------------------------------------------------------------------------

/// Find a loose cover in the folder once: matches cover_names +
/// cover_extensions case-insensitively and returns the best path using the
/// configured priority order. Only directory entries are read; image bytes are
/// never touched.
pub fn find_loose_cover(folder: &Path, settings: &ScanSettings) -> Option<PathBuf> {
    if settings.cover_names.is_empty() || settings.cover_extensions.is_empty() {
        return None;
    }
    let entries = fs::read_dir(folder).ok()?;
    let mut matches: Vec<(usize, usize, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let name_rank = match settings.cover_names.iter().position(|n| *n == stem) {
            Some(rank) => rank,
            None => continue,
        };
        let ext_rank = match settings.cover_extensions.iter().position(|e| *e == ext) {
            Some(rank) => rank,
            None => continue,
        };
        matches.push((name_rank, ext_rank, path));
    }
    matches.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    matches.into_iter().next().map(|(_, _, path)| path)
}

// ---------------------------------------------------------------------------
// Metadata extraction
// ---------------------------------------------------------------------------

/// Raw tag fields read from a file (before fallbacks are applied).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub disc_no: Option<u32>,
    pub track_no: Option<u32>,
    pub year: Option<u32>,
    pub lyrics: Option<String>,
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Collect tag fields from a parsed file, preferring the first tag that has a
/// non-empty value for each field (primary tag is usually first).
pub fn extract_tags(tagged: &TaggedFile) -> ExtractedTags {
    let mut out = ExtractedTags::default();
    for tag in tagged.tags() {
        if out.title.is_none() {
            out.title = tag.title().and_then(|s| non_empty(&s));
        }
        if out.artist.is_none() {
            out.artist = tag.artist().and_then(|s| non_empty(&s));
        }
        if out.album.is_none() {
            out.album = tag.album().and_then(|s| non_empty(&s));
        }
        if out.album_artist.is_none() {
            out.album_artist = tag.get_string(&ItemKey::AlbumArtist).and_then(non_empty);
        }
        if out.disc_no.is_none() {
            out.disc_no = tag.disk();
        }
        if out.track_no.is_none() {
            out.track_no = tag.track();
        }
        if out.year.is_none() {
            out.year = tag.year();
        }
        if out.lyrics.is_none() {
            out.lyrics = tag.get_string(&ItemKey::Lyrics).and_then(non_empty);
        }
    }
    out
}

/// Read one track's metadata without loading cover art bytes.
///
/// Fallbacks: title = file stem, album = folder name, artist = Unknown Artist.
/// Bad/unreadable files keep the fallbacks and get error = Some(...).
pub fn read_track_metadata(
    path: &Path,
    loose_cover: Option<&Path>,
    probe_stats: &mut CoverProbeStats,
) -> Track {
    let mut track = fallback_track(path);
    track.lyrics_ref = find_sidecar_lrc(path);

    // Embedded cover *presence* only: headers are read, payloads are skipped
    // and counted.
    let embedded = has_embedded_cover(path, probe_stats);

    // Lofty must not load picture data into memory.
    let parse_options = ParseOptions::new().read_cover_art(false);
    match Probe::open(path).and_then(|p| p.options(parse_options).read()) {
        Ok(tagged) => {
            let tags = extract_tags(&tagged);
            if let Some(title) = tags.title {
                track.title = title;
            }
            if let Some(artist) = tags.artist {
                track.artist = artist;
            }
            track.album_artist = tags.album_artist.unwrap_or_default();
            if let Some(album) = tags.album {
                track.album = album;
            }
            track.disc_no = tags.disc_no;
            track.track_no = tags.track_no;
            track.year = tags.year;
            track.duration_ms =
                tagged.properties().duration().as_millis().min(u64::MAX as u128) as u64;
        }
        Err(err) => {
            track.error = Some(format!("cannot read tags: {err}"));
        }
    }

    track.cover_ref = if embedded {
        CoverRef::embedded(path, 0)
    } else if let Some(loose) = loose_cover {
        CoverRef::loose(loose)
    } else {
        CoverRef::None
    };
    track
}

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SortKey {
    sort: LibrarySort,
    album: String,
    artist: String,
    title: String,
    disc: u32,
    track: u32,
    year: u32,
    path: PathBuf,
}

impl SortKey {
    fn from_track(track: &Track, sort: LibrarySort) -> Self {
        Self {
            sort,
            album: track.album.to_lowercase(),
            artist: effective_artist(track).to_lowercase(),
            title: track.display_title().to_lowercase(),
            // Missing disc sorts as 0 (before disc 1); missing track sorts last.
            disc: track.disc_no.unwrap_or(0),
            track: track.track_no.unwrap_or(u32::MAX),
            year: track.year.unwrap_or(u32::MAX),
            path: track.path.clone(),
        }
    }
}

impl PartialEq for SortKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for SortKey {}
impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.sort {
            // Default / legacy order + disc number:
            // album (ci) -> disc_no -> track_no (missing last) -> title (ci) -> path
            LibrarySort::Album => self
                .album
                .cmp(&other.album)
                .then(self.disc.cmp(&other.disc))
                .then(self.track.cmp(&other.track))
                .then(self.title.cmp(&other.title))
                .then(self.path.cmp(&other.path)),
            LibrarySort::Artist => self
                .artist
                .cmp(&other.artist)
                .then(self.album.cmp(&other.album))
                .then(self.disc.cmp(&other.disc))
                .then(self.track.cmp(&other.track))
                .then(self.title.cmp(&other.title))
                .then(self.path.cmp(&other.path)),
            LibrarySort::Title => self
                .title
                .cmp(&other.title)
                .then(self.artist.cmp(&other.artist))
                .then(self.path.cmp(&other.path)),
            LibrarySort::Year => self
                .year
                .cmp(&other.year)
                .then(self.album.cmp(&other.album))
                .then(self.disc.cmp(&other.disc))
                .then(self.track.cmp(&other.track))
                .then(self.title.cmp(&other.title))
                .then(self.path.cmp(&other.path)),
            LibrarySort::Path => self.path.cmp(&other.path),
            LibrarySort::Track => self
                .track
                .cmp(&other.track)
                .then(self.disc.cmp(&other.disc))
                .then(self.album.cmp(&other.album))
                .then(self.title.cmp(&other.title))
                .then(self.path.cmp(&other.path)),
        }
    }
}

/// Sort tracks in place. reverse reverses the whole ascending result.
pub fn sort_tracks(tracks: &mut [Track], sort: LibrarySort, reverse: bool) {
    tracks.sort_by_cached_key(|track| SortKey::from_track(track, sort));
    if reverse {
        tracks.reverse();
    }
}

/// Sort index entries (by their track) in place; mirrors sort_tracks.
pub fn sort_entries(entries: &mut [IndexEntry], sort: LibrarySort, reverse: bool) {
    entries.sort_by_cached_key(|entry| SortKey::from_track(&entry.track, sort));
    if reverse {
        entries.reverse();
    }
}

// ---------------------------------------------------------------------------
// Scan statistics / progress
// ---------------------------------------------------------------------------

/// Counters describing one scan pass (useful for tests and diagnostics).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Audio files discovered on disk.
    pub discovered: usize,
    /// Tracks whose metadata was reused from the index cache.
    pub reused: usize,
    /// Tracks whose metadata was extracted in this pass.
    pub extracted: usize,
    /// Previous cache entries that no longer match any discovered file.
    pub removed: usize,
    /// Tracks flagged with error (bad/unsupported/unreadable files).
    pub errors: usize,
    /// Worker threads used for metadata extraction.
    pub metadata_threads: usize,
    /// Bytes read by the embedded-cover presence probe (headers only; picture
    /// payloads are skipped with seeks).
    pub cover_probe_bytes: u64,
    /// Number of folders inspected for loose covers in this pass.
    pub loose_cover_lookups: usize,
}

/// Progress event emitted for each extracted track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanProgress {
    pub done: usize,
    pub total: usize,
    pub path: PathBuf,
}

/// Result of a scan pass: ready-to-display snapshot, updated cache and stats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOutcome {
    pub snapshot: LibrarySnapshot,
    pub cache: IndexCache,
    pub stats: ScanStats,
}

#[derive(Debug, Clone)]
struct ExtractionItem {
    item_index: usize,
    path: PathBuf,
    loose_cover: Option<PathBuf>,
}

fn extract_batch(
    items: &[ExtractionItem],
    threads: usize,
    progress: Option<&(dyn Fn(ScanProgress) + Sync)>,
) -> (Vec<Option<Track>>, u64) {
    let mut results: Vec<Option<Track>> = (0..items.len()).map(|_| None).collect();
    if items.is_empty() {
        return (results, 0);
    }
    let threads = threads.max(1).min(items.len());
    let chunk_size = (items.len() + threads - 1) / threads;
    let probe_bytes = AtomicU64::new(0);
    let done = AtomicUsize::new(0);
    let total = items.len();

    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in items.chunks(chunk_size) {
            let probe_ref = &probe_bytes;
            let done_ref = &done;
            handles.push(scope.spawn(move || {
                let mut rows: Vec<(usize, Track)> = Vec::with_capacity(chunk.len());
                for item in chunk {
                    let mut local = CoverProbeStats::default();
                    let track =
                        read_track_metadata(&item.path, item.loose_cover.as_deref(), &mut local);
                    probe_ref.fetch_add(local.bytes_read, AtomicOrdering::Relaxed);
                    if let Some(callback) = progress {
                        let n = done_ref.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                        callback(ScanProgress {
                            done: n.min(total),
                            total,
                            path: item.path.clone(),
                        });
                    }
                    rows.push((item.item_index, track));
                }
                rows
            }));
        }
        for handle in handles {
            if let Ok(rows) = handle.join() {
                for (index, track) in rows {
                    if index < results.len() {
                        results[index] = Some(track);
                    }
                }
            }
        }
    });

    (results, probe_bytes.load(AtomicOrdering::Relaxed))
}

/// Scan the roots without a previous cache (full scan).
pub fn scan_library(roots: &[PathBuf], settings: &ScanSettings) -> ScanOutcome {
    scan_library_with_progress(roots, settings, None, None)
}

/// Incremental scan against a previously saved cache: files whose path is
/// rediscovered and whose (mtime, size) fingerprint is unchanged reuse cached
/// metadata; changed/new files are extracted; vanished files are dropped.
pub fn incremental_scan(
    roots: &[PathBuf],
    settings: &ScanSettings,
    previous: &IndexCache,
) -> ScanOutcome {
    scan_library_with_progress(roots, settings, Some(previous), None)
}

/// Scan the roots, emitting per-track progress from worker threads.
pub fn scan_library_with_progress(
    roots: &[PathBuf],
    settings: &ScanSettings,
    previous: Option<&IndexCache>,
    progress: Option<&(dyn Fn(ScanProgress) + Sync)>,
) -> ScanOutcome {
    let normalized_roots = normalize_roots(roots);

    let files = discover_audio_files(&normalized_roots, settings);
    let discovered = files.len();

    // Entries from the previous cache that are keyed by path.
    let prev_map: HashMap<&Path, &IndexEntry> = previous
        .map(|cache| {
            cache
                .tracks
                .iter()
                .map(|entry| (entry.path.as_path(), entry))
                .collect()
        })
        .unwrap_or_default();

    let removed = if let Some(prev) = previous {
        let discovered_set: HashSet<&Path> = files.iter().map(|p| p.as_path()).collect();
        prev.tracks
            .iter()
            .filter(|entry| !discovered_set.contains(entry.path.as_path()))
            .count()
    } else {
        0
    };

    struct Slot {
        path: PathBuf,
        fingerprint: FileFingerprint,
        track: Option<Track>,
    }

    let mut slots: Vec<Slot> = Vec::with_capacity(discovered);
    let mut to_extract: Vec<usize> = Vec::new();
    let mut reused = 0usize;

    for path in files {
        let fingerprint = match fs::metadata(&path) {
            Ok(meta) => FileFingerprint::from_metadata(&meta),
            Err(_) => FileFingerprint::default(),
        };
        if let Some(entry) = prev_map.get(path.as_path()) {
            if entry.fingerprint == fingerprint {
                let mut track = entry.track.clone();
                track.path = path.clone();
                slots.push(Slot {
                    path,
                    fingerprint,
                    track: Some(track),
                });
                reused += 1;
                continue;
            }
        }
        to_extract.push(slots.len());
        slots.push(Slot {
            path,
            fingerprint,
            track: None,
        });
    }

    // Loose covers: one directory scan per folder that has files to extract.
    let mut cover_map: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    for &slot_index in &to_extract {
        let folder = folder_of(&slots[slot_index].path);
        if !cover_map.contains_key(&folder) {
            let found = find_loose_cover(&folder, settings);
            cover_map.insert(folder, found);
        }
    }
    let loose_cover_lookups = cover_map.len();

    let items: Vec<ExtractionItem> = to_extract
        .iter()
        .enumerate()
        .map(|(item_index, &slot_index)| {
            let slot = &slots[slot_index];
            let folder = folder_of(&slot.path);
            ExtractionItem {
                item_index,
                path: slot.path.clone(),
                loose_cover: cover_map.get(&folder).cloned().flatten(),
            }
        })
        .collect();

    let threads = settings.effective_threads();
    let (extracted_tracks, cover_probe_bytes) = extract_batch(&items, threads, progress);
    for (item_index, track) in extracted_tracks.into_iter().enumerate() {
        let slot_index = to_extract[item_index];
        let track = track.unwrap_or_else(|| {
            let mut fallback = fallback_track(&slots[slot_index].path);
            fallback.error = Some("metadata extraction failed".to_string());
            fallback
        });
        slots[slot_index].track = Some(track);
    }
    let extracted = items.len();

    let mut entries: Vec<IndexEntry> = Vec::with_capacity(slots.len());
    let mut errors = 0usize;
    for slot in slots {
        let track = slot.track.unwrap_or_else(|| fallback_track(&slot.path));
        if track.error.is_some() {
            errors += 1;
        }
        entries.push(IndexEntry {
            path: slot.path,
            fingerprint: slot.fingerprint,
            track,
        });
    }

    sort_entries(&mut entries, settings.sort, settings.sort_reverse);
    let tracks: Vec<Track> = entries.iter().map(|entry| entry.track.clone()).collect();
    let cache = IndexCache {
        schema_version: INDEX_SCHEMA_VERSION,
        roots: normalized_roots.clone(),
        tracks: entries,
    };
    let snapshot = LibrarySnapshot::new(normalized_roots, tracks);

    ScanOutcome {
        snapshot,
        cache,
        stats: ScanStats {
            discovered,
            reused,
            extracted,
            removed,
            errors,
            metadata_threads: threads,
            cover_probe_bytes,
            loose_cover_lookups,
        },
    }
}

/// Load the cache (when enabled), run an incremental scan using it, then save
/// the refreshed cache atomically.
///
/// - When settings.index_cache is false the cache file is neither read nor
///   written.
/// - A missing or corrupt cache is treated as empty and rebuilt.
/// - Save failures are non-fatal (the cache is disposable); callers can verify
///   or save manually through IndexCache::save.
pub fn scan_and_cache(
    roots: &[PathBuf],
    settings: &ScanSettings,
    cache_file: Option<&Path>,
    progress: Option<&(dyn Fn(ScanProgress) + Sync)>,
) -> ScanOutcome {
    let previous = if settings.index_cache {
        cache_file.and_then(|path| match IndexCache::load(path) {
            crate::core::index::CacheLoad::Loaded(cache) => Some(cache),
            _ => None,
        })
    } else {
        None
    };
    let outcome = scan_library_with_progress(roots, settings, previous.as_ref(), progress);
    if settings.index_cache {
        if let Some(path) = cache_file {
            let _ = outcome.cache.save(path);
        }
    }
    outcome
}

// ---------------------------------------------------------------------------
// Rescan diff + watch placeholder
// ---------------------------------------------------------------------------

/// Difference between two snapshots (for watch/rescan broadcasts).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryDiff {
    pub added: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub changed: Vec<PathBuf>,
}

/// Compare old and new track lists by path. Order of each list follows the new
/// list (added/changed) or the old list (removed).
pub fn diff_snapshots(old: &[Track], new: &[Track]) -> LibraryDiff {
    let old_map: HashMap<&Path, &Track> = old.iter().map(|t| (t.path.as_path(), t)).collect();
    let new_map: HashMap<&Path, &Track> = new.iter().map(|t| (t.path.as_path(), t)).collect();
    let mut diff = LibraryDiff::default();
    for track in new {
        match old_map.get(track.path.as_path()) {
            None => diff.added.push(track.path.clone()),
            Some(prev) if *prev != track => diff.changed.push(track.path.clone()),
            Some(_) => {}
        }
    }
    for track in old {
        if !new_map.contains_key(track.path.as_path()) {
            diff.removed.push(track.path.clone());
        }
    }
    diff
}

/// Event a future library.watch backend would emit after debouncing
/// (WATCH_DEBOUNCE_MS). The daemon then rescans and broadcasts a diff without
/// touching the playback queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    Changed(PathBuf),
    Rescan,
}

/// Placeholder boundary for library.watch (FSEvents). No watcher dependency
/// is pulled in yet; a backend should emit debounced WatchEvents.
pub trait LibraryWatcher {
    fn watch(&mut self, roots: &[PathBuf]) -> std::io::Result<()>;
    fn poll(&mut self) -> Vec<WatchEvent>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::index::CacheLoad;
    use crate::core::test_support::*;
    use std::sync::Mutex;

    fn write_bytes(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn scan_paths(outcome: &ScanOutcome) -> Vec<PathBuf> {
        outcome
            .snapshot
            .tracks
            .iter()
            .map(|t| t.path.clone())
            .collect()
    }

    #[test]
    fn settings_whitelist_drops_undecodable_extensions() {
        let mut cfg = LibraryConfig::default();
        cfg.extensions = vec![
            "mp3".into(),
            "wv".into(),
            "ape".into(),
            "mpc".into(),
            "mka".into(),
            "FLAC".into(),
            ".ogg".into(),
            "mp3".into(),
        ];
        let settings = ScanSettings::from_config(&cfg);
        assert_eq!(settings.extensions, vec!["mp3", "flac", "ogg"]);
        assert!(settings.is_audio(Path::new("/x/a.MP3")));
        assert!(settings.is_audio(Path::new("/x/a.flac")));
        assert!(settings.is_audio(Path::new("/x/a.ogg")));
        for bad in ["wv", "ape", "mpc", "mka", "mp4", "txt", "aif", ""] {
            assert!(
                !settings.is_audio(&PathBuf::from(format!("/x/a.{bad}"))),
                "{bad} must not be scanned"
            );
        }

        let defaults = ScanSettings::default();
        for ext in SUPPORTED_EXTENSIONS {
            assert!(defaults.is_audio(&PathBuf::from(format!("/x/a.{ext}"))), "{ext}");
            assert!(is_audio_path(&PathBuf::from(format!("/x/a.{}", ext.to_uppercase()))));
        }
        for old in ["wv", "ape", "mpc", "mka", "mp4", "aif"] {
            assert!(!defaults.is_audio(&PathBuf::from(format!("/x/a.{old}"))), "{old}");
            assert!(!is_audio_path(&PathBuf::from(format!("/x/a.{old}"))), "{old}");
        }
    }

    #[test]
    fn expand_tilde_and_default_root() {
        let home = Path::new("/home/tester");
        let cwd = Path::new("/work");
        assert_eq!(expand_tilde("~/Music", Some(home)), PathBuf::from("/home/tester/Music"));
        assert_eq!(expand_tilde("~", Some(home)), PathBuf::from("/home/tester"));
        assert_eq!(expand_tilde(" /abs/path ", Some(home)), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde("rel/dir", Some(home)), PathBuf::from("rel/dir"));
        assert_eq!(expand_tilde("~/Music", None), PathBuf::from("~/Music"));

        assert_eq!(resolve_default_root("", cwd, Some(home)), PathBuf::from("/work"));
        assert_eq!(resolve_default_root("  ", cwd, Some(home)), PathBuf::from("/work"));
        assert_eq!(
            resolve_default_root("~/Music", cwd, Some(home)),
            PathBuf::from("/home/tester/Music")
        );
        assert_eq!(resolve_default_root("rel", cwd, Some(home)), PathBuf::from("/work/rel"));
        assert_eq!(
            resolve_default_root("/abs", cwd, Some(home)),
            PathBuf::from("/abs")
        );
    }

    #[test]
    fn scans_metadata_fallbacks_covers_and_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("music");
        let album = root.join("Album");
        let other = root.join("Other");

        let first = album.join("01 First.flac");
        write_flac(
            &first,
            &[
                ("TITLE", "First Song"),
                ("ARTIST", "Artist A"),
                ("ALBUM", "Album X"),
                ("ALBUMARTIST", "Various Artists"),
                ("DISCNUMBER", "1"),
                ("TRACKNUMBER", "2"),
                ("DATE", "2021"),
            ],
            None,
            2100,
        );
        fs::write(album.join("01 First.lrc"), "[00:01.00]la").unwrap();

        let second = album.join("02 Second.flac");
        write_flac(
            &second,
            &[
                ("TITLE", "Second Song"),
                ("ARTIST", "Artist B"),
                ("ALBUM", "Album X"),
                ("DISCNUMBER", "2"),
                ("TRACKNUMBER", "1"),
            ],
            Some(&[0xABu8; 1000]),
            3900,
        );

        let no_tags = album.join("no_tags.wav");
        write_bytes(&no_tags, &wav_bytes(1000));

        let bad = album.join("bad.mp3");
        write_bytes(&bad, b"this is not an mp3 file");

        let untitled = other.join("untitled.flac");
        write_flac(&untitled, &[], None, 500);

        // Ignored material.
        write_bytes(&album.join("cover.png"), b"fake cover bytes");
        write_bytes(&album.join("folder.jpg"), b"fake folder bytes");
        write_flac(&root.join(".hidden.flac"), &[("TITLE", "Hidden")], None, 100);
        write_flac(
            &root.join(".hidden_dir").join("secret.flac"),
            &[("TITLE", "Secret")],
            None,
            100,
        );
        write_flac(
            &root.join("skipdir").join("skipped.flac"),
            &[("TITLE", "Skipped")],
            None,
            100,
        );
        write_bytes(&root.join("notes.txt"), b"hello");
        write_flac(&root.join("fake.wv"), &[("TITLE", "Fake")], None, 100);

        let mut settings = ScanSettings::default();
        settings.ignore_dirs.push("skipdir".into());
        let outcome = scan_library(&[root.clone()], &settings);
        let stats = &outcome.stats;
        assert_eq!(stats.discovered, 5);
        assert_eq!(stats.extracted, 5);
        assert_eq!(stats.reused, 0);
        assert_eq!(stats.removed, 0);
        assert_eq!(stats.errors, 1);
        assert_eq!(stats.loose_cover_lookups, 2);
        assert!(
            stats.cover_probe_bytes < 512,
            "probe read {} bytes",
            stats.cover_probe_bytes
        );
        assert!(stats.metadata_threads >= 1);

        let tracks = &outcome.snapshot.tracks;
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["bad", "no_tags", "First Song", "Second Song", "untitled"]
        );

        // bad.mp3: fallbacks + error, still listed and flagged, loose cover kept.
        let bad_track = &tracks[0];
        assert_eq!(bad_track.path, bad);
        assert_eq!(bad_track.album, "Album");
        assert_eq!(bad_track.artist, UNKNOWN_ARTIST);
        assert_eq!(bad_track.duration_ms, 0);
        assert!(bad_track.error.as_ref().unwrap().contains("cannot read tags"));
        assert_eq!(bad_track.cover_ref, CoverRef::loose(album.join("cover.png")));

        // Untagged WAV: title = stem, album = folder, artist = Unknown Artist.
        let wav_track = &tracks[1];
        assert_eq!(wav_track.path, no_tags);
        assert_eq!(wav_track.album, "Album");
        assert_eq!(wav_track.artist, UNKNOWN_ARTIST);
        assert!(wav_track.error.is_none());
        assert_eq!(wav_track.duration_ms, 1000);
        assert_eq!(wav_track.cover_ref, CoverRef::loose(album.join("cover.png")));

        // Tagged FLAC without embedded cover -> loose cover, sidecar LRC ref.
        let first_track = &tracks[2];
        assert_eq!(first_track.path, first);
        assert_eq!(first_track.artist, "Artist A");
        assert_eq!(first_track.album_artist, "Various Artists");
        assert_eq!(first_track.album, "Album X");
        assert_eq!(first_track.disc_no, Some(1));
        assert_eq!(first_track.track_no, Some(2));
        assert_eq!(first_track.year, Some(2021));
        assert_eq!(first_track.duration_ms, 2100);
        assert!(first_track.error.is_none());
        assert_eq!(
            first_track.cover_ref,
            CoverRef::loose(album.join("cover.png"))
        );
        assert_eq!(first_track.lyrics_ref, Some(album.join("01 First.lrc")));

        // Embedded cover wins over the loose cover and is only referenced.
        let second_track = &tracks[3];
        assert_eq!(second_track.path, second);
        assert_eq!(second_track.album_artist, "");
        assert_eq!(second_track.artist, "Artist B");
        assert_eq!(second_track.disc_no, Some(2));
        assert_eq!(second_track.track_no, Some(1));
        assert_eq!(second_track.duration_ms, 3900);
        assert_eq!(
            second_track.cover_ref,
            CoverRef::embedded(second.clone(), 0)
        );

        // Untagged FLAC in a folder with no cover.
        let other_track = &tracks[4];
        assert_eq!(other_track.path, untitled);
        assert_eq!(other_track.title, "untitled");
        assert_eq!(other_track.album, "Other");
        assert_eq!(other_track.artist, UNKNOWN_ARTIST);
        assert_eq!(other_track.duration_ms, 500);
        assert!(other_track.is_playable());
        assert_eq!(other_track.cover_ref, CoverRef::None);
        assert!(other_track.lyrics_ref.is_none());
        assert_eq!(outcome.cache.roots, vec![root]);
    }

    #[test]
    fn reads_id3v2_tags_from_wav_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let id3 = id3v2_3(&[
            ("TIT2", id3_text_payload("WAV Title")),
            ("TPE1", id3_text_payload("WAV Artist")),
            ("TALB", id3_text_payload("WAV Album")),
            ("TPE2", id3_text_payload("WAV Album Artist")),
            ("TRCK", id3_text_payload("3/9")),
            ("TPOS", id3_text_payload("2/2")),
            ("TYER", id3_text_payload("1999")),
        ]);
        let path = dir.path().join("tagged.wav");
        write_bytes(&path, &wav_with_id3_bytes(1500, &id3));

        let outcome = scan_library(&[path.clone()], &ScanSettings::default());
        assert_eq!(outcome.snapshot.tracks.len(), 1);
        let track = &outcome.snapshot.tracks[0];
        assert_eq!(track.path, path);
        assert!(track.error.is_none(), "error: {:?}", track.error);
        assert_eq!(track.title, "WAV Title");
        assert_eq!(track.artist, "WAV Artist");
        assert_eq!(track.album_artist, "WAV Album Artist");
        assert_eq!(track.album, "WAV Album");
        assert_eq!(track.track_no, Some(3));
        assert_eq!(track.disc_no, Some(2));
        assert_eq!(track.year, Some(1999));
        assert_eq!(track.duration_ms, 1500);
        assert_eq!(track.cover_ref, CoverRef::None);
    }

    #[test]
    fn loose_cover_priority_and_case_insensitivity() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Album");
        fs::create_dir_all(&folder).unwrap();
        write_bytes(&folder.join("FOLDER.JPG"), b"x");
        write_bytes(&folder.join("cover.png"), b"x");
        write_bytes(&folder.join("other.jpg"), b"x");
        let settings = ScanSettings::default();
        // cover.* ranks before folder.* by cover_names order.
        assert_eq!(
            find_loose_cover(&folder, &settings),
            Some(folder.join("cover.png"))
        );

        let empty = dir.path().join("Empty");
        fs::create_dir_all(&empty).unwrap();
        write_bytes(&empty.join("notes.txt"), b"x");
        assert_eq!(find_loose_cover(&empty, &settings), None);
        assert_eq!(find_loose_cover(&dir.path().join("missing"), &settings), None);

        let mut custom = settings.clone();
        custom.cover_names = vec!["folder".into()];
        custom.cover_extensions = vec!["jpg".into()];
        assert_eq!(
            find_loose_cover(&folder, &custom),
            Some(folder.join("FOLDER.JPG"))
        );
    }

    #[test]
    fn recursive_max_depth_hidden_and_symlink_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let top = root.join("top.flac");
        let mid = root.join("Sub").join("mid.flac");
        let low = root.join("Sub").join("Deep").join("low.flac");
        let hidden_dir = root.join(".hid").join("h.flac");
        let dotfile = root.join(".dotfile.flac");
        write_flac(&top, &[("TITLE", "Top")], None, 100);
        write_flac(&mid, &[("TITLE", "Mid")], None, 100);
        write_flac(&low, &[("TITLE", "Low")], None, 100);
        write_flac(&hidden_dir, &[("TITLE", "Hid")], None, 100);
        write_flac(&dotfile, &[("TITLE", "Dot")], None, 100);

        let base = ScanSettings::default();
        let all = discover_audio_files(&[root.clone()], &base);
        assert_eq!(all, vec![low.clone(), mid.clone(), top.clone()]);

        let mut non_recursive = base.clone();
        non_recursive.recursive = false;
        assert_eq!(discover_audio_files(&[root.clone()], &non_recursive), vec![top.clone()]);

        let mut depth1 = base.clone();
        depth1.max_depth = 1;
        assert_eq!(discover_audio_files(&[root.clone()], &depth1), vec![top.clone()]);

        let mut depth2 = base.clone();
        depth2.max_depth = 2;
        assert_eq!(
            discover_audio_files(&[root.clone()], &depth2),
            vec![mid.clone(), top.clone()]
        );

        let mut show_hidden = base.clone();
        show_hidden.ignore_hidden = false;
        assert_eq!(discover_audio_files(&[root.clone()], &show_hidden).len(), 5);

        // Duplicate roots are deduplicated.
        assert_eq!(
            discover_audio_files(&[root.clone(), root.clone()], &base).len(),
            3
        );

        // Explicit file root: included even if hidden; non-audio files ignored.
        assert_eq!(discover_audio_files(&[mid.clone()], &base), vec![mid.clone()]);
        assert_eq!(discover_audio_files(&[dotfile], &base).len(), 1);
        let notes = root.join("notes.txt");
        write_bytes(&notes, b"x");
        assert!(discover_audio_files(&[notes], &base).is_empty());
        assert!(discover_audio_files(&[dir.path().join("nope")], &base).is_empty());

        // Symlinked directory is skipped by default but followed when enabled.
        let link_target = dir.path().join("outside");
        let linked = link_target.join("linked.flac");
        write_flac(&linked, &[("TITLE", "Linked")], None, 100);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link_target, root.join("linkdir")).unwrap();
        let default_files = discover_audio_files(&[root.clone()], &base);
        assert!(!default_files.iter().any(|p| p.ends_with("linked.flac")));
        let mut follow = base.clone();
        follow.follow_symlinks = true;
        let followed = discover_audio_files(&[root.clone()], &follow);
        assert!(followed.iter().any(|p| p.ends_with("linked.flac")));
    }

    fn manual_track(
        file: &str,
        album: &str,
        artist: &str,
        album_artist: &str,
        disc: Option<u32>,
        track: Option<u32>,
        title: &str,
        year: Option<u32>,
    ) -> Track {
        let mut t = Track::new(format!("/m/{file}"));
        t.album = album.into();
        t.artist = artist.into();
        t.album_artist = album_artist.into();
        t.disc_no = disc;
        t.track_no = track;
        t.title = title.into();
        t.year = year;
        t
    }

    fn sorted_files(tracks: &mut [Track], sort: LibrarySort, reverse: bool) -> Vec<String> {
        sort_tracks(tracks, sort, reverse);
        tracks
            .iter()
            .map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn sort_semantics_album_disc_track_missing_last_and_other_orders() {
        let base = vec![
            manual_track("a.flac", "alpha", "Zed", "", Some(1), Some(2), "b-side", Some(2020)),
            manual_track("b.flac", "Alpha", "Zed", "", Some(1), Some(1), "a-side", Some(2020)),
            manual_track("c.flac", "alpha", "Amy", "", Some(1), Some(10), "jazz", Some(2019)),
            manual_track("d.flac", "alpha", "Zed", "", Some(1), None, "hidden track", Some(2020)),
            manual_track("e.flac", "alpha", "Zed", "", Some(2), Some(1), "disc two", Some(2020)),
            manual_track("f.flac", "alpha", "Zed", "", None, Some(3), "untagged disc", Some(2020)),
            manual_track("g.flac", "beta", "Amy", "", Some(1), Some(1), "beta one", Some(2018)),
        ];

        // Default album order: album ci -> disc -> track (missing last) -> title ci -> path.
        // Missing disc sorts as 0 before disc 1; missing track sorts last.
        let mut tracks = base.clone();
        let album_order = sorted_files(&mut tracks, LibrarySort::Album, false);
        assert_eq!(
            album_order,
            vec!["f.flac", "b.flac", "a.flac", "c.flac", "d.flac", "e.flac", "g.flac"]
        );

        let mut tracks = base.clone();
        let reversed = sorted_files(&mut tracks, LibrarySort::Album, true);
        assert_eq!(
            reversed,
            vec!["g.flac", "e.flac", "d.flac", "c.flac", "a.flac", "b.flac", "f.flac"]
        );

        let mut tracks = base.clone();
        assert_eq!(
            sorted_files(&mut tracks, LibrarySort::Title, false),
            vec!["b.flac", "a.flac", "g.flac", "e.flac", "d.flac", "c.flac", "f.flac"]
        );

        // Artist -> album -> disc -> track -> title -> path.
        let mut tracks = base.clone();
        assert_eq!(
            sorted_files(&mut tracks, LibrarySort::Artist, false),
            vec!["c.flac", "g.flac", "f.flac", "b.flac", "a.flac", "d.flac", "e.flac"]
        );

        let mut tracks = base.clone();
        assert_eq!(
            sorted_files(&mut tracks, LibrarySort::Year, false),
            vec!["g.flac", "c.flac", "f.flac", "b.flac", "a.flac", "d.flac", "e.flac"]
        );

        let mut tracks = base.clone();
        assert_eq!(
            sorted_files(&mut tracks, LibrarySort::Path, false),
            vec!["a.flac", "b.flac", "c.flac", "d.flac", "e.flac", "f.flac", "g.flac"]
        );

        // track_no (missing last) -> disc -> album -> title -> path.
        let mut tracks = base.clone();
        assert_eq!(
            sorted_files(&mut tracks, LibrarySort::Track, false),
            vec!["b.flac", "g.flac", "e.flac", "a.flac", "f.flac", "c.flac", "d.flac"]
        );

        // Album artist wins over artist for Artist sort.
        let mut with_aa = vec![
            manual_track("x.flac", "Alb", "Guest", "Various Artists", Some(1), Some(1), "x", None),
            manual_track("y.flac", "Alb", "Zed", "", Some(1), Some(2), "y", None),
        ];
        assert_eq!(
            sorted_files(&mut with_aa, LibrarySort::Artist, false),
            vec!["x.flac", "y.flac"]
        );
    }

    #[test]
    fn scan_does_not_read_embedded_cover_payload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let cover_path = root.join("cover.flac");
        let plain_path = root.join("plain.flac");
        // 200 KB fake picture payload.
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        write_flac(&cover_path, &[("TITLE", "Has Cover")], Some(&payload), 1000);
        write_flac(&plain_path, &[("TITLE", "No Cover")], None, 1000);
        assert!(fs::metadata(&cover_path).unwrap().len() > 200_000);

        let outcome = scan_library(&[root.clone()], &ScanSettings::default());
        assert_eq!(outcome.snapshot.tracks.len(), 2);
        let cover_track = outcome
            .snapshot
            .tracks
            .iter()
            .find(|t| t.path == cover_path)
            .unwrap();
        assert_eq!(cover_track.cover_ref, CoverRef::embedded(cover_path.clone(), 0));
        let plain_track = outcome
            .snapshot
            .tracks
            .iter()
            .find(|t| t.path == plain_path)
            .unwrap();
        assert_eq!(plain_track.cover_ref, CoverRef::None);

        // Only container headers were read (12 + 4 per FLAC block header).
        assert!(
            outcome.stats.cover_probe_bytes <= 64,
            "probe read {} bytes (picture payload is 200000 bytes)",
            outcome.stats.cover_probe_bytes
        );
        // The persisted cache only holds the reference, never picture bytes.
        let json = outcome.cache.to_json().unwrap();
        assert!(json.len() < 4096, "cache unexpectedly large: {}", json.len());
        assert!(json.contains("\"kind\":\"embedded\""));
    }

    #[test]
    fn parallel_extraction_is_deterministic_and_reports_progress() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        for i in 0..24u32 {
            let path = root
                .join(format!("Album {}", i % 4))
                .join(format!("track_{:02}.flac", i));
            let title = format!("Song {:02}", i);
            let artist = format!("Artist {}", i % 3);
            let album = format!("Album {}", i % 4);
            let track_no = (i % 9 + 1).to_string();
            let disc_no = (i % 2 + 1).to_string();
            let pic = if i % 5 == 0 {
                Some(vec![i as u8; 500])
            } else {
                None
            };
            let comments = [
                ("TITLE", title.as_str()),
                ("ARTIST", artist.as_str()),
                ("ALBUM", album.as_str()),
                ("TRACKNUMBER", track_no.as_str()),
                ("DISCNUMBER", disc_no.as_str()),
            ];
            write_flac(&path, &comments, pic.as_deref(), 1000 + i as u64 * 10);
        }

        let mut single = ScanSettings::default();
        single.metadata_threads = 1;
        let one = scan_library(&[root.clone()], &single);
        assert_eq!(one.stats.extracted, 24);
        assert_eq!(one.stats.metadata_threads, 1);
        assert_eq!(one.stats.errors, 0);

        let mut multi = ScanSettings::default();
        multi.metadata_threads = 4;
        let progress: Mutex<Vec<ScanProgress>> = Mutex::new(Vec::new());
        let callback = |event: ScanProgress| progress.lock().unwrap().push(event);
        let many = scan_library_with_progress(&[root.clone()], &multi, None, Some(&callback));
        assert_eq!(many.stats.extracted, 24);
        assert_eq!(many.stats.metadata_threads, 4);
        assert_eq!(many.snapshot, one.snapshot);
        assert_eq!(many.cache, one.cache);
        // 19 files without picture: 12-byte signature + 2 block headers (8);
        // 5 files with picture: 12-byte signature + 3 block headers (12).
        assert_eq!(many.stats.cover_probe_bytes, 19 * 20 + 5 * 24);

        let mut done: Vec<usize> = progress
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.done)
            .collect();
        done.sort_unstable();
        assert_eq!(done, (1..=24).collect::<Vec<_>>());
        assert!(progress.lock().unwrap().iter().all(|p| p.total == 24));
    }

    #[test]
    fn incremental_scan_reuses_cache_and_detects_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let a = root.join("a.flac");
        let b = root.join("b.flac");
        let bad = root.join("bad.mp3");
        write_flac(&a, &[("TITLE", "Alpha"), ("ARTIST", "A"), ("ALBUM", "Alb")], None, 1000);
        write_flac(&b, &[("TITLE", "Beta"), ("ARTIST", "B"), ("ALBUM", "Alb")], None, 2000);
        write_bytes(&bad, b"garbage mp3 bytes");
        let cache_file = dir.path().join("cache").join("index.sqlite");
        let settings = ScanSettings::default();

        // Round 1: cold start, full extraction, cache written.
        let first = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(first.stats.discovered, 3);
        assert_eq!(first.stats.extracted, 3);
        assert_eq!(first.stats.reused, 0);
        assert_eq!(first.stats.errors, 1);
        assert!(cache_file.is_file());
        let cached = load_cached_snapshot(&cache_file).expect("cache should load");
        assert_eq!(cached, first.snapshot);

        // Round 2 (simulated restart): cached snapshot is immediately available
        // and the incremental scan only reuses entries.
        assert_eq!(load_cached_snapshot(&cache_file), Some(first.snapshot.clone()));
        let second = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(second.stats.discovered, 3);
        assert_eq!(second.stats.reused, 3);
        assert_eq!(second.stats.extracted, 0);
        assert_eq!(second.stats.removed, 0);
        assert_eq!(second.stats.cover_probe_bytes, 0);
        assert_eq!(second.stats.loose_cover_lookups, 0);
        assert_eq!(second.snapshot, first.snapshot);
        assert_eq!(second.cache, first.cache);

        // Size/content change on a.flac -> only that file is re-extracted.
        write_flac(
            &a,
            &[("TITLE", "Alpha Renamed"), ("ARTIST", "A"), ("ALBUM", "Alb")],
            None,
            1500,
        );
        let third = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(third.stats.reused, 2);
        assert_eq!(third.stats.extracted, 1);
        let track_a = third.snapshot.find_by_path(&a).unwrap();
        assert_eq!(track_a.title, "Alpha Renamed");
        assert_eq!(track_a.duration_ms, 1500);
        let reloaded = IndexCache::load(&cache_file).into_cache();
        assert_eq!(reloaded.snapshot(), third.snapshot);

        // mtime-only change on b.flac (content/size unchanged) -> re-extracted.
        set_mtime(&b, 1_900_000_000);
        let fourth = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(fourth.stats.reused, 2);
        assert_eq!(fourth.stats.extracted, 1);
        assert_eq!(fourth.stats.removed, 0);
        let track_b = fourth.snapshot.find_by_path(&b).unwrap();
        assert_eq!(track_b.title, "Beta");
        let reloaded = IndexCache::load(&cache_file).into_cache();
        let b_fp = FileFingerprint::from_metadata(&fs::metadata(&b).unwrap());
        assert_eq!(reloaded.entry_for(&b).unwrap().fingerprint, b_fp);
        assert!(b_fp.mtime_ns >= 1_900_000_000i64 * 1_000_000_000i64);

        // Deleting a file drops it from the snapshot and counts as removed.
        fs::remove_file(&bad).unwrap();
        let fifth = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(fifth.stats.discovered, 2);
        assert_eq!(fifth.stats.reused, 2);
        assert_eq!(fifth.stats.extracted, 0);
        assert_eq!(fifth.stats.removed, 1);
        assert_eq!(fifth.snapshot.len(), 2);
        assert!(fifth.snapshot.find_by_path(&bad).is_none());
        assert_eq!(fifth.stats.errors, 0);
    }

    #[test]
    fn index_cache_disabled_never_reads_or_writes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let a = root.join("a.flac");
        write_flac(&a, &[("TITLE", "Alpha")], None, 1000);
        write_flac(&root.join("b.flac"), &[("TITLE", "Beta")], None, 1000);
        let cache_file = dir.path().join("index.sqlite");

        let settings = ScanSettings::default();
        let first = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(first.stats.extracted, 2);
        let before = fs::read(&cache_file).unwrap();

        // Same cache file, but index_cache = false: must neither read (would
        // reuse 2) nor write (bytes stay identical), even if files changed.
        write_flac(&a, &[("TITLE", "Changed")], None, 1000);
        let mut disabled = ScanSettings::default();
        disabled.index_cache = false;
        let off = scan_and_cache(&[root.clone()], &disabled, Some(&cache_file), None);
        assert_eq!(off.stats.discovered, 2);
        assert_eq!(off.stats.reused, 0);
        assert_eq!(off.stats.extracted, 2);
        assert_eq!(fs::read(&cache_file).unwrap(), before);
        assert_eq!(
            off.snapshot.find_by_path(&a).unwrap().title,
            "Changed"
        );

        // No cache path at all with caching enabled also works (in-memory only).
        let no_file = scan_and_cache(&[root.clone()], &settings, None, None);
        assert_eq!(no_file.stats.extracted, 2);
    }

    #[test]
    fn corrupt_or_incompatible_cache_is_ignored_and_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        write_flac(&root.join("a.flac"), &[("TITLE", "Alpha")], None, 1000);
        let cache_file = dir.path().join("index.sqlite");
        let settings = ScanSettings::default();

        // Corrupt JSON: startup ignores it, scan rebuilds from scratch.
        fs::write(&cache_file, b"{ this is not json").unwrap();
        assert!(matches!(IndexCache::load(&cache_file), CacheLoad::Corrupt(_)));
        assert!(load_cached_snapshot(&cache_file).is_none());
        let first = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(first.stats.extracted, 1);
        assert_eq!(first.stats.reused, 0);
        assert!(matches!(IndexCache::load(&cache_file), CacheLoad::Loaded(_)));
        let second = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(second.stats.reused, 1);
        assert_eq!(second.stats.extracted, 0);

        // Wrong schema version is also ignored and rebuilt.
        fs::write(&cache_file, r#"{"schema_version":42,"roots":[],"tracks":[]}"#).unwrap();
        assert!(load_cached_snapshot(&cache_file).is_none());
        let third = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(third.stats.reused, 0);
        assert_eq!(third.stats.extracted, 1);
        let fourth = scan_and_cache(&[root.clone()], &settings, Some(&cache_file), None);
        assert_eq!(fourth.stats.reused, 1);
    }

    #[test]
    fn scan_handles_missing_roots_and_partial_overlaps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        let a = root.join("a.flac");
        let b = root.join("b.flac");
        write_flac(&a, &[("TITLE", "A"), ("ALBUM", "Alb"), ("TRACKNUMBER", "1")], None, 100);
        write_flac(&b, &[("TITLE", "B"), ("ALBUM", "Alb"), ("TRACKNUMBER", "2")], None, 100);

        let missing = dir.path().join("does-not-exist");
        let empty = scan_library(&[missing.clone()], &ScanSettings::default());
        assert_eq!(empty.stats.discovered, 0);
        assert!(empty.snapshot.is_empty());
        assert_eq!(empty.cache.roots, vec![missing]);

        // Overlapping roots deduplicate roots and files.
        let outcome = scan_library(&[root.clone(), root.clone(), a.clone()], &ScanSettings::default());
        assert_eq!(outcome.snapshot.roots, vec![root.clone()]);
        assert_eq!(outcome.snapshot.len(), 2);

        // Previous cache entries from a narrower root are reported removed when
        // the new root set no longer discovers them.
        let narrow = scan_library(&[b.clone()], &ScanSettings::default());
        let wide = incremental_scan(&[root.clone()], &ScanSettings::default(), &narrow.cache);
        assert_eq!(wide.stats.discovered, 2);
        assert_eq!(wide.stats.reused, 1);
        assert_eq!(wide.stats.extracted, 1);
        assert_eq!(wide.stats.removed, 0);
        let back = incremental_scan(&[b.clone()], &ScanSettings::default(), &wide.cache);
        assert_eq!(back.stats.discovered, 1);
        assert_eq!(back.stats.reused, 1);
        assert_eq!(back.stats.removed, 1);
        assert_eq!(back.snapshot.len(), 1);
    }

    #[test]
    fn diff_snapshots_reports_added_removed_changed() {
        let mut a = Track::new("/m/a.flac").with_title("A");
        a.duration_ms = 10;
        let mut b = Track::new("/m/b.flac").with_title("B");
        b.duration_ms = 20;
        let old = vec![a.clone(), b.clone()];

        let c = Track::new("/m/c.flac").with_title("C");
        let mut b2 = b.clone();
        b2.title = "B (remastered)".into();
        let new = vec![b2, c.clone()];

        let diff = diff_snapshots(&old, &new);
        assert_eq!(diff.added, vec![PathBuf::from("/m/c.flac")]);
        assert_eq!(diff.removed, vec![PathBuf::from("/m/a.flac")]);
        assert_eq!(diff.changed, vec![PathBuf::from("/m/b.flac")]);

        assert_eq!(diff_snapshots(&old, &old), LibraryDiff::default());
    }

    #[test]
    fn scan_and_cache_uses_paths_index_cache_location() {
        let home = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::from_home(home.path());
        let root = home.path().join("music");
        write_flac(&root.join("a.flac"), &[("TITLE", "A")], None, 100);
        let cache = paths.index_cache();
        assert_eq!(cache, home.path().join(".cache/ym/ymp/index.sqlite"));
        let settings = ScanSettings::default();

        let first = scan_and_cache(&[root.clone()], &settings, Some(&cache), None);
        assert_eq!(first.stats.extracted, 1);
        assert!(cache.is_file());
        let immediate = load_cached_snapshot(&cache).expect("cached snapshot for startup");
        assert_eq!(immediate.tracks.len(), 1);
        assert_eq!(immediate.tracks[0].title, "A");

        let second = scan_and_cache(&[root.clone()], &settings, Some(&cache), None);
        assert_eq!(second.stats.reused, 1);
        assert_eq!(second.stats.extracted, 0);
        assert_eq!(second.snapshot, first.snapshot);
    }

    #[test]
    fn auto_threads_are_bounded() {
        let mut settings = ScanSettings::default();
        settings.metadata_threads = 0;
        let auto = settings.effective_threads();
        assert!((1..=MAX_AUTO_METADATA_THREADS).contains(&auto));
        settings.metadata_threads = 3;
        assert_eq!(settings.effective_threads(), 3);
        let mut cfg = LibraryConfig::default();
        cfg.metadata_threads = 500;
        assert_eq!(ScanSettings::from_config(&cfg).metadata_threads, 64);
    }
}
