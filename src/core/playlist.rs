//! M3U / M3U8 playlists (docs/ymp.md 4.2, YMP-OPS-06).
//!
//! - UTF-8 extended M3U: #EXTINF title/duration are written; reading tolerates
//!   missing/odd #EXTINF lines, BOM, CRLF and unknown # directives.
//! - Relative entries resolve against the directory of the .m3u/.m3u8 file.
//! - Missing files are skipped and counted (LoadedPlaylist::missing).
//! - Playlists live under Paths::playlists_dir(); names are validated so a
//!   request can never escape that directory (no separators, no "..", no
//!   hidden names).

use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::core::track::{LibrarySnapshot, Track};

/// Extension used when saving playlists.
pub const PLAYLIST_EXTENSION: &str = "m3u8";
/// Directory name under the ymp config root.
pub const PLAYLIST_DIR_NAME: &str = "playlists";
const MAX_PLAYLIST_NAME_LEN: usize = 200;

/// One playlist entry: path plus optional #EXTINF metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub path: PathBuf,
    pub title: Option<String>,
    pub duration_ms: Option<u64>,
}

impl PlaylistEntry {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            title: None,
            duration_ms: None,
        }
    }

    /// Build an entry from a queue/library track (title + duration for #EXTINF).
    pub fn from_track(track: &Track) -> Self {
        Self {
            path: track.path.clone(),
            title: Some(track.display_title()),
            duration_ms: if track.duration_ms > 0 {
                Some(track.duration_ms)
            } else {
                None
            },
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        let title = title.into();
        if !title.trim().is_empty() {
            self.title = Some(title);
        }
        self
    }

    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }

    fn display_title(&self) -> String {
        match self.title.as_deref().map(str::trim) {
            Some(title) if !title.is_empty() => title.to_string(),
            _ => self
                .path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }
}

/// A playlist loaded from disk: existing entries plus skipped missing paths.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadedPlaylist {
    pub name: String,
    pub file: PathBuf,
    /// Entries whose files exist on disk, in playlist order.
    pub entries: Vec<PlaylistEntry>,
    /// Entry paths that did not exist (skipped, in playlist order).
    pub missing: Vec<PathBuf>,
}

impl LoadedPlaylist {
    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Queue tracks for this playlist: library metadata is reused when the
    /// path is in the snapshot, otherwise a minimal track is synthesized from
    /// #EXTINF / the file stem.
    pub fn to_tracks(&self, snapshot: &LibrarySnapshot) -> Vec<Track> {
        self.entries
            .iter()
            .map(|entry| match snapshot.find_by_path(&entry.path) {
                Some(track) => track.clone(),
                None => {
                    let mut track = Track::new(entry.path.clone());
                    track.title = entry.display_title();
                    track.duration_ms = entry.duration_ms.unwrap_or(0);
                    track
                }
            })
            .collect()
    }
}

/// Playlist file listed in the playlists directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistInfo {
    /// Display name (file stem).
    pub name: String,
    pub file: PathBuf,
}

/// Errors from playlist helpers.
#[derive(Debug)]
pub enum PlaylistError {
    InvalidName(String),
    NotFound(PathBuf),
    Exists(PathBuf),
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for PlaylistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(name) => write!(f, "invalid playlist name {name:?}"),
            Self::NotFound(path) => write!(f, "playlist not found: {}", path.display()),
            Self::Exists(path) => write!(f, "playlist already exists: {}", path.display()),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

impl std::error::Error for PlaylistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(path: &Path, source: io::Error) -> PlaylistError {
    PlaylistError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Validate a user-supplied playlist name and return the safe base name
/// (without extension). Rejects path separators, "..", hidden names, control
/// characters, colons and overlong names so the result is always a single
/// normal path component inside the playlist directory.
pub fn sanitize_playlist_name(name: &str) -> Result<String, PlaylistError> {
    let invalid = || PlaylistError::InvalidName(name.to_string());
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(invalid());
    }
    let lower = trimmed.to_ascii_lowercase();
    let base = if lower.ends_with(".m3u8") {
        &trimmed[..trimmed.len() - 5]
    } else if lower.ends_with(".m3u") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    };
    let base = base.trim();
    if base.is_empty() || base == "." || base == ".." {
        return Err(invalid());
    }
    if base.starts_with('.') {
        return Err(invalid());
    }
    if base.len() > MAX_PLAYLIST_NAME_LEN {
        return Err(invalid());
    }
    for ch in base.chars() {
        if ch == '/' || ch == '\\' || ch == ':' || ch == '\0' || ch.is_control() {
            return Err(invalid());
        }
    }
    let mut components = Path::new(base).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(base.to_string()),
        _ => Err(invalid()),
    }
}

