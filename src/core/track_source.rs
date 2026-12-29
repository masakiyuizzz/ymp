//! Track source identities: local files vs remote provider tracks.
//!
//! The persistent `Track` model keeps its flat shape (a single `path` field)
//! so every existing scan/view/queue/history/snapshot site keeps working.
//! Remote tracks are stored in the same field using a reserved URI:
//!
//! ```text
//! online://<provider>/<kind>/<id>      e.g. online://netease/song/12345
//! ```
//!
//! - Local tracks never contain `online://`; `source_of_path` reports
//!   `TrackSource::Local` and semantics are unchanged.
//! - The local library scanner never produces remote URIs, and views built
//!   from the library therefore stay local-only.
//! - The queue, history, playlist save and session snapshots treat the URI
//!   like any other path string; the daemon resolves remote URIs through the
//!   online host / cache instead of opening them as files.
//!
//! This module is pure (no I/O beyond an optional cached-cover existence
//! check) and is shared by `daemon/online.rs`, the actor, the protocol DTOs
//! and tests.

use std::path::{Path, PathBuf};

use crate::online::cache::CacheLayout;
use crate::online::OnlineTrack;

use super::track::{CoverRef, Track};

/// Reserved URI prefix for remote tracks stored in `Track.path`.
pub const ONLINE_URI_PREFIX: &str = "online://";

/// Provider id for NetEase Cloud Music (the only v0.0.3 provider).
pub const NETEASE_PROVIDER: &str = "netease";

/// Remote kind used for songs/tracks.
pub const REMOTE_KIND_SONG: &str = "song";

/// Where a track's media lives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TrackSource {
    /// A regular file on the local filesystem.
    Local {
        path: PathBuf,
    },
    /// A remote provider entry addressed by provider + stable id.
    Remote {
        provider: String,
        /// Optional resource kind (`song`, ...); URI always carries one.
        kind: Option<String>,
        id: String,
    },
}

impl TrackSource {
    pub fn is_local(&self) -> bool {
        matches!(self, TrackSource::Local { .. })
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, TrackSource::Remote { .. })
    }

    pub fn provider(&self) -> Option<&str> {
        match self {
            TrackSource::Remote { provider, .. } => Some(provider.as_str()),
            TrackSource::Local { .. } => None,
        }
    }

    pub fn kind(&self) -> Option<&str> {
        match self {
            TrackSource::Remote { kind, .. } => kind.as_deref(),
            TrackSource::Local { .. } => None,
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            TrackSource::Remote { id, .. } => Some(id.as_str()),
            TrackSource::Local { .. } => None,
        }
    }

    /// Numeric NetEase song id when this is a `netease/song` remote source.
    pub fn netease_song_id(&self) -> Option<i64> {
        match self {
            TrackSource::Remote {
                provider,
                kind,
                id,
            } if provider == NETEASE_PROVIDER
                && kind.as_deref().unwrap_or(REMOTE_KIND_SONG) == REMOTE_KIND_SONG =>
            {
                id.parse::<i64>().ok().filter(|id| *id > 0)
            }
            _ => None,
        }
    }
}

/// Parsed parts of a remote URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUri {
    pub provider: String,
    pub kind: String,
    pub id: String,
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && !segment
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\\'))
}

/// Parse an `online://<provider>/<kind>/<id>` URI. Returns `None` for local
/// paths or malformed URIs. A two-segment `online://<provider>/<id>` form is
/// accepted with `kind = "song"`.
pub fn parse_remote_uri(uri: &str) -> Option<RemoteUri> {
    let rest = uri.trim().strip_prefix(ONLINE_URI_PREFIX)?;
    let mut parts = rest.splitn(3, '/');
    let provider = parts.next()?;
    let second = parts.next()?;
    let third = parts.next();
    let (kind, id) = match third {
        Some(id) => (second, id),
        None => (REMOTE_KIND_SONG, second),
    };
    if !valid_segment(provider) || !valid_segment(kind) || !valid_segment(id) {
        return None;
    }
    Some(RemoteUri {
        provider: provider.to_ascii_lowercase(),
        kind: kind.to_ascii_lowercase(),
        id: id.to_string(),
    })
}

