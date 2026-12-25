//! Single-file, rebuildable index cache (docs/ymp.md §7, YMP-SCAN-01).
//!
//! `Paths.index_cache()` points at `~/.cache/ym/ymp/index.sqlite`. No SQLite
//! dependency is available, so the cache is a compact JSON document at the same
//! path ("SQLite or equivalent single-file storage"). It is only a cache: the
//! filesystem is the source of truth and any corrupt/incompatible file is
//! ignored and rebuilt by the next scan.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core::track::{LibrarySnapshot, Track};

/// Bump when the on-disk shape changes; mismatches are treated as corrupt and
/// rebuilt.
pub const INDEX_SCHEMA_VERSION: u32 = 1;

/// Cheap change detector for one audio file: modification time + size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileFingerprint {
    /// Modification time in nanoseconds since the Unix epoch (may be negative).
    #[serde(default)]
    pub mtime_ns: i64,
    /// File size in bytes.
    #[serde(default)]
    pub size: u64,
}

impl FileFingerprint {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        let mtime_ns = meta.modified().ok().map(system_time_to_ns).unwrap_or(0);
        Self {
            mtime_ns,
            size: meta.len(),
        }
    }

    pub fn new(mtime_ns: i64, size: u64) -> Self {
        Self { mtime_ns, size }
    }
}

/// Convert a `SystemTime` to nanoseconds since the Unix epoch.
pub fn system_time_to_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

/// One cached audio file: fingerprint plus the last extracted track metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub path: PathBuf,
    #[serde(flatten)]
    pub fingerprint: FileFingerprint,
    pub track: Track,
}

impl IndexEntry {
    pub fn new(track: Track, fingerprint: FileFingerprint) -> Self {
        Self {
            path: track.path.clone(),
            fingerprint,
            track,
        }
    }
}

/// The whole index file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexCache {
    /// Version of the on-disk format (missing/old versions are rejected).
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub tracks: Vec<IndexEntry>,
    #[serde(default)]
    pub roots: Vec<PathBuf>,
}

impl Default for IndexCache {
    fn default() -> Self {
        Self {
            schema_version: INDEX_SCHEMA_VERSION,
            roots: Vec::new(),
            tracks: Vec::new(),
        }
    }
}

/// Result of trying to load the cache file.
#[derive(Debug)]
pub enum CacheLoad {
    Loaded(IndexCache),
    /// The file does not exist (first start).
    Missing,
    /// Invalid JSON, wrong schema version or unreadable file: ignore and rebuild.
    Corrupt(String),
}

impl CacheLoad {
    /// Consume the result into a usable cache (empty when missing/corrupt).
    pub fn into_cache(self) -> IndexCache {
        match self {
            CacheLoad::Loaded(cache) => cache,
            CacheLoad::Missing | CacheLoad::Corrupt(_) => IndexCache::default(),
        }
    }

    pub fn cache(&self) -> Option<&IndexCache> {
        match self {
            CacheLoad::Loaded(cache) => Some(cache),
            _ => None,
        }
    }
}

impl IndexCache {
    pub fn new(roots: Vec<PathBuf>, tracks: Vec<IndexEntry>) -> Self {
        Self {
            schema_version: INDEX_SCHEMA_VERSION,
            roots,
            tracks,
        }
    }

    /// Snapshot for immediate display before/without a rescan.
    pub fn snapshot(&self) -> LibrarySnapshot {
        LibrarySnapshot::new(
            self.roots.clone(),
            self.tracks.iter().map(|e| e.track.clone()).collect(),
        )
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn entry_for(&self, path: &Path) -> Option<&IndexEntry> {
        self.tracks.iter().find(|e| e.path == path)
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Parse and validate the on-disk JSON.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let cache: IndexCache =
            serde_json::from_str(text).map_err(|e| format!("invalid index cache: {e}"))?;
        if cache.schema_version != INDEX_SCHEMA_VERSION {
            return Err(format!(
                "unsupported index schema version {} (expected {})",
                cache.schema_version, INDEX_SCHEMA_VERSION
            ));
        }
        Ok(cache)
    }

    /// Load the cache file; never fails, reports missing/corrupt explicitly.
    pub fn load(path: &Path) -> CacheLoad {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return CacheLoad::Missing,
            Err(e) => return CacheLoad::Corrupt(format!("cannot read cache: {e}")),
        };
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => return CacheLoad::Corrupt("index cache is not UTF-8".to_string()),
        };
        match Self::from_json(&text) {
            Ok(cache) => CacheLoad::Loaded(cache),
            Err(msg) => CacheLoad::Corrupt(msg),
        }
    }

    /// Atomically write the cache (temp file in the same directory + rename).
    /// Creates parent directories as needed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let json = self
            .to_json()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "index".to_string());
        let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
        let write_result = (|| -> io::Result<()> {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.flush()?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }
}

