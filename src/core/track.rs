//! Track metadata, cover references and a library snapshot (§7, §9.2).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Where a track's cover art comes from.
///
/// The scanner only records the source reference; image bytes are read lazily
/// later (docs/ymp.md §5.2, §7). Keeping this model small lets scanning and
/// cover caching evolve independently.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoverRef {
    #[default]
    None,
    /// An image embedded in the audio file at `path` (zero-based `index`).
    Embedded { path: PathBuf, index: u32 },
    /// A loose sidecar image next to the audio file.
    Loose { path: PathBuf },
}

impl CoverRef {
    pub fn embedded(path: impl Into<PathBuf>, index: u32) -> Self {
        Self::Embedded {
            path: path.into(),
            index,
        }
    }

    pub fn loose(path: impl Into<PathBuf>) -> Self {
        Self::Loose { path: path.into() }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// File that holds the image bytes, if there is a cover at all.
    pub fn source_path(&self) -> Option<&Path> {
        match self {
            Self::None => None,
            Self::Embedded { path, .. } | Self::Loose { path } => Some(path),
        }
    }
}

/// One piece of music in the library or the playback queue.
///
/// Fields are intentionally flat and owned: a snapshot can be serialized as
/// JSON and handed across processes without borrowing the library index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub path: PathBuf,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album_artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub disc_no: Option<u32>,
    #[serde(default)]
    pub track_no: Option<u32>,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub cover_ref: CoverRef,
    #[serde(default)]
    pub lyrics_ref: Option<PathBuf>,
    /// Set by the scanner when the file is missing or cannot be decoded.
    #[serde(default)]
    pub error: Option<String>,
}

impl Track {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            title: String::new(),
            artist: String::new(),
            album_artist: String::new(),
            album: String::new(),
            disc_no: None,
            track_no: None,
            year: None,
            duration_ms: 0,
            cover_ref: CoverRef::None,
            lyrics_ref: None,
            error: None,
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = duration_ms;
        self
    }

    pub fn is_playable(&self) -> bool {
        self.error.is_none()
    }

    pub fn has_cover(&self) -> bool {
        !self.cover_ref.is_none()
    }

    /// Title with the file stem as fallback, so every track has a display name.
    pub fn display_title(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        self.path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn duration(&self) -> Duration {
        Duration::from_millis(self.duration_ms)
    }
}

/// A scanned library as seen by the daemon/UI (roots + flat track list).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibrarySnapshot {
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

impl LibrarySnapshot {
    pub fn new(roots: Vec<PathBuf>, tracks: Vec<Track>) -> Self {
        Self { roots, tracks }
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn total_duration_ms(&self) -> u64 {
        self.tracks
            .iter()
            .fold(0u64, |acc, t| acc.saturating_add(t.duration_ms))
    }

    pub fn find_by_path(&self, path: &Path) -> Option<&Track> {
        self.tracks.iter().find(|t| t.path == path)
    }

    pub fn index_of(&self, path: &Path) -> Option<usize> {
        self.tracks.iter().position(|t| t.path == path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_falls_back_to_file_stem_and_flags_errors() {
        let mut t = Track::new("/music/Artist/Album/01 Song.flac");
        assert_eq!(t.display_title(), "01 Song");
        assert!(t.is_playable());
        assert!(!t.has_cover());

        t.title = "Real Title".into();
        t.error = Some("decode failed".into());
        assert_eq!(t.display_title(), "Real Title");
        assert!(!t.is_playable());
    }

    #[test]
    fn cover_ref_round_trips_through_json() {
        let embedded = CoverRef::embedded("/music/a.flac", 0);
        let loose = CoverRef::loose("/music/cover.jpg");
        let json = serde_json::to_string(&embedded).unwrap();
        assert!(json.contains("\"kind\":\"embedded\""));
        assert_eq!(serde_json::from_str::<CoverRef>(&json).unwrap(), embedded);
        assert_eq!(embedded.source_path(), Some(Path::new("/music/a.flac")));
        assert_eq!(loose.source_path(), Some(Path::new("/music/cover.jpg")));
        assert_eq!(CoverRef::None.source_path(), None);
        assert!(serde_json::to_string(&CoverRef::None)
            .unwrap()
            .contains("\"none\""));
    }

    #[test]
    fn library_snapshot_helpers() {
        let mut a = Track::new("/m/a.flac").with_title("A").with_duration_ms(1000);
        let mut b = Track::new("/m/b.flac").with_title("B").with_duration_ms(2500);
        a.cover_ref = CoverRef::loose("/m/cover.jpg");
        b.cover_ref = CoverRef::embedded("/m/b.flac", 0);
        let snap = LibrarySnapshot::new(vec![PathBuf::from("/m")], vec![a.clone(), b.clone()]);
        assert_eq!(snap.len(), 2);
        assert!(!snap.is_empty());
        assert_eq!(snap.total_duration_ms(), 3500);
        assert_eq!(snap.index_of(Path::new("/m/b.flac")), Some(1));
        assert_eq!(snap.find_by_path(Path::new("/m/a.flac")), Some(&a));
        assert!(snap.find_by_path(Path::new("/m/nope.flac")).is_none());
    }
}