/// Canonical (save) path for a playlist: dir/[base].m3u8.
pub fn playlist_file(dir: &Path, name: &str) -> Result<PathBuf, PlaylistError> {
    let base = sanitize_playlist_name(name)?;
    Ok(dir.join(format!("{base}.{PLAYLIST_EXTENSION}")))
}

/// Resolve an existing playlist by name, trying .m3u8 then .m3u when no
/// extension is given (and the stated extension when one is given).
pub fn find_playlist_file(dir: &Path, name: &str) -> Result<PathBuf, PlaylistError> {
    let raw = name.trim();
    let base = sanitize_playlist_name(raw)?;
    let lower = raw.to_ascii_lowercase();
    let candidates: Vec<PathBuf> = if lower.ends_with(".m3u8") {
        vec![dir.join(format!("{base}.m3u8"))]
    } else if lower.ends_with(".m3u") {
        vec![dir.join(format!("{base}.m3u"))]
    } else {
        vec![
            dir.join(format!("{base}.m3u8")),
            dir.join(format!("{base}.m3u")),
        ]
    };
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    Err(PlaylistError::NotFound(candidates[0].clone()))
}

fn strip_prefix_ignore_ascii_case<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    if line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&line[prefix.len()..])
    } else {
        None
    }
}

fn parse_extinf_duration(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let seconds: f64 = trimmed.parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Some((seconds * 1000.0).round() as u64)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_entry_path(line: &str, base_dir: &Path) -> PathBuf {
    let raw = PathBuf::from(line);
    if raw.is_absolute() {
        normalize_lexical(&raw)
    } else {
        normalize_lexical(&base_dir.join(raw))
    }
}

/// Parse UTF-8 M3U text into entries (no existence filtering). Relative paths
/// are resolved against base_dir.
pub fn parse_m3u(content: &str, base_dir: &Path) -> Vec<PlaylistEntry> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut entries: Vec<PlaylistEntry> = Vec::new();
    let mut pending_title: Option<String> = None;
    let mut pending_duration: Option<u64> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(rest) = strip_prefix_ignore_ascii_case(line, "#EXTINF:") {
                let (duration_part, title_part) = match rest.find(',') {
                    Some(index) => (&rest[..index], Some(&rest[index + 1..])),
                    None => (rest, None),
                };
                pending_duration = parse_extinf_duration(duration_part);
                pending_title = title_part
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
            }
            // All other directives (#EXTM3U, #EXTGRP, comments, #PLAYLIST) are ignored.
            continue;
        }
        let path = resolve_entry_path(line, base_dir);
        entries.push(PlaylistEntry {
            path,
            title: pending_title.take(),
            duration_ms: pending_duration.take(),
        });
    }
    entries
}

/// Serialize entries as UTF-8 extended M3U (#EXTM3U + #EXTINF title/duration).
pub fn format_m3u8(name: &str, entries: &[PlaylistEntry]) -> String {
    let mut out = String::new();
    out.push_str("#EXTM3U\n");
    let clean_name = name.replace(['\n', '\r'], " ");
    out.push_str(&format!("#PLAYLIST:{clean_name}\n"));
    for entry in entries {
        let duration = match entry.duration_ms {
            Some(ms) => (ms.saturating_add(500) / 1000).to_string(),
            None => "-1".to_string(),
        };
        let title = entry.display_title().replace(['\n', '\r'], " ");
        out.push_str(&format!("#EXTINF:{duration},{title}\n"));
        out.push_str(&format!("{}\n", entry.path.to_string_lossy()));
    }
    out
}

