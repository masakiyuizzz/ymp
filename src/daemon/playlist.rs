//! Playlist files under Paths::playlists_dir() (UTF-8 extended M3U8).
//! Pure helpers: the actor supplies the existence check and track metadata.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::Track;
use super::fsutil::write_atomic;
use super::protocol::{
    ErrorCode, PlaylistDetail, PlaylistEntry, PlaylistInfo, RpcError,
};

/// Raw entry parsed from an M3U8 file (before existence checking).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawPlaylistEntry {
    pub path: String,
    pub title: Option<String>,
    pub duration_ms: Option<u64>,
}

/// Validate a playlist name and resolve it to <dir>/<name>.m3u8. A trailing
/// .m3u8 is accepted; path separators and dot-only names are rejected.
pub fn playlist_path(dir: &Path, name: &str) -> Result<PathBuf, RpcError> {
    let trimmed = name.trim();
    let stem = trimmed.strip_suffix(".m3u8").unwrap_or(trimmed);
    if stem.is_empty()
        || stem.len() > 128
        || stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains('\0')
    {
        return Err(RpcError::new(
            ErrorCode::InvalidArgument,
            format!("invalid playlist name {name:?}"),
        ));
    }
    Ok(dir.join(format!("{stem}.m3u8")))
}

fn display_name(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Parse M3U8 text. Relative paths resolve against base_dir. #EXTINF lines
/// attach their title/duration to the following path line; unknown comment
/// lines are ignored.
pub fn parse_entries(content: &str, base_dir: &Path) -> Vec<RawPlaylistEntry> {
    let mut out = Vec::new();
    let mut pending_title: Option<String> = None;
    let mut pending_duration: Option<u64> = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let (dur_part, title_part) = rest.split_once(',').unwrap_or((rest, ""));
            pending_duration = dur_part
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|s| (s * 1000.0).round() as u64);
            let title = title_part.trim();
            pending_title = if title.is_empty() {
                None
            } else {
                Some(title.to_string())
            };
        } else if line.starts_with('#') {
            continue;
        } else if crate::core::track_source::is_remote_uri(line) {
            // Remote provider URIs (`online://...`) are stored verbatim; they
            // are never joined against the playlist directory as a relative
            // filesystem path.
            out.push(RawPlaylistEntry {
                path: line.to_string(),
                title: pending_title.take(),
                duration_ms: pending_duration.take(),
            });
        } else {
            let raw = Path::new(line);
            let abs = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                base_dir.join(raw)
            };
            out.push(RawPlaylistEntry {
                path: abs.to_string_lossy().into_owned(),
                title: pending_title.take(),
                duration_ms: pending_duration.take(),
            });
        }
    }
    out
}

