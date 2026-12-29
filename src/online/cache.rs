//! Cache and download storage for the NetEase online provider.
//!
//! Layout below `cache_dir`:
//! ```text
//! netease/
//!   audio/<track_id>/<quality>.<ext>   cached audio (keyed by requested tier)
//!   audio/<track_id>/meta.json         restore metadata (never cookie / signed URL)
//!   covers/<track_id>.<ext>
//!   covers/playlists/<playlist_id>.<ext>  cached playlist cover images
//!   lyrics/<track_id>.json             raw lyric payload + basic metadata
//!   tmp/.part.<pid>.<unique>           temporary files for atomic writes
//! ```
//! Layout below `download_dir`:
//! ```text
//! netease/<artist>/<album>/<disc>-<track> <title>.<ext>
//! netease/<artist>/<album>/cover.<ext>     (optional sidecar)
//! netease/<artist>/<album>/<same stem>.lrc (optional lyric sidecar)
//! netease/.tmp/.part.<pid>.<unique>        (atomic download temp files)
//! ```
//! Clearing the cache never touches `downloads/` and clearing downloads never
//! touches the local library.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::parse::{now_ms, unique_suffix};
use super::types::*;

pub const AUDIO_META_FILE: &str = "meta.json";
pub const AUDIO_META_VERSION: u32 = 1;
pub const LYRIC_CACHE_VERSION: u32 = 1;

fn storage(detail: impl Into<String>) -> ProviderError {
    ProviderError::Storage {
        detail: detail.into(),
    }
}

fn io_detail(context: &str, err: &std::io::Error) -> ProviderError {
    ProviderError::Storage {
        detail: format!("{context} ({})", err.kind()),
    }
}

fn normalize_ext(ext: &str) -> String {
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

/// Whether an extension is one of the cover image formats we store.
pub fn is_image_ext(ext: &str) -> bool {
    matches!(normalize_ext(ext).as_str(), "jpg" | "png" | "webp" | "gif")
}

/// Sniff a cover image extension from its magic bytes.
pub fn sniff_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

/// Infer a cover image extension (canonical: `jpg`, `png`, `webp`, `gif`).
///
/// Priority: magic bytes, then `Content-Type`, then the URL *path* extension.
/// URL query/fragment parameters (for example NetEase's `?param=64y64`) are
/// ignored so they can never influence the stored file type.
pub fn infer_image_ext(
    bytes: &[u8],
    content_type: Option<&str>,
    url: &str,
) -> Option<&'static str> {
    if let Some(ext) = sniff_image_ext(bytes) {
        return Some(ext);
    }
    if let Some(content_type) = content_type {
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match mime.as_str() {
            "image/jpeg" | "image/jpg" => return Some("jpg"),
            "image/png" => return Some("png"),
            "image/webp" => return Some("webp"),
            "image/gif" => return Some("gif"),
            _ => {}
        }
        // Text/markup content types are rejected outright instead of falling
        // back to the URL suffix (an HTML error page must never be cached as
        // a .jpg cover).
        if mime.starts_with("text/")
            || mime.contains("html")
            || mime.contains("xml")
            || mime.contains("json")
            || mime.contains("javascript")
        {
            return None;
        }
    }
    // Reject obvious text/markup payloads before trusting the URL suffix.
    let Some(head) = bytes.iter().position(|byte| !byte.is_ascii_whitespace()) else {
        return None;
    };
    if matches!(bytes[head], b'<' | b'{' | b'[') {
        return None;
    }
    if bytes
        .iter()
        .all(|byte| byte.is_ascii_graphic() || byte.is_ascii_whitespace())
    {
        return None;
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    let file = path.rsplit('/').next().unwrap_or("");
    let ext = file.rsplit_once('.')?.1.trim().to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => Some("jpg"),
        "png" => Some("png"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        _ => None,
    }
}

/// Metadata for `path` without following a final symlink.
fn file_type_no_follow(path: &Path) -> Option<fs::FileType> {
    fs::symlink_metadata(path).ok().map(|meta| meta.file_type())
}

/// True only when `path` itself is a real directory (a symlink to a directory
/// is a link, not a directory).
fn is_real_dir(path: &Path) -> bool {
    file_type_no_follow(path).is_some_and(|file_type| file_type.is_dir())
}

/// Entries of a real directory; empty for missing paths and symlinked dirs.
fn read_dir_real(dir: &Path) -> Vec<fs::DirEntry> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    fs::read_dir(dir)
        .map(|entries| entries.flatten().collect())
        .unwrap_or_default()
}