/// Load a playlist file: parse, resolve relative paths against its directory,
/// keep existing files and collect missing paths separately.
pub fn load_playlist_file(file: &Path) -> Result<LoadedPlaylist, PlaylistError> {
    if !file.is_file() {
        return Err(PlaylistError::NotFound(file.to_path_buf()));
    }
    let bytes = fs::read(file).map_err(|e| io_err(file, e))?;
    let content = String::from_utf8_lossy(&bytes);
    let base_dir = match file.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parsed = parse_m3u(&content, base_dir);

    let mut entries = Vec::new();
    let mut missing = Vec::new();
    for entry in parsed {
        if entry.path.is_file() {
            entries.push(entry);
        } else {
            missing.push(entry.path);
        }
    }
    let name = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(LoadedPlaylist {
        name,
        file: file.to_path_buf(),
        entries,
        missing,
    })
}

/// Load a playlist by name from the playlists directory.
pub fn load_playlist(dir: &Path, name: &str) -> Result<LoadedPlaylist, PlaylistError> {
    let file = find_playlist_file(dir, name)?;
    load_playlist_file(&file)
}

/// List playlist files (.m3u8 / .m3u) in the directory, sorted by name.
/// A missing directory yields an empty list.
pub fn list_playlists(dir: &Path) -> io::Result<Vec<PlaylistInfo>> {
    let read_dir = match fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut out = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.starts_with('.') {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext != "m3u8" && ext != "m3u" {
            continue;
        }
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push(PlaylistInfo { name, file: path });
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.file.cmp(&b.file))
    });
    Ok(out)
}

/// Save entries as [dir]/[base].m3u8. Fails with Exists when the file exists
/// and force is false; creates the directory and writes atomically otherwise.
pub fn save_playlist(
    dir: &Path,
    name: &str,
    entries: &[PlaylistEntry],
    force: bool,
) -> Result<PathBuf, PlaylistError> {
    let base = sanitize_playlist_name(name)?;
    let target = dir.join(format!("{base}.{PLAYLIST_EXTENSION}"));
    if target.exists() && !force {
        return Err(PlaylistError::Exists(target));
    }
    fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let content = format_m3u8(&base, entries);
    let tmp = dir.join(format!(".{base}.{}.tmp", std::process::id()));
    if let Err(err) = fs::write(&tmp, content.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(&tmp, err));
    }
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(&target, err));
    }
    Ok(target)
}

/// Format a loaded playlist for "ymp playlist show".
pub fn format_loaded_playlist(loaded: &LoadedPlaylist) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} ({} tracks)\n",
        loaded.name,
        loaded.entries.len()
    ));
    for (index, entry) in loaded.entries.iter().enumerate() {
        let duration = entry
            .duration_ms
            .map(format_mmss)
            .unwrap_or_else(|| "--:--".to_string());
        out.push_str(&format!(
            "{:>3}. {} [{}]\n     {}\n",
            index + 1,
            entry.display_title(),
            duration,
            entry.path.display()
        ));
    }
    if !loaded.missing.is_empty() {
        out.push_str(&format!(
            "{} missing file(s) skipped:\n",
            loaded.missing.len()
        ));
        for path in &loaded.missing {
            out.push_str(&format!("  - {}\n", path.display()));
        }
    }
    out
}

fn format_mmss(ms: u64) -> String {
    let total_seconds = ms / 1000;
    format!("{:02}:{:02}", total_seconds / 60, total_seconds % 60)
}

/// Show a playlist by name as human-readable text (entries + missing count).
pub fn show_playlist(dir: &Path, name: &str) -> Result<String, PlaylistError> {
    let loaded = load_playlist(dir, name)?;
    Ok(format_loaded_playlist(&loaded))
}

/// Remove a playlist by name; returns the removed file path.
pub fn remove_playlist(dir: &Path, name: &str) -> Result<PathBuf, PlaylistError> {
    let file = find_playlist_file(dir, name)?;
    fs::remove_file(&file).map_err(|e| io_err(&file, e))?;
    Ok(file)
}