/// List playlist files in dir (sorted by name), tolerant of unreadable files.
pub fn list_playlists(dir: &Path) -> Vec<PlaylistInfo> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("m3u8") {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let content = fs::read_to_string(&path).unwrap_or_default();
        let base = path.parent().unwrap_or(dir);
        let parsed = parse_entries(&content, base);
        out.push(PlaylistInfo {
            name: display_name(&path),
            entries: parsed.len(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Read one playlist and decorate entries with existence information.
pub fn read_playlist(
    dir: &Path,
    name: &str,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<PlaylistDetail, RpcError> {
    let path = playlist_path(dir, name)?;
    let content = fs::read_to_string(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            RpcError::new(
                ErrorCode::NotFound,
                format!("playlist not found: {}", name.trim()),
            )
        } else {
            RpcError::new(
                ErrorCode::Internal,
                format!("cannot read playlist {}: {e}", path.display()),
            )
        }
    })?;
    let base = path.parent().unwrap_or(dir);
    let raw = parse_entries(&content, base);
    let mut entries = Vec::with_capacity(raw.len());
    let mut missing = 0usize;
    for entry in raw {
        let present = exists(Path::new(&entry.path));
        if !present {
            missing += 1;
        }
        entries.push(PlaylistEntry {
            path: entry.path,
            title: entry.title,
            duration_ms: entry.duration_ms,
            exists: present,
        });
    }
    Ok(PlaylistDetail {
        name: display_name(&path),
        path: path.to_string_lossy().into_owned(),
        entries,
        missing,
    })
}

/// Write a playlist from tracks. Refuses to overwrite an existing file unless
/// force is true.
pub fn write_playlist(
    dir: &Path,
    name: &str,
    force: bool,
    tracks: &[Track],
) -> Result<PlaylistInfo, RpcError> {
    let path = playlist_path(dir, name)?;
    if path.exists() && !force {
        return Err(RpcError::new(
            ErrorCode::AlreadyExists,
            format!("playlist {name:?} already exists; pass --force to overwrite"),
        ));
    }
    let mut body = String::from("#EXTM3U\n");
    for track in tracks {
        let secs = track.duration_ms / 1000;
        let title_part = if track.title.is_empty() {
            track.display_title()
        } else {
            track.title.clone()
        };
        let artist = track.artist.trim();
        let label = if artist.is_empty() {
            title_part
        } else {
            format!("{artist} - {title_part}")
        };
        let label: String = label
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        body.push_str(&format!(
            "#EXTINF:{secs},{label}\n{}\n",
            track.path.to_string_lossy()
        ));
    }
    write_atomic(&path, body.as_bytes(), 0o600).map_err(|e| {
        RpcError::new(
            ErrorCode::Internal,
            format!("cannot write playlist {}: {e}", path.display()),
        )
    })?;
    Ok(PlaylistInfo {
        name: display_name(&path),
        entries: tracks.len(),
    })
}

/// Delete a playlist file.
pub fn remove_playlist(dir: &Path, name: &str) -> Result<(), RpcError> {
    let path = playlist_path(dir, name)?;
    fs::remove_file(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            RpcError::new(
                ErrorCode::NotFound,
                format!("playlist not found: {}", name.trim()),
            )
        } else {
            RpcError::new(
                ErrorCode::Internal,
                format!("cannot remove playlist {}: {e}", path.display()),
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_names_are_validated_and_normalised() {
        let dir = Path::new("/playlists");
        assert_eq!(
            playlist_path(dir, "mix").unwrap(),
            PathBuf::from("/playlists/mix.m3u8")
        );
        assert_eq!(
            playlist_path(dir, "mix.m3u8").unwrap(),
            PathBuf::from("/playlists/mix.m3u8")
        );
        for bad in ["", "  ", ".", "..", "a/b", "a\\b"] {
            let err = playlist_path(dir, bad).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{bad:?}");
        }
    }

    #[test]
    fn m3u_parser_handles_extinf_relative_paths_and_comments() {
        let content = "#EXTM3U\n# a comment\n#EXTINF:222,Artist - Song\nrel/a.flac\n/abs/b.mp3\n#EXTINF:--,No Duration\n/abs/c.ogg\n";
        let base = Path::new("/music/list");
        let entries = parse_entries(content, base);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, "/music/list/rel/a.flac");
        assert_eq!(entries[0].title.as_deref(), Some("Artist - Song"));
        assert_eq!(entries[0].duration_ms, Some(222_000));
        assert_eq!(entries[1].path, "/abs/b.mp3");
        assert_eq!(entries[1].title, None);
        assert_eq!(entries[2].path, "/abs/c.ogg");
        assert_eq!(entries[2].duration_ms, None);
    }

    #[test]
    fn m3u_parser_preserves_remote_uris_and_write_round_trips() {
        let content = "#EXTM3U\n#EXTINF:3,Remote\nonline://netease/song/123\n/abs/a.flac\n";
        let entries = parse_entries(content, Path::new("/music/list"));
        assert_eq!(entries[0].path, "online://netease/song/123");
        assert_eq!(entries[0].title.as_deref(), Some("Remote"));
        assert_eq!(entries[1].path, "/abs/a.flac");

        let dir = tempfile::tempdir().unwrap();
        let list_dir = dir.path().join("playlists");
        let remote = Track::new("online://netease/song/123").with_title("Remote");
        write_playlist(&list_dir, "remote", false, &[remote]).unwrap();
        let exists = |p: &Path| p.is_file() || crate::core::track_source::is_remote_path(p);
        let detail = read_playlist(&list_dir, "remote", &exists).unwrap();
        assert_eq!(detail.entries.len(), 1);
        assert_eq!(detail.entries[0].path, "online://netease/song/123");
        assert_eq!(detail.entries[0].title.as_deref(), Some("Remote"));
        assert!(detail.entries[0].exists);
        assert_eq!(detail.missing, 0);
    }

    #[test]
    fn write_read_list_and_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let list_dir = dir.path().join("playlists");
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let a = music.join("a.flac");
        fs::write(&a, b"x").unwrap();
        let mut track = Track::new(&a).with_title("Song A").with_duration_ms(222_000);
        track.artist = "Artist".into();

        let info = write_playlist(&list_dir, "mix", false, &[track.clone()]).unwrap();
        assert_eq!(info, PlaylistInfo { name: "mix".into(), entries: 1 });

        // overwrite refused without force
        let err = write_playlist(&list_dir, "mix", false, &[]).unwrap_err();
        assert_eq!(err.code, ErrorCode::AlreadyExists);
        assert_eq!(
            write_playlist(&list_dir, "mix", true, &[track.clone()]).unwrap().entries,
            1
        );

        let listed = list_playlists(&list_dir);
        assert_eq!(listed, vec![PlaylistInfo { name: "mix".into(), entries: 1 }]);

        let detail = read_playlist(&list_dir, "mix", &|p| p.is_file()).unwrap();
        assert_eq!(detail.name, "mix");
        assert_eq!(detail.entries.len(), 1);
        assert_eq!(detail.entries[0].path, a.to_string_lossy());
        assert_eq!(detail.entries[0].title.as_deref(), Some("Artist - Song A"));
        assert_eq!(detail.entries[0].duration_ms, Some(222_000));
        assert!(detail.entries[0].exists);
        assert_eq!(detail.missing, 0);

        // missing file is counted, not fatal
        let gone = dir.path().join("music/gone.flac").to_string_lossy().into_owned();
        let mut body = fs::read_to_string(list_dir.join("mix.m3u8")).unwrap();
        body.push_str(&format!("#EXTINF:5,Gone\n{gone}\n"));
        fs::write(list_dir.join("mix.m3u8"), body).unwrap();
        let detail = read_playlist(&list_dir, "mix", &|p| p.is_file()).unwrap();
        assert_eq!(detail.entries.len(), 2);
        assert_eq!(detail.missing, 1);
        assert!(!detail.entries[1].exists);

        remove_playlist(&list_dir, "mix").unwrap();
        assert_eq!(read_playlist(&list_dir, "mix", &|_| true).unwrap_err().code, ErrorCode::NotFound);
        assert_eq!(remove_playlist(&list_dir, "mix").unwrap_err().code, ErrorCode::NotFound);
    }
}