/// Percent-encode any byte outside the URI-unreserved set so a constructed
/// segment can never contain `/`, `?`, `#`, `\`, whitespace or control
/// characters (which [`parse_remote_uri`] rejects).
fn encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

fn encoded_nonempty(raw: &str, fallback: &str) -> String {
    let encoded = encode_segment(raw);
    if encoded.is_empty() {
        fallback.to_string()
    } else if encoded == "." || encoded == ".." {
        encoded.replace('.', "%2E")
    } else {
        encoded
    }
}

/// Build the reserved URI path for a remote track.
///
/// Segments are validated by percent-encoding anything outside the safe URI
/// segment set (so `/`, `?`, `#`, `\`, spaces and control characters never
/// leak into the URI). Empty provider/kind/id fall back to `netease` / `song`
/// / `_` so the result always satisfies [`parse_remote_uri`].
pub fn remote_path(provider: &str, kind: &str, id: &str) -> PathBuf {
    let provider_raw = provider.trim().to_ascii_lowercase();
    let provider = encoded_nonempty(&provider_raw, NETEASE_PROVIDER);
    let kind_raw = kind.trim().to_ascii_lowercase();
    let kind = if kind_raw.is_empty() {
        REMOTE_KIND_SONG.to_string()
    } else {
        encoded_nonempty(&kind_raw, REMOTE_KIND_SONG)
    };
    let id = encoded_nonempty(id.trim(), "_");
    PathBuf::from(format!(
        "{}{}/{}/{}",
        ONLINE_URI_PREFIX, provider, kind, id
    ))
}

/// `online://netease/song/<id>` convenience constructor.
pub fn netease_song_path(id: i64) -> PathBuf {
    remote_path(NETEASE_PROVIDER, REMOTE_KIND_SONG, &id.to_string())
}

/// True when `path` is a well-formed remote URI rather than a local path.
pub fn is_remote_path(path: &Path) -> bool {
    path.to_str().and_then(parse_remote_uri).is_some()
}

/// True when the raw string is a well-formed remote URI.
pub fn is_remote_uri(uri: &str) -> bool {
    parse_remote_uri(uri).is_some()
}

/// Classify a `Track.path` value. Anything that is not a valid remote URI is
/// treated as a local path (unchanged legacy semantics).
pub fn source_of_path(path: &Path) -> TrackSource {
    if let Some(parsed) = path.to_str().and_then(parse_remote_uri) {
        TrackSource::Remote {
            provider: parsed.provider,
            kind: Some(parsed.kind),
            id: parsed.id,
        }
    } else {
        TrackSource::Local {
            path: path.to_path_buf(),
        }
    }
}

/// Classify a track's source.
pub fn track_source(track: &Track) -> TrackSource {
    source_of_path(&track.path)
}

/// True when `track` is a remote track.
pub fn track_is_remote(track: &Track) -> bool {
    is_remote_path(&track.path)
}

/// Remote key `(provider, kind, id)` for a remote path; `None` for local
/// paths.
pub fn remote_key(path: &Path) -> Option<(String, String, String)> {
    let parsed = parse_remote_uri(path.to_str()?)?;
    Some((parsed.provider, parsed.kind, parsed.id))
}

/// Numeric NetEase song id for a remote path.
pub fn netease_song_id(path: &Path) -> Option<i64> {
    source_of_path(path).netease_song_id()
}

/// Numeric NetEase song id for a remote track.
pub fn track_netease_song_id(track: &Track) -> Option<i64> {
    netease_song_id(&track.path)
}

/// Canonical remote URI string for `provider/kind/id`.
pub fn remote_uri(provider: &str, kind: &str, id: &str) -> String {
    remote_path(provider, kind, id).to_string_lossy().into_owned()
}