/// Rename a playlist inside the directory. Refuses to overwrite an existing
/// target unless overwrite is true.
pub fn rename_playlist(
    dir: &Path,
    from: &str,
    to: &str,
    overwrite: bool,
) -> Result<PathBuf, PlaylistError> {
    let source = find_playlist_file(dir, from)?;
    let target_base = sanitize_playlist_name(to)?;
    let target = dir.join(format!("{target_base}.{PLAYLIST_EXTENSION}"));
    if source == target {
        return Ok(target);
    }
    if target.exists() && !overwrite {
        return Err(PlaylistError::Exists(target));
    }
    fs::rename(&source, &target).map_err(|e| io_err(&target, e))?;
    Ok(target)
}

/// Build entries from tracks (queue or library) for saving.
pub fn entries_from_tracks(tracks: &[Track]) -> Vec<PlaylistEntry> {
    tracks.iter().map(PlaylistEntry::from_track).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"audio bytes").unwrap();
    }

    #[test]
    fn sanitize_rejects_traversal_and_accepts_safe_names() {
        assert_eq!(sanitize_playlist_name("我的歌单").unwrap(), "我的歌单");
        assert_eq!(sanitize_playlist_name("mix-2024_v2").unwrap(), "mix-2024_v2");
        assert_eq!(sanitize_playlist_name("list.m3u8").unwrap(), "list");
        assert_eq!(sanitize_playlist_name("list.M3U").unwrap(), "list");
        assert_eq!(sanitize_playlist_name("  padded  ").unwrap(), "padded");
        assert_eq!(sanitize_playlist_name("a.b").unwrap(), "a.b");

        let long = "x".repeat(MAX_PLAYLIST_NAME_LEN + 1);
        let bad_names = [
            "",
            "   ",
            ".",
            "..",
            "../evil",
            "a/b",
            "a\\b",
            ".hidden",
            "a:b",
            "bad\0name",
            "line\nbreak",
            ".m3u8",
            long.as_str(),
        ];
        for name in bad_names {
            assert!(
                matches!(sanitize_playlist_name(name), Err(PlaylistError::InvalidName(_))),
                "name {name:?} must be rejected"
            );
        }

        let dir = Path::new("/config/playlists");
        assert_eq!(
            playlist_file(dir, "ok").unwrap(),
            PathBuf::from("/config/playlists/ok.m3u8")
        );
        assert!(matches!(
            playlist_file(dir, "../evil"),
            Err(PlaylistError::InvalidName(_))
        ));
        assert!(matches!(
            find_playlist_file(dir, "a/b"),
            Err(PlaylistError::InvalidName(_))
        ));
    }

    #[test]
    fn save_and_load_roundtrip_with_unicode_paths() {
        let dir = tempfile::tempdir().unwrap();
        let playlists = dir.path().join("playlists");
        let music = dir.path().join("音乐").join("专辑");
        let first = music.join("01 歌曲.flac");
        let second = music.join("02 歌曲.flac");
        write_file(&first);
        write_file(&second);

        let entries = vec![
            PlaylistEntry::new(&first)
                .with_title("第一首")
                .with_duration_ms(215_000),
            PlaylistEntry::new(&second).with_title("第二首"),
        ];
        let file = save_playlist(&playlists, "我的歌单", &entries, false).unwrap();
        assert_eq!(file, playlists.join("我的歌单.m3u8"));

        let content = fs::read_to_string(&file).unwrap();
        assert!(content.starts_with("#EXTM3U\n"));
        assert!(content.contains("#PLAYLIST:我的歌单\n"));
        assert!(content.contains("#EXTINF:215,第一首\n"));
        assert!(content.contains("#EXTINF:-1,第二首\n"));
        assert!(content.contains(&first.to_string_lossy().into_owned()));
        assert!(content.contains(&second.to_string_lossy().into_owned()));

        let loaded = load_playlist(&playlists, "我的歌单").unwrap();
        assert_eq!(loaded.name, "我的歌单");
        assert_eq!(loaded.file, file);
        assert_eq!(loaded.entries, entries);
        assert!(loaded.missing.is_empty());
        assert_eq!(loaded.missing_count(), 0);
        assert_eq!(loaded.len(), 2);
        assert!(!loaded.is_empty());

        // Loading with the explicit extension works too.
        let explicit = load_playlist(&playlists, "我的歌单.m3u8").unwrap();
        assert_eq!(explicit.entries, entries);

        // to_tracks with an empty snapshot synthesizes from EXTINF/stem.
        let synthesized = loaded.to_tracks(&LibrarySnapshot::default());
        assert_eq!(synthesized.len(), 2);
        assert_eq!(synthesized[0].path, first);
        assert_eq!(synthesized[0].title, "第一首");
        assert_eq!(synthesized[0].duration_ms, 215_000);
        assert!(synthesized[0].is_playable());
        assert_eq!(synthesized[1].title, "第二首");
        assert_eq!(synthesized[1].duration_ms, 0);

        // to_tracks reuses library metadata when the path is in the snapshot.
        let mut lib_track = Track::new(&first).with_title("库内标题");
        lib_track.artist = "歌手".into();
        lib_track.album = "专辑".into();
        lib_track.duration_ms = 200_000;
        let snapshot = LibrarySnapshot::new(vec![music.clone()], vec![lib_track.clone()]);
        let from_lib = loaded.to_tracks(&snapshot);
        assert_eq!(from_lib[0], lib_track);
        assert_eq!(from_lib[1].title, "第二首");

        // Entries built from tracks round-trip through save + load.
        let track_entries = entries_from_tracks(&from_lib);
        assert_eq!(track_entries[0].title.as_deref(), Some("库内标题"));
        assert_eq!(track_entries[0].duration_ms, Some(200_000));
    }

    #[test]
    fn save_creates_missing_directory_and_writes_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("playlists");
        let file = save_playlist(&nested, "cheap", &[], false).unwrap();
        assert!(file.is_file());
        let content = fs::read_to_string(&file).unwrap();
        assert_eq!(content, "#EXTM3U\n#PLAYLIST:cheap\n");
        let loaded = load_playlist(&nested, "cheap").unwrap();
        assert!(loaded.entries.is_empty());
        assert!(loaded.is_empty());
    }

    #[test]
    fn relative_paths_resolve_against_playlist_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let music = root.join("music");
        let playlists = root.join("playlists");
        let song = music.join("中文 歌.flac");
        write_file(&song);
        fs::create_dir_all(&playlists).unwrap();
        let m3u = playlists.join("rel.m3u8");
        fs::write(
            &m3u,
            "#EXTM3U\r\n#EXTINF:12.5,相对路径歌曲\r\n../music/中文 歌.flac\r\n# a comment\r\nrelative_missing.flac\r\n",
        )
        .unwrap();

        let loaded = load_playlist(&playlists, "rel").unwrap();
        assert_eq!(loaded.entries.len(), 1);
        let entry = &loaded.entries[0];
        assert_eq!(entry.path, song);
        assert_eq!(entry.title.as_deref(), Some("相对路径歌曲"));
        assert_eq!(entry.duration_ms, Some(12_500));
        assert_eq!(loaded.missing, vec![playlists.join("relative_missing.flac")]);

        // Same-directory relative entry and ./ prefix.
        fs::write(
            playlists.join("same.m3u"),
            "./../music/中文 歌.flac\n",
        )
        .unwrap();
        let loaded = load_playlist(&playlists, "same").unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].path, song);
        assert_eq!(loaded.entries[0].title, None);
        assert_eq!(loaded.entries[0].duration_ms, None);
    }

    #[test]
    fn missing_files_are_skipped_counted_and_shown() {
        let dir = tempfile::tempdir().unwrap();
        let playlists = dir.path().join("playlists");
        fs::create_dir_all(&playlists).unwrap();
        let existing = dir.path().join("here.flac");
        write_file(&existing);
        let missing_abs = dir.path().join("gone-abs.flac");
        fs::write(
            playlists.join("mix.m3u8"),
            format!(
                "#EXTM3U\n#EXTINF:90,Here\n{}\n#EXTINF:10,Gone One\nmissing-one.flac\n{}\n#EXTINF:20,Gone Two\n../gone-two.flac\n",
                existing.display(),
                missing_abs.display()
            ),
        )
        .unwrap();

        let loaded = load_playlist(&playlists, "mix").unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].path, existing);
        assert_eq!(loaded.entries[0].title.as_deref(), Some("Here"));
        assert_eq!(loaded.entries[0].duration_ms, Some(90_000));
        assert_eq!(loaded.missing_count(), 3);
        assert_eq!(
            loaded.missing,
            vec![
                playlists.join("missing-one.flac"),
                missing_abs,
                dir.path().join("gone-two.flac"),
            ]
        );

        let tracks = loaded.to_tracks(&LibrarySnapshot::default());
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Here");

        let shown = show_playlist(&playlists, "mix").unwrap();
        assert!(shown.contains("mix (1 tracks)"));
        assert!(shown.contains("1. Here [01:30]"));
        assert!(shown.contains("3 missing file(s) skipped:"));
        assert!(shown.contains("missing-one.flac"));
    }

    #[test]
    fn extinf_parsing_is_tolerant() {
        let dir = tempfile::tempdir().unwrap();
        let playlists = dir.path();
        for name in ["a.flac", "b.flac", "c.flac", "d.flac", "e.flac", "f.flac"] {
            write_file(&playlists.join(name));
        }
        let content = "\u{feff}#EXTM3U\r\n#EXTINF:notanumber,Bad Duration\r\na.flac\r\n#EXTINF:255\r\nb.flac\r\n#EXTINF:12.5,With,Comma\r\nc.flac\r\n#EXTINF:-1,Negative\r\nd.flac\r\n#EXTGRP:Some Group\r\ne.flac\r\n#EXTINF:7,\r\nf.flac\r\n";
        let entries = parse_m3u(content, playlists);
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].title.as_deref(), Some("Bad Duration"));
        assert_eq!(entries[0].duration_ms, None);
        assert_eq!(entries[1].title, None);
        assert_eq!(entries[1].duration_ms, Some(255_000));
        assert_eq!(entries[2].title.as_deref(), Some("With,Comma"));
        assert_eq!(entries[2].duration_ms, Some(12_500));
        assert_eq!(entries[3].title.as_deref(), Some("Negative"));
        assert_eq!(entries[3].duration_ms, None);
        assert_eq!(entries[4].title, None);
        assert_eq!(entries[4].duration_ms, None);
        assert_eq!(entries[5].title, None);
        assert_eq!(entries[5].duration_ms, Some(7_000));
    }

    #[test]
    fn overwrite_requires_force_and_rename_helpers_work() {
        let dir = tempfile::tempdir().unwrap();
        let playlists = dir.path().join("playlists");
        let song = dir.path().join("song.flac");
        write_file(&song);
        let entries = vec![PlaylistEntry::new(&song).with_title("Song")];

        save_playlist(&playlists, "mix", &entries, false).unwrap();
        match save_playlist(&playlists, "mix", &[], false) {
            Err(PlaylistError::Exists(path)) => assert_eq!(path, playlists.join("mix.m3u8")),
            other => panic!("expected Exists, got {other:?}"),
        }
        // Overwrite with force.
        save_playlist(&playlists, "mix", &[], true).unwrap();
        assert!(load_playlist(&playlists, "mix").unwrap().entries.is_empty());
        save_playlist(&playlists, "mix", &entries, true).unwrap();
        assert_eq!(load_playlist(&playlists, "mix").unwrap().entries, entries);

        // Rename to a new name.
        let renamed = rename_playlist(&playlists, "mix", "renamed", false).unwrap();
        assert_eq!(renamed, playlists.join("renamed.m3u8"));
        assert!(!playlists.join("mix.m3u8").exists());
        assert_eq!(load_playlist(&playlists, "renamed").unwrap().entries, entries);

        // Rename onto an existing playlist requires overwrite.
        let other_entries = vec![PlaylistEntry::new(dir.path().join("other.flac"))];
        save_playlist(&playlists, "other", &other_entries, false).unwrap();
        match rename_playlist(&playlists, "renamed", "other", false) {
            Err(PlaylistError::Exists(path)) => assert_eq!(path, playlists.join("other.m3u8")),
            other => panic!("expected Exists, got {other:?}"),
        }
        rename_playlist(&playlists, "renamed", "other", true).unwrap();
        assert!(!playlists.join("renamed.m3u8").exists());
        assert_eq!(load_playlist(&playlists, "other").unwrap().entries, entries);

        // No-op rename to itself.
        assert_eq!(
            rename_playlist(&playlists, "other", "other.m3u8", false).unwrap(),
            playlists.join("other.m3u8")
        );
        assert!(matches!(
            rename_playlist(&playlists, "missing", "x", false),
            Err(PlaylistError::NotFound(_))
        ));
        assert!(matches!(
            rename_playlist(&playlists, "other", "../escape", true),
            Err(PlaylistError::InvalidName(_))
        ));
    }

    #[test]
    fn list_and_remove_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let playlists = dir.path().join("playlists");
        fs::create_dir_all(&playlists).unwrap();
        fs::write(playlists.join("foo.m3u8"), "#EXTM3U\n").unwrap();
        fs::write(playlists.join("Bar.m3u"), "#EXTM3U\n").unwrap();
        fs::write(playlists.join(".hidden.m3u8"), "#EXTM3U\n").unwrap();
        fs::write(playlists.join("notes.txt"), "x").unwrap();
        fs::create_dir_all(playlists.join("subdir.m3u8")).unwrap();

        let listed = list_playlists(&playlists).unwrap();
        let names: Vec<&str> = listed.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Bar", "foo"]);
        assert_eq!(listed[0].file, playlists.join("Bar.m3u"));
        assert_eq!(listed[1].file, playlists.join("foo.m3u8"));

        // Unknown extension-less name resolves .m3u too.
        assert_eq!(load_playlist(&playlists, "Bar").unwrap().name, "Bar");

        let removed = remove_playlist(&playlists, "foo").unwrap();
        assert_eq!(removed, playlists.join("foo.m3u8"));
        assert!(!playlists.join("foo.m3u8").exists());
        assert!(matches!(
            remove_playlist(&playlists, "foo"),
            Err(PlaylistError::NotFound(_))
        ));
        assert!(matches!(
            remove_playlist(&playlists, "../foo"),
            Err(PlaylistError::InvalidName(_))
        ));
        assert!(matches!(
            show_playlist(&playlists, "nope"),
            Err(PlaylistError::NotFound(_))
        ));

        // Listing a missing directory is not an error.
        assert!(list_playlists(&dir.path().join("absent")).unwrap().is_empty());
    }

    #[test]
    fn helpers_work_with_paths_playlists_dir() {
        let home = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::from_home(home.path());
        let dir = paths.playlists_dir();
        assert_eq!(dir, home.path().join(".config/ym/ymp/playlists"));
        assert!(list_playlists(&dir).unwrap().is_empty());

        let file = save_playlist(&dir, "from_paths", &[], true).unwrap();
        assert!(file.starts_with(&dir));
        assert_eq!(file, dir.join("from_paths.m3u8"));
        let listed = list_playlists(&dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "from_paths");
        assert!(show_playlist(&dir, "from_paths").unwrap().contains("from_paths (0 tracks)"));
        remove_playlist(&dir, "from_paths").unwrap();
        assert!(list_playlists(&dir).unwrap().is_empty());
    }

    #[test]
    fn error_display_mentions_the_path_or_name() {
        let err = PlaylistError::InvalidName("../x".into());
        assert!(err.to_string().contains("../x"));
        let err = PlaylistError::NotFound(PathBuf::from("/p/x.m3u8"));
        assert!(err.to_string().contains("/p/x.m3u8"));
        let err = PlaylistError::Exists(PathBuf::from("/p/x.m3u8"));
        assert!(err.to_string().contains("/p/x.m3u8"));
    }
}