/// Find a non-empty regular image file named `<prefix><ext>` directly inside
/// `dir`. Symlinks and nested directories are ignored.
fn find_image_with_prefix(dir: &Path, prefix: &str) -> Option<(PathBuf, String)> {
    let entries = read_dir_real(dir);
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(ext) = name.strip_prefix(prefix) else {
            continue;
        };
        if ext.contains('.') || !is_image_ext(ext) {
            continue;
        }
        match fs::symlink_metadata(entry.path()) {
            Ok(meta) if meta.file_type().is_file() && meta.len() > 0 => {
                candidates.push((entry.path(), normalize_ext(ext)));
            }
            _ => {}
        }
    }
    candidates.sort();
    candidates.into_iter().next()
}

/// Provider-owned cache layout (`<cache_dir>/netease`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheLayout {
    root: PathBuf,
}

impl CacheLayout {
    pub fn new(cache_dir: &Path) -> Self {
        Self {
            root: cache_dir.join("netease"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn audio_root(&self) -> PathBuf {
        self.root.join("audio")
    }

    pub fn audio_dir(&self, track_id: i64) -> PathBuf {
        self.audio_root().join(track_id.to_string())
    }

    pub fn audio_path(&self, track_id: i64, quality: Quality, ext: &str) -> PathBuf {
        self.audio_dir(track_id)
            .join(format!("{}.{}", quality.as_str(), normalize_ext(ext)))
    }

    pub fn audio_meta_path(&self, track_id: i64) -> PathBuf {
        self.audio_dir(track_id).join(AUDIO_META_FILE)
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.root.join("covers")
    }

    pub fn cover_path(&self, track_id: i64, ext: &str) -> PathBuf {
        self.covers_dir()
            .join(format!("{}.{}", track_id, normalize_ext(ext)))
    }

    /// Find an existing cached cover for `track_id` (any known image ext).
    /// Symlinked entries are ignored (never treated as a cache hit).
    pub fn find_cover(&self, track_id: i64) -> Option<(PathBuf, String)> {
        let prefix = format!("{track_id}.");
        find_image_with_prefix(&self.covers_dir(), &prefix)
    }

    /// Directory for playlist cover images (`covers/playlists`).
    pub fn playlist_covers_dir(&self) -> PathBuf {
        self.covers_dir().join("playlists")
    }

    /// Cached playlist cover path `covers/playlists/<playlist_id>.<ext>`.
    pub fn playlist_cover_path(&self, playlist_id: i64, ext: &str) -> PathBuf {
        self.playlist_covers_dir()
            .join(format!("{}.{}", playlist_id, normalize_ext(ext)))
    }

    /// Find an existing cached playlist cover (any known image ext).
    /// Symlinked entries are ignored (never treated as a cache hit).
    pub fn find_playlist_cover(&self, playlist_id: i64) -> Option<(PathBuf, String)> {
        let prefix = format!("{playlist_id}.");
        find_image_with_prefix(&self.playlist_covers_dir(), &prefix)
    }

    pub fn lyrics_dir(&self) -> PathBuf {
        self.root.join("lyrics")
    }

    pub fn lyric_path(&self, track_id: i64) -> PathBuf {
        self.lyrics_dir().join(format!("{track_id}.json"))
    }

    /// Temporary directory for cache `.part` files (`cache/netease/tmp`).
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// Legacy temp directory (`cache/tmp`, shown in earlier docs).
    pub fn legacy_tmp_dir(&self) -> Option<PathBuf> {
        self.root.parent().map(|parent| parent.join("tmp"))
    }
}

/// Sanitize a single path component (artist, album, title).
///
/// Replaces filesystem-reserved characters and control characters, collapses
/// whitespace, trims trailing dots, limits to 100 characters and falls back to
/// `fallback` when nothing usable remains.
pub fn sanitize_component(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(160));
    let mut count = 0usize;
    let mut last_space = false;
    for ch in raw.trim().chars() {
        if count >= 100 {
            break;
        }
        let replaced = if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            '_'
        } else if ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if replaced == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(replaced);
        count += 1;
    }
    let trimmed = out.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return fallback.to_string();
    }
    trimmed.to_string()
}

/// Choose a non-colliding path: `stem.ext`, then `stem (2).ext`, `stem (3).ext`...
pub fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let clean_ext = normalize_ext(ext);
    let first = dir.join(format!("{stem}.{clean_ext}"));
    if !first.exists() {
        return first;
    }
    for counter in 2..=9999u32 {
        let candidate = dir.join(format!("{stem} ({counter}).{clean_ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem} ({}).{}", now_ms(), clean_ext))
}