/// Convert an online track into a persistent/queue `Track`.
///
/// - `path` becomes `online://netease/song/<id>`;
/// - title/artist/album/duration/disc/track come from the online metadata;
/// - when `cache_dir` is supplied and a cached cover exists, `cover_ref`
///   points at that local image (the UI can refresh it through `OnlineCover`);
/// - `lyrics_ref` stays `None`: online lyrics are returned verbatim by the
///   `OnlineLyrics` RPC and parsed with `core::lyrics::parse_online_lyrics`;
/// - `error` stays `None` so remote items are never treated as local
///   auto-skip failures.
pub fn online_track_to_track(online: &OnlineTrack, cache_dir: Option<&Path>) -> Track {
    let mut track = Track::new(netease_song_path(online.id));
    track.title = if online.title.trim().is_empty() {
        format!("Track {}", online.id)
    } else {
        online.title.clone()
    };
    track.artist = online.artist_display();
    track.album = online
        .album
        .as_ref()
        .map(|album| album.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_default();
    track.duration_ms = online.duration_ms;
    track.disc_no = online.disc_no;
    track.track_no = online.track_no;
    if let Some(cache_dir) = cache_dir {
        let layout = CacheLayout::new(cache_dir);
        if let Some((cover_path, _ext)) = layout.find_cover(online.id) {
            track.cover_ref = CoverRef::loose(cover_path);
        }
    }
    track
}

/// Minimal metadata fallback for a remote URI with no online metadata around
/// (for example a restored snapshot item whose cache entry was cleared).
pub fn placeholder_remote_track(uri: &Path) -> Track {
    let mut track = Track::new(uri.to_path_buf());
    if let Some(id) = netease_song_id(uri) {
        track.title = format!("Track {id}");
        track.artist = String::new();
    } else if let Some((_, _, id)) = remote_key(uri) {
        track.title = id;
    }
    track
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::{OnlineAlbumRef, OnlineArtist, OnlineTrack};

    #[test]
    fn remote_path_round_trips_through_source_of_path() {
        let path = remote_path("netease", "song", "12345");
        assert_eq!(path, PathBuf::from("online://netease/song/12345"));
        assert!(is_remote_path(&path));
        assert_eq!(netease_song_id(&path), Some(12345));
        assert_eq!(
            remote_key(&path),
            Some((
                "netease".to_string(),
                "song".to_string(),
                "12345".to_string()
            ))
        );
        assert_eq!(
            source_of_path(&path),
            TrackSource::Remote {
                provider: "netease".to_string(),
                kind: Some("song".to_string()),
                id: "12345".to_string(),
            }
        );
        assert_eq!(path.to_str(), Some("online://netease/song/12345"));
    }

    #[test]
    fn local_paths_keep_legacy_semantics() {
        let path = Path::new("/Music/Artist/Album/01 Track.flac");
        assert!(!is_remote_path(path));
        assert_eq!(netease_song_id(path), None);
        assert_eq!(remote_key(path), None);
        assert_eq!(
            source_of_path(path),
            TrackSource::Local {
                path: path.to_path_buf()
            }
        );
        let track = Track::new(path).with_title("Local");
        assert_eq!(track_source(&track), TrackSource::Local { path: path.to_path_buf() });
        assert!(!track_is_remote(&track));
        assert!(track.is_playable());
        assert_eq!(track.display_title(), "Local");
    }

    #[test]
    fn malformed_or_foreign_uris_fall_back_to_local() {
        for bad in [
            "online://",
            "online://netease",
            "online://netease/",
            "online://netease/song/",
            "online://netease/song/12 3",
            "online:///song/1",
            "https://example.com/a.flac",
            "foo/online://netease/song/1",
        ] {
            assert!(!is_remote_uri(bad), "{bad:?} must not parse as remote");
            assert!(!is_remote_path(Path::new(bad)), "{bad:?} must not be remote");
        }
        // Two-segment legacy form defaults to song.
        let parsed = parse_remote_uri("online://netease/77").unwrap();
        assert_eq!(parsed.kind, "song");
        assert_eq!(parsed.id, "77");
        assert_eq!(netease_song_id(Path::new("online://netease/77")), Some(77));
        // Non-numeric id is remote but has no numeric NetEase song id.
        let path = PathBuf::from("online://netease/song/abc");
        assert!(is_remote_path(&path));
        assert_eq!(netease_song_id(&path), None);
        // Other providers stay remote but not netease songs.
        let other = PathBuf::from("online://other/song/5");
        assert!(is_remote_path(&other));
        assert_eq!(netease_song_id(&other), None);
    }

    fn sample_online_track() -> OnlineTrack {
        OnlineTrack {
            id: 42,
            title: "Song".into(),
            artists: vec![
                OnlineArtist {
                    id: 1,
                    name: "Artist A".into(),
                    avatar_url: None,
                },
                OnlineArtist {
                    id: 2,
                    name: "Artist B".into(),
                    avatar_url: None,
                },
            ],
            album: Some(OnlineAlbumRef {
                id: 9,
                name: "Album".into(),
                cover_url: None,
            }),
            duration_ms: 123_000,
            cover_url: None,
            track_no: Some(3),
            disc_no: Some(1),
            play_count: None,
            fee: None,
            alias: vec![],
            publish_time_ms: None,
        }
    }

    #[test]
    fn remote_path_validates_and_encodes_segments() {
        let path = remote_path("Net Ease", "song/x", "a/b?c#d e");
        let text = path.to_string_lossy().into_owned();
        assert!(text.starts_with("online://net%20ease/song%2Fx/"));
        assert!(is_remote_path(&path));
        let parsed = parse_remote_uri(&text).unwrap();
        assert_eq!(parsed.provider, "net%20ease");
        assert!(parsed.id.contains("%2F"));
        assert!(!parsed.id.contains('/'));
        assert!(!text.chars().any(|c| c.is_whitespace()));
        // Normal numeric ids stay byte-identical.
        assert_eq!(
            remote_path("netease", "song", "42").to_string_lossy(),
            "online://netease/song/42"
        );
        // Dot-only and empty segments still produce a well-formed URI.
        let dotted = remote_path("netease", "song", "..");
        assert!(is_remote_path(&dotted));
        assert!(!dotted.to_string_lossy().contains("/.."));
        let empty = remote_path("", "", " ");
        assert!(is_remote_path(&empty));
        assert_eq!(empty.to_string_lossy(), "online://netease/song/_");
    }

    #[test]
    fn online_track_converts_to_remote_track_without_error() {
        let track = online_track_to_track(&sample_online_track(), None);
        assert_eq!(track.path, PathBuf::from("online://netease/song/42"));
        assert!(track_is_remote(&track));
        assert_eq!(track_netease_song_id(&track), Some(42));
        assert_eq!(track.title, "Song");
        assert_eq!(track.artist, "Artist A / Artist B");
        assert_eq!(track.album, "Album");
        assert_eq!(track.duration_ms, 123_000);
        assert_eq!(track.disc_no, Some(1));
        assert_eq!(track.track_no, Some(3));
        assert!(track.cover_ref.is_none());
        assert!(track.lyrics_ref.is_none());
        assert!(track.error.is_none());
        assert!(track.is_playable());
        assert_eq!(track.display_title(), "Song");

        // Round-trip through the persistent Track JSON used by snapshots.
        let json = serde_json::to_string(&track).unwrap();
        let back: Track = serde_json::from_str(&json).unwrap();
        assert_eq!(back, track);
        assert!(json.contains("online://netease/song/42"));
    }

    #[test]
    fn online_track_fallbacks_and_cached_cover() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let covers = cache_dir.join("netease").join("covers");
        std::fs::create_dir_all(&covers).unwrap();
        std::fs::write(covers.join("42.jpg"), b"fake image").unwrap();

        let mut online = sample_online_track();
        online.title = "  ".into();
        online.artists.clear();
        online.album = None;
        let track = online_track_to_track(&online, Some(&cache_dir));
        assert_eq!(track.title, "Track 42");
        assert_eq!(track.artist, "Unknown Artist");
        assert_eq!(track.album, "");
        match &track.cover_ref {
            CoverRef::Loose { path } => assert_eq!(path, &covers.join("42.jpg")),
            other => panic!("expected cached loose cover, got {other:?}"),
        }
    }

    #[test]
    fn placeholder_track_keeps_uri_and_title() {
        let uri = PathBuf::from("online://netease/song/7");
        let track = placeholder_remote_track(&uri);
        assert_eq!(track.path, uri);
        assert_eq!(track.title, "Track 7");
        assert!(track.is_playable());
        let unknown = placeholder_remote_track(Path::new("online://netease/playlist/9"));
        assert_eq!(unknown.title, "9");
    }
}