/// Load the cache file into a snapshot for immediate startup display.
/// Returns `None` when the cache is missing or corrupt (caller then rescans).
pub fn load_cached_snapshot(path: &Path) -> Option<LibrarySnapshot> {
    match IndexCache::load(path) {
        CacheLoad::Loaded(cache) => Some(cache.snapshot()),
        CacheLoad::Missing | CacheLoad::Corrupt(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::track::{CoverRef, Track};

    fn entry(name: &str, mtime_ns: i64, size: u64) -> IndexEntry {
        let mut track = Track::new(format!("/music/{name}.flac")).with_title(name);
        track.album = "Album".into();
        track.duration_ms = 1234;
        track.cover_ref = CoverRef::embedded(format!("/music/{name}.flac"), 0);
        IndexEntry::new(track, FileFingerprint::new(mtime_ns, size))
    }

    #[test]
    fn json_roundtrip_and_layout() {
        let cache = IndexCache::new(
            vec![PathBuf::from("/music")],
            vec![entry("a", 111, 10), entry("b", 222, 20)],
        );
        let json = cache.to_json().unwrap();
        assert!(json.contains("\"schema_version\":1"));
        assert!(json.contains("\"mtime_ns\":111"));
        assert!(json.contains("\"size\":10"));
        let back = IndexCache::from_json(&json).unwrap();
        assert_eq!(back, cache);
        let snap = back.snapshot();
        assert_eq!(snap.roots, vec![PathBuf::from("/music")]);
        assert_eq!(snap.tracks.len(), 2);
        assert_eq!(snap.tracks[0].title, "a");
        assert_eq!(back.entry_for(Path::new("/music/b.flac")).unwrap().fingerprint.size, 20);
        assert!(back.entry_for(Path::new("/music/c.flac")).is_none());
    }

    #[test]
    fn save_load_and_atomic_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("index.sqlite");
        assert!(matches!(IndexCache::load(&path), CacheLoad::Missing));
        assert!(load_cached_snapshot(&path).is_none());

        let first = IndexCache::new(vec![PathBuf::from("/m")], vec![entry("a", 1, 2)]);
        first.save(&path).unwrap();
        let loaded = IndexCache::load(&path);
        assert_eq!(loaded.cache(), Some(&first));
        assert_eq!(load_cached_snapshot(&path).unwrap().tracks.len(), 1);

        let second = IndexCache::new(vec![PathBuf::from("/m")], vec![entry("b", 3, 4)]);
        second.save(&path).unwrap();
        assert_eq!(IndexCache::load(&path).cache(), Some(&second));
        // No temp files left behind.
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["index.sqlite".to_string()]);
    }

    #[test]
    fn corrupt_and_wrong_schema_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.sqlite");
        fs::write(&path, b"not json at all").unwrap();
        match IndexCache::load(&path) {
            CacheLoad::Corrupt(msg) => assert!(msg.contains("invalid index cache")),
            other => panic!("expected corrupt, got {other:?}"),
        }
        assert!(load_cached_snapshot(&path).is_none());
        // into_cache gives a usable empty cache.
        let empty = IndexCache::load(&path).into_cache();
        assert!(empty.is_empty());
        assert_eq!(empty.schema_version, INDEX_SCHEMA_VERSION);

        // Future/old schema versions are rejected.
        fs::write(&path, r#"{"schema_version":999,"roots":[],"tracks":[]}"#).unwrap();
        match IndexCache::load(&path) {
            CacheLoad::Corrupt(msg) => assert!(msg.contains("unsupported index schema version 999")),
            other => panic!("expected corrupt, got {other:?}"),
        }
        // Missing schema_version (0) is rejected too.
        fs::write(&path, r#"{"roots":[],"tracks":[]}"#).unwrap();
        assert!(matches!(IndexCache::load(&path), CacheLoad::Corrupt(_)));

        // Binary garbage is rejected.
        fs::write(&path, [0xff, 0xfe, 0x00, 0x01]).unwrap();
        assert!(matches!(IndexCache::load(&path), CacheLoad::Corrupt(_)));
    }

    #[test]
    fn overwriting_corrupt_file_rebuilds_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.sqlite");
        fs::write(&path, b"garbage").unwrap();
        let rebuilt = IndexCache::new(vec![], vec![entry("x", 5, 6)]);
        rebuilt.save(&path).unwrap();
        assert_eq!(IndexCache::load(&path).cache(), Some(&rebuilt));
    }

    #[test]
    fn fingerprint_from_metadata_tracks_mtime_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        fs::write(&file, b"hello").unwrap();
        let meta = fs::metadata(&file).unwrap();
        let fp = FileFingerprint::from_metadata(&meta);
        assert_eq!(fp.size, 5);
        assert!(fp.mtime_ns > 0);
        // Same content, different size -> different fingerprint.
        fs::write(&file, b"hello world").unwrap();
        let fp2 = FileFingerprint::from_metadata(&fs::metadata(&file).unwrap());
        assert_ne!(fp, fp2);
    }
}