/// Provider-owned downloads layout (`<download_dir>/netease`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadLayout {
    root: PathBuf,
}

impl DownloadLayout {
    pub fn new(download_dir: &Path) -> Self {
        Self {
            root: download_dir.join("netease"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Hidden temp directory inside `downloads/netease` (same filesystem so
    /// rename into artist/album directories stays atomic).
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join(".tmp")
    }

    pub fn artist_dir(&self, artist: &str) -> PathBuf {
        self.root
            .join(sanitize_component(artist, "Unknown Artist"))
    }

    pub fn album_dir(&self, artist: &str, album: &str) -> PathBuf {
        self.artist_dir(artist)
            .join(sanitize_component(album, "Unknown Album"))
    }

    /// `01-03 Title` (disc/track zero padded to two digits).
    pub fn track_file_stem(&self, disc_no: Option<u32>, track_no: Option<u32>, title: &str) -> String {
        let disc = disc_no.unwrap_or(1).max(1);
        let track = track_no.unwrap_or(0);
        format!(
            "{:02}-{:02} {}",
            disc,
            track,
            sanitize_component(title, "Unknown Title")
        )
    }

    /// Final unique destination path for a downloaded track.
    pub fn track_path(
        &self,
        artist: &str,
        album: &str,
        disc_no: Option<u32>,
        track_no: Option<u32>,
        title: &str,
        ext: &str,
    ) -> PathBuf {
        let dir = self.album_dir(artist, album);
        let stem = self.track_file_stem(disc_no, track_no, title);
        unique_path(&dir, &stem, ext)
    }

    /// Sidecar lyric path: same stem as the audio file with `.lrc` extension.
    pub fn lyric_sidecar_path(audio_path: &Path) -> PathBuf {
        audio_path.with_extension("lrc")
    }

    /// Sidecar cover path (`cover.<ext>`).
    pub fn cover_sidecar_path(album_dir: &Path, ext: &str) -> PathBuf {
        album_dir.join(format!("cover.{}", normalize_ext(ext)))
    }
}

// ---------------------------------------------------------------------------
// Atomic temporary files
// ---------------------------------------------------------------------------

/// A temporary `.part` file that is removed on drop unless [`PartFile::finish`]
/// moves it atomically into its final destination.
pub struct PartFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    armed: bool,
}

impl PartFile {
    /// Create `.part.<pid>.<unique>` inside `dir` (created if missing).
    pub fn create_in(dir: &Path) -> Result<Self, ProviderError> {
        fs::create_dir_all(dir).map_err(|err| io_detail("could not create temporary directory", &err))?;
        let name = format!(".part.{}.{}", std::process::id(), unique_suffix());
        let path = dir.join(name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| io_detail("could not create temporary file", &err))?;
        Ok(Self {
            path,
            file: Some(file),
            written: 0,
            armed: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), ProviderError> {
        let Some(file) = self.file.as_mut() else {
            return Err(storage("temporary file was already finished"));
        };
        file.write_all(bytes)
            .map_err(|err| io_detail("could not write temporary file", &err))?;
        self.written = self.written.saturating_add(bytes.len() as u64);
        Ok(())
    }

    /// Flush + fsync, validate non-empty and optional expected size, then
    /// rename over `final_path`. Any failure keeps the guard armed so the temp
    /// file is deleted on drop; the previous destination file stays intact.
    pub fn finish(mut self, final_path: &Path, expected_size: Option<u64>) -> Result<u64, ProviderError> {
        if self.written == 0 {
            return Err(storage("refusing to store an empty file"));
        }
        if let Some(expected) = expected_size {
            if expected > 0 && self.written != expected {
                return Err(storage(format!(
                    "size mismatch: expected {expected} bytes, got {}",
                    self.written
                )));
            }
        }
        if let Some(file) = self.file.take() {
            file.sync_all()
                .map_err(|err| io_detail("could not flush temporary file", &err))?;
        }
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| io_detail("could not create destination directory", &err))?;
        }
        fs::rename(&self.path, final_path)
            .map_err(|err| io_detail("could not move file into place", &err))?;
        self.armed = false;
        Ok(self.written)
    }

    /// Explicitly discard the temporary file.
    pub fn abandon(mut self) {
        self.armed = false;
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if self.armed {
            self.file.take();
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Write a small file atomically via a `.part` temp file in the same directory.
pub fn write_atomic(final_path: &Path, bytes: &[u8], expected_size: Option<u64>) -> Result<u64, ProviderError> {
    let Some(parent) = final_path.parent() else {
        return Err(storage("invalid destination path"));
    };
    let mut part = PartFile::create_in(parent)?;
    part.write_all(bytes)?;
    part.finish(final_path, expected_size)
}

// ---------------------------------------------------------------------------
// Audio metadata / lookup
// ---------------------------------------------------------------------------

/// `meta.json` for a cached track. Never stores cookies or signed audio URLs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioCacheMeta {
    pub version: u32,
    pub track_id: i64,
    pub requested_quality: Quality,
    /// Actual level string from the API.
    pub level: String,
    pub actual_quality: Option<Quality>,
    pub file_type: String,
    /// File name only (no directory components), e.g. `hires.flac`.
    pub file_name: String,
    pub br: u64,
    pub size: u64,
    pub downgraded: bool,
    pub trial: bool,
    /// Offline restore metadata (public fields only; `cover_url` is a plain CDN URL).
    #[serde(default)]
    pub track: Option<OnlineTrack>,
    pub cached_at_ms: i64,
}

fn is_safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && Path::new(name).file_name() == Some(OsStr::new(name))
}

fn touch(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Read `audio/<track_id>/meta.json`, tolerating missing/corrupt files.
pub fn read_audio_meta(cache: &CacheLayout, track_id: i64) -> Option<AudioCacheMeta> {
    let raw = fs::read_to_string(cache.audio_meta_path(track_id)).ok()?;
    let meta: AudioCacheMeta = serde_json::from_str(&raw).ok()?;
    if meta.version != AUDIO_META_VERSION || meta.track_id != track_id {
        return None;
    }
    if !is_safe_file_name(&meta.file_name) {
        return None;
    }
    Some(meta)
}

/// Atomically write `audio/<track_id>/meta.json`.
pub fn write_audio_meta(cache: &CacheLayout, meta: &AudioCacheMeta) -> Result<(), ProviderError> {
    let json = serde_json::to_string_pretty(meta).map_err(|_| storage("could not encode cache metadata"))?;
    let mut part = PartFile::create_in(&cache.tmp_dir())?;
    part.write_all(json.as_bytes())?;
    part.write_all(b"\n")?;
    part.finish(&cache.audio_meta_path(meta.track_id), None)?;
    Ok(())
}

/// Build a full [`AudioCacheMeta`] from resolved stream information.
pub fn build_audio_meta(
    track_id: i64,
    source: &AudioSource,
    track: Option<OnlineTrack>,
) -> AudioCacheMeta {
    AudioCacheMeta {
        version: AUDIO_META_VERSION,
        track_id,
        requested_quality: source.requested,
        level: source.level.clone(),
        actual_quality: source.actual_quality,
        file_type: source.file_type.clone(),
        file_name: format!("{}.{}", source.requested.as_str(), source.file_type),
        br: source.br,
        size: source.size,
        downgraded: source.downgraded,
        trial: source.trial,
        track,
        cached_at_ms: now_ms(),
    }
}

/// Look up cached audio for `(track_id, requested quality)`.
///
/// First checks `meta.json`; when metadata is missing/corrupt it falls back to
/// scanning `audio/<track_id>/<quality>.<ext>` so a valid file is still usable.
/// Access timestamps are refreshed (best effort) to support LRU-ish eviction.
pub fn lookup_audio(cache: &CacheLayout, track_id: i64, quality: Quality) -> Option<CachedAudio> {
    let dir = cache.audio_dir(track_id);
    if !is_real_dir(&dir) {
        return None;
    }
    if let Some(meta) = read_audio_meta(cache, track_id) {
        if meta.requested_quality == quality && meta.file_type == meta.file_type.trim().to_ascii_lowercase() {
            let path = dir.join(&meta.file_name);
            if let Ok(file_meta) = fs::symlink_metadata(&path) {
                if file_meta.file_type().is_file() && file_meta.len() > 0 {
                    touch(&path);
                    touch(&cache.audio_meta_path(track_id));
                    return Some(CachedAudio {
                        track_id,
                        requested: quality,
                        level: meta.level,
                        actual_quality: meta.actual_quality,
                        file_type: meta.file_type,
                        path,
                        size: file_meta.len(),
                        br: meta.br,
                        cache_hit: true,
                        downgraded: meta.downgraded,
                        trial: meta.trial,
                    });
                }
            }
        }
    }
    let entries = read_dir_real(&dir);
    let mut found: Vec<(PathBuf, String, u64)> = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if stem != quality.as_str() {
            continue;
        }
        let Ok(ext_norm) = super::quality::normalize_file_type(ext) else {
            continue;
        };
        let Ok(file_meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !file_meta.file_type().is_file() || file_meta.len() == 0 {
            continue;
        }
        found.push((entry.path(), ext_norm, file_meta.len()));
    }
    found.sort();
    let (path, file_type, size) = found.into_iter().next()?;
    touch(&path);
    Some(CachedAudio {
        track_id,
        requested: quality,
        level: quality.as_str().to_string(),
        actual_quality: None,
        file_type,
        path,
        size,
        br: 0,
        cache_hit: true,
        downgraded: false,
        trial: false,
    })
}

// ---------------------------------------------------------------------------
// Lyrics cache
// ---------------------------------------------------------------------------

/// `lyrics/<track_id>.json`: raw lyric payload plus basic metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricCacheFile {
    pub version: u32,
    pub track_id: i64,
    pub fetched_at_ms: i64,
    pub payload: LyricPayload,
}

/// Read cached lyrics for `track_id`, or `None` when absent/corrupt.
pub fn load_cached_lyrics(cache: &CacheLayout, track_id: i64) -> Option<LyricPayload> {
    let raw = fs::read_to_string(cache.lyric_path(track_id)).ok()?;
    let file: LyricCacheFile = serde_json::from_str(&raw).ok()?;
    if file.version != LYRIC_CACHE_VERSION || file.track_id != track_id {
        return None;
    }
    // An all-empty payload is a transient miss, never a cache hit: callers
    // must be able to retry the network (for example with `refresh: false`).
    if file.payload.is_empty() {
        return None;
    }
    Some(file.payload)
}

/// Atomically write `lyrics/<track_id>.json`.
pub fn write_cached_lyrics(
    cache: &CacheLayout,
    track_id: i64,
    payload: &LyricPayload,
) -> Result<(), ProviderError> {
    let file = LyricCacheFile {
        version: LYRIC_CACHE_VERSION,
        track_id,
        fetched_at_ms: now_ms(),
        payload: payload.clone(),
    };
    let json = serde_json::to_string_pretty(&file).map_err(|_| storage("could not encode lyric cache"))?;
    let mut part = PartFile::create_in(&cache.tmp_dir())?;
    part.write_all(json.as_bytes())?;
    part.write_all(b"\n")?;
    part.finish(&cache.lyric_path(track_id), None)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Covers
// ---------------------------------------------------------------------------

/// Atomically store cover bytes at `covers/<track_id>.<ext>` (via `tmp/`).
pub fn store_cover(
    cache: &CacheLayout,
    track_id: i64,
    ext: &str,
    bytes: &[u8],
) -> Result<(PathBuf, u64), ProviderError> {
    if bytes.is_empty() {
        return Err(storage("refusing to store an empty cover"));
    }
    let final_path = cache.cover_path(track_id, ext);
    let mut part = PartFile::create_in(&cache.tmp_dir())?;
    part.write_all(bytes)?;
    let written = part.finish(&final_path, Some(bytes.len() as u64))?;
    // Drop stale variants of the same cover (for example an old .png after
    // the server started returning .jpg).
    let prefix = format!("{track_id}.");
    if let Ok(entries) = fs::read_dir(cache.covers_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == final_path {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&prefix) && !name[prefix.len()..].contains('.') {
                let _ = fs::remove_file(path);
            }
        }
    }
    Ok((final_path, written))
}

/// Atomically store playlist cover bytes at `covers/playlists/<playlist_id>.<ext>`
/// (via `tmp/`, same atomic temp-file + rename rules as [`store_cover`]).
pub fn store_playlist_cover(
    cache: &CacheLayout,
    playlist_id: i64,
    ext: &str,
    bytes: &[u8],
) -> Result<(PathBuf, u64), ProviderError> {
    if bytes.is_empty() {
        return Err(storage("refusing to store an empty playlist cover"));
    }
    let final_path = cache.playlist_cover_path(playlist_id, ext);
    let mut part = PartFile::create_in(&cache.tmp_dir())?;
    part.write_all(bytes)?;
    let written = part.finish(&final_path, Some(bytes.len() as u64))?;
    // Drop stale variants of the same playlist cover (for example an old .png
    // after the server started returning .jpg).
    let prefix = format!("{playlist_id}.");
    for entry in read_dir_real(&cache.playlist_covers_dir()) {
        let path = entry.path();
        if path == final_path {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && !name[prefix.len()..].contains('.') {
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.file_type().is_file() {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
    Ok((final_path, written))
}

// ---------------------------------------------------------------------------
// `.part` orphan handling and cleanup
// ---------------------------------------------------------------------------

/// Parse the pid out of `.part.<pid>.<...>`.
pub fn part_file_pid(file_name: &str) -> Option<u32> {
    let rest = file_name.strip_prefix(".part.")?;
    let pid = rest.split('.').next()?;
    pid.parse::<u32>().ok()
}

/// Whether a process id is alive. On non-Unix platforms this conservatively
/// reports `true` so `.part` files are only removed by age.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// True when a `.part.*` file is an orphan that can be deleted.
pub fn is_orphan_part(file_name: &str, mtime: Option<SystemTime>, now: SystemTime) -> bool {
    if !file_name.starts_with(".part.") {
        return false;
    }
    match part_file_pid(file_name) {
        Some(pid) if pid == std::process::id() => false,
        Some(pid) if pid > 0 => !is_pid_alive(pid),
        _ => mtime
            .and_then(|time| now.duration_since(time).ok())
            .map(|age| age > Duration::from_secs(3600))
            .unwrap_or(true),
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    // Never follow symlinks: links are neither counted nor descended into.
    for entry in read_dir_real(path) {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let file_type = meta.file_type();
        if file_type.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else if file_type.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Bytes currently used by audio, covers and lyrics (excluding `tmp/`).
pub fn cache_usage_bytes(cache: &CacheLayout) -> u64 {
    dir_size(&cache.audio_root())
        .saturating_add(dir_size(&cache.covers_dir()))
        .saturating_add(dir_size(&cache.lyrics_dir()))
}

fn prune_empty_dirs(dir: &Path) {
    // Only real subdirectories are pruned; symlinks are never followed.
    for entry in read_dir_real(dir) {
        let path = entry.path();
        if is_real_dir(&path) {
            prune_empty_dirs(&path);
            let _ = fs::remove_dir(&path);
        }
    }
}

#[derive(Debug, Clone)]
struct SweepUnit {
    /// Files owned exclusively by this unit (safe to remove with the unit).
    paths: Vec<PathBuf>,
    /// `meta.json` shared by every quality cached for the track; removed only
    /// once no other audio file remains in the track directory.
    shared_meta: Option<PathBuf>,
    bytes: u64,
    mtime: SystemTime,
    protected: bool,
}

fn track_id_from_file_stem(name: &str) -> Option<i64> {
    let stem = name.split('.').next()?;
    stem.parse::<i64>().ok().filter(|id| *id > 0)
}

/// Whether a real directory still holds audio files (ignoring `meta.json`,
/// `.part.*` files and symlinks).
fn track_has_audio_files(dir: &Path) -> bool {
    read_dir_real(dir).into_iter().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == AUDIO_META_FILE || name.starts_with(".part.") {
            return false;
        }
        fs::symlink_metadata(entry.path())
            .map(|meta| meta.file_type().is_file())
            .unwrap_or(false)
    })
}

/// Collect every regular file directly inside `dir` as one sweep unit.
/// Symlinks and nested directories are ignored. Protection follows the numeric
/// file stem (track id for audio/cover/lyric entries, playlist id for playlist
/// covers) exactly like the track-cover rule.
fn collect_file_units(dir: &Path, protected: &HashSet<i64>, units: &mut Vec<SweepUnit>) {
    for entry in read_dir_real(dir) {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_protected = track_id_from_file_stem(&name).is_some_and(|id| protected.contains(&id));
        units.push(SweepUnit {
            paths: vec![entry.path()],
            shared_meta: None,
            bytes: meta.len(),
            mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            protected: is_protected,
        });
    }
}

fn collect_cache_units(cache: &CacheLayout, protected: &HashSet<i64>) -> Vec<SweepUnit> {
    let mut units = Vec::new();
    let mut audio_dirs: Vec<(i64, PathBuf)> = Vec::new();
    for entry in read_dir_real(&cache.audio_root()) {
        let path = entry.path();
        if !is_real_dir(&path) {
            continue;
        }
        let Some(track_id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<i64>().ok())
        else {
            continue;
        };
        audio_dirs.push((track_id, path));
    }
    audio_dirs.sort_by_key(|(id, _)| *id);
    for (track_id, dir) in audio_dirs {
        let meta_path = dir.join(AUDIO_META_FILE);
        let meta_len = fs::symlink_metadata(&meta_path)
            .ok()
            .filter(|meta| meta.file_type().is_file())
            .map(|meta| meta.len())
            .unwrap_or(0);
        let is_protected = protected.contains(&track_id);
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        for entry in read_dir_real(&dir) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == AUDIO_META_FILE || name.starts_with(".part.") {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            files.push((
                entry.path(),
                meta.len(),
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            ));
        }
        for (path, size, mtime) in files {
            units.push(SweepUnit {
                paths: vec![path],
                shared_meta: Some(meta_path.clone()),
                bytes: size.saturating_add(meta_len),
                mtime,
                protected: is_protected,
            });
        }
    }
    // Track covers live directly in covers/; playlist covers live in the
    // covers/playlists/ subdirectory and must follow the same eviction and
    // protection rules. Nested directories are not swept as single files.
    collect_file_units(&cache.covers_dir(), protected, &mut units);
    collect_file_units(&cache.playlist_covers_dir(), protected, &mut units);
    collect_file_units(&cache.lyrics_dir(), protected, &mut units);
    units
}

fn remove_unit(unit: &SweepUnit) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    for path in &unit.paths {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_file() && fs::remove_file(path).is_ok() {
            files += 1;
            bytes = bytes.saturating_add(meta.len());
        }
    }
    if let Some(meta_path) = &unit.shared_meta {
        // `meta.json` is shared across qualities of one track: keep it while
        // another audio file remains, remove it together with the last one.
        let other_audio = meta_path.parent().is_some_and(track_has_audio_files);
        if !other_audio {
            if let Ok(meta) = fs::symlink_metadata(meta_path) {
                if meta.file_type().is_file() && fs::remove_file(meta_path).is_ok() {
                    files += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    (files, bytes)
}

fn sweep_tmp_dirs(cache: &CacheLayout, now: SystemTime, remove_all_but_live: bool, report: &mut SweepReport) {
    let mut dirs = vec![cache.tmp_dir()];
    if let Some(legacy) = cache.legacy_tmp_dir() {
        if legacy != cache.tmp_dir() {
            dirs.push(legacy);
        }
    }
    for dir in dirs {
        for entry in read_dir_real(&dir) {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_part = name.starts_with(".part.");
            if is_part {
                let orphan = is_orphan_part(&name, meta.modified().ok(), now);
                if !orphan {
                    report.skipped_active_files += 1;
                    report.skipped_active_bytes = report.skipped_active_bytes.saturating_add(meta.len());
                    continue;
                }
            } else if !remove_all_but_live {
                continue;
            }
            if fs::remove_file(entry.path()).is_ok() {
                report.removed_files += 1;
                report.removed_bytes = report.removed_bytes.saturating_add(meta.len());
            }
        }
    }
}

/// Evict cache entries according to `settings.cache_max_age_days` and
/// `settings.cache_max_mb`, and remove orphan `.part` files.
///
/// Files belonging to `protected_tracks` (in-flight playback/downloads) are
/// never removed. Eviction order is oldest mtime first; removing an audio file
/// also removes its `meta.json` and empty track directory.
pub fn cleanup_cache(
    cache: &CacheLayout,
    settings: &OnlineSettings,
    protected_tracks: &HashSet<i64>,
    now: SystemTime,
) -> Result<SweepReport, ProviderError> {
    let mut report = SweepReport::default();
    // A missing or symlinked cache root is never traversed.
    if !is_real_dir(cache.root()) {
        return Ok(report);
    }

    sweep_tmp_dirs(cache, now, false, &mut report);

    let mut units = collect_cache_units(cache, protected_tracks);
    let max_age = Duration::from_secs(settings.cache_max_age_days.saturating_mul(24 * 3600));
    let mut kept: Vec<SweepUnit> = Vec::new();
    for unit in units.drain(..) {
        if unit.protected {
            report.skipped_active_files += 1;
            report.skipped_active_bytes = report.skipped_active_bytes.saturating_add(unit.bytes);
            kept.push(unit);
            continue;
        }
        let expired = settings.cache_max_age_days > 0
            && now
                .duration_since(unit.mtime)
                .map(|age| age > max_age)
                .unwrap_or(false);
        if expired {
            let (files, bytes) = remove_unit(&unit);
            report.removed_files += files;
            report.removed_bytes = report.removed_bytes.saturating_add(bytes);
        } else {
            kept.push(unit);
        }
    }

    let max_bytes = settings.cache_max_mb.saturating_mul(1024 * 1024);
    if max_bytes > 0 {
        let mut total = cache_usage_bytes(cache);
        if total > max_bytes {
            kept.sort_by_key(|unit| unit.mtime);
            let mut index = 0usize;
            while total > max_bytes && index < kept.len() {
                if kept[index].protected {
                    index += 1;
                    continue;
                }
                let (files, bytes) = remove_unit(&kept[index]);
                report.removed_files += files;
                report.removed_bytes = report.removed_bytes.saturating_add(bytes);
                total = total.saturating_sub(bytes);
                kept.remove(index);
            }
        }
    }

    prune_empty_dirs(&cache.audio_root());
    report.remaining_bytes = cache_usage_bytes(cache);
    Ok(report)
}

/// Remove everything under `cache/netease` except `protected_tracks` and live
/// `.part` files. Never touches `downloads/`.
pub fn clear_cache(cache: &CacheLayout, protected_tracks: &HashSet<i64>, now: SystemTime) -> SweepReport {
    let mut report = SweepReport::default();
    // A missing or symlinked cache root is never traversed.
    if !is_real_dir(cache.root()) {
        return report;
    }

    sweep_tmp_dirs(cache, now, true, &mut report);

    for entry in read_dir_real(&cache.audio_root()) {
        let path = entry.path();
        // Symlinked track directories are skipped, never descended into.
        if !is_real_dir(&path) {
            continue;
        }
        let track_id = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<i64>().ok());
        let protect = track_id.is_some_and(|id| protected_tracks.contains(&id));
        for file in read_dir_real(&path) {
            let Ok(file_meta) = fs::symlink_metadata(file.path()) else {
                continue;
            };
            // Only regular files are removed; symlinks are left untouched.
            if !file_meta.file_type().is_file() {
                continue;
            }
            if protect {
                report.skipped_active_files += 1;
                report.skipped_active_bytes = report.skipped_active_bytes.saturating_add(file_meta.len());
                continue;
            }
            if fs::remove_file(file.path()).is_ok() {
                report.removed_files += 1;
                report.removed_bytes = report.removed_bytes.saturating_add(file_meta.len());
            }
        }
    }

    for dir in [
        cache.covers_dir(),
        cache.playlist_covers_dir(),
        cache.lyrics_dir(),
    ] {
        for entry in read_dir_real(&dir) {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let protected = track_id_from_file_stem(&name).is_some_and(|id| protected_tracks.contains(&id));
            if protected {
                report.skipped_active_files += 1;
                report.skipped_active_bytes = report.skipped_active_bytes.saturating_add(meta.len());
                continue;
            }
            if fs::remove_file(entry.path()).is_ok() {
                report.removed_files += 1;
                report.removed_bytes = report.removed_bytes.saturating_add(meta.len());
            }
        }
    }

    prune_empty_dirs(cache.root());
    report.remaining_bytes = cache_usage_bytes(cache);
    report
}

/// Remove everything under `downloads/netease` except files inside
/// `protected_dirs` (album directories of active downloads) and live `.part`
/// temp files. Callers must have obtained explicit user confirmation.
pub fn clear_downloads(root: &Path, protected_dirs: &[PathBuf], now: SystemTime) -> SweepReport {
    let mut report = SweepReport::default();
    // A missing or symlinked downloads root is never traversed.
    if !is_real_dir(root) {
        return report;
    }
    let tmp = root.join(".tmp");
    let mut live_tmp_files: Vec<PathBuf> = Vec::new();
    for entry in read_dir_real(&tmp) {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".part.") && !is_orphan_part(&name, meta.modified().ok(), now) {
            report.skipped_active_files += 1;
            report.skipped_active_bytes = report.skipped_active_bytes.saturating_add(meta.len());
            live_tmp_files.push(entry.path());
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            report.removed_files += 1;
            report.removed_bytes = report.removed_bytes.saturating_add(meta.len());
        }
    }
    clear_download_tree(root, root, protected_dirs, &mut report);
    for file in live_tmp_files {
        let _ = file;
    }
    let _ = fs::remove_dir(&tmp);
    report.remaining_bytes = dir_size(root);
    report
}

fn clear_download_tree(root: &Path, dir: &Path, protected: &[PathBuf], report: &mut SweepReport) {
    for entry in read_dir_real(dir) {
        let path = entry.path();
        if dir == root && entry.file_name() == ".tmp" {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            // Never follow links or delete their targets: a symlink inside
            // downloads must not let clearing escape into external files/dirs.
            continue;
        }
        if file_type.is_dir() {
            clear_download_tree(root, &path, protected, report);
            let _ = fs::remove_dir(&path);
        } else if file_type.is_file() {
            let protected_file = protected.iter().any(|p| path == *p || path.starts_with(p));
            if protected_file {
                report.skipped_active_files += 1;
                report.skipped_active_bytes = report.skipped_active_bytes.saturating_add(meta.len());
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                report.removed_files += 1;
                report.removed_bytes = report.removed_bytes.saturating_add(meta.len());
            }
        }
    }
}

/// Recursively copy helper for tests is not needed; `write_atomic` covers files.
#[allow(dead_code)]
fn _unused_file_marker(_: &File) {}
