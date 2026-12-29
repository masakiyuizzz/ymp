//! Session snapshot persistence (docs/ymp.md section 3.1).
//!
//! The snapshot lives at Paths::session_state(name). Writes are atomic
//! (same-directory temp file + rename, mode 0600). Corrupt or unsupported
//! snapshots are moved aside to <file>.bak and ignored instead of crashing.
//!
//! Remote (online) queue entries are persisted as their reserved
//! `online://<provider>/<kind>/<id>` URI strings inside `queue` / `now`,
//! plus an optional `remote_tracks` map carrying the full `Track` metadata
//! (title/artist/album/duration) so restored remote entries keep their
//! display metadata even when the cache was cleared. Local snapshots without
//! remote tracks serialize byte-identically to before (`remote_tracks` is
//! omitted when empty; missing field on load defaults to empty). Online
//! auth/enabled state is never stored in the snapshot.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::{PlaybackOrder, Repeat, Track};
use super::fsutil::write_atomic;

/// Snapshot schema version currently written and understood.
pub const SNAPSHOT_VERSION: u32 = 1;

/// Serialized session state. JSON field names and order follow the example in
/// docs/ymp.md section 3.1:
/// version, library_roots, queue, queue_pos, order, repeat, now,
/// position_ms, volume, muted, updated_at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: u32,
    pub library_roots: Vec<String>,
    pub queue: Vec<String>,
    pub queue_pos: Option<usize>,
    pub order: PlaybackOrder,
    pub repeat: Repeat,
    pub now: Option<String>,
    pub position_ms: u64,
    pub volume: u8,
    pub muted: bool,
    pub updated_at: String,
    /// Metadata for remote queue entries keyed by their `online://` URI.
    /// Omitted from JSON when empty so local-only snapshots keep the exact
    /// legacy shape.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub remote_tracks: BTreeMap<String, Track>,
}

impl SessionSnapshot {
    pub fn new(order: PlaybackOrder, repeat: Repeat, volume: u8) -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            library_roots: Vec::new(),
            queue: Vec::new(),
            queue_pos: None,
            order,
            repeat,
            now: None,
            position_ms: 0,
            volume,
            muted: false,
            updated_at: String::new(),
            remote_tracks: BTreeMap::new(),
        }
    }
}

/// Result of loading a snapshot file. Loading never fails hard: missing files
/// report Missing, unusable files report Ignored with the reason.
#[derive(Debug, Clone, PartialEq)]
pub enum SnapshotLoad {
    Missing,
    Loaded(SessionSnapshot),
    Ignored { reason: String, backup: Option<PathBuf> },
}

/// Backup path for an unusable snapshot file (default.json -> default.json.bak).
pub fn snapshot_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

/// Read and validate a snapshot. Corrupt JSON or a version other than
/// SNAPSHOT_VERSION moves the file to its .bak path and returns Ignored.
pub fn load_snapshot(path: &Path) -> SnapshotLoad {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return SnapshotLoad::Missing,
        Err(e) => {
            return SnapshotLoad::Ignored {
                reason: format!("cannot read snapshot {}: {e}", path.display()),
                backup: None,
            }
        }
    };
    let parsed: SessionSnapshot = match serde_json::from_str(&text) {
        Ok(snapshot) => snapshot,
        Err(e) => {
            let reason = format!("corrupt snapshot {}: {e}", path.display());
            let backup = backup_snapshot(path);
            return SnapshotLoad::Ignored { reason, backup };
        }
    };
    if parsed.version != SNAPSHOT_VERSION {
        let reason = format!(
            "unsupported snapshot version {} in {} (expected {})",
            parsed.version,
            path.display(),
            SNAPSHOT_VERSION
        );
        let backup = backup_snapshot(path);
        return SnapshotLoad::Ignored { reason, backup };
    }
    SnapshotLoad::Loaded(parsed)
}

fn backup_snapshot(path: &Path) -> Option<PathBuf> {
    let backup = snapshot_backup_path(path);
    if fs::rename(path, &backup).is_ok() {
        Some(backup)
    } else {
        None
    }
}

/// Atomically write a snapshot (temp file + fsync + rename, mode 0600).
pub fn save_snapshot(path: &Path, snapshot: &SessionSnapshot) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{PlaybackOrder, Repeat};
    use std::fs;

    fn sample() -> SessionSnapshot {
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            library_roots: vec!["/Users/me/Music".into()],
            queue: vec!["/Users/me/Music/a.flac".into(), "/Users/me/Music/b.flac".into()],
            queue_pos: Some(1),
            order: PlaybackOrder::Shuffle,
            repeat: Repeat::All,
            now: Some("/Users/me/Music/b.flac".into()),
            position_ms: 12345,
            volume: 80,
            muted: true,
            updated_at: "2026-12-24T23:00:00Z".into(),
            remote_tracks: BTreeMap::new(),
        }
    }

    #[test]
    fn snapshot_json_fields_match_spec_example() {
        let json = serde_json::to_string(&sample()).unwrap();
        assert_eq!(
            json,
            r#"{"version":1,"library_roots":["/Users/me/Music"],"queue":["/Users/me/Music/a.flac","/Users/me/Music/b.flac"],"queue_pos":1,"order":"shuffle","repeat":"all","now":"/Users/me/Music/b.flac","position_ms":12345,"volume":80,"muted":true,"updated_at":"2026-12-24T23:00:00Z"}"#
        );
        let back: SessionSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, sample());
    }

    #[test]
    fn save_and_load_round_trip_is_atomic_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions/default.json");
        assert_eq!(load_snapshot(&path), SnapshotLoad::Missing);
        save_snapshot(&path, &sample()).unwrap();
        assert_eq!(load_snapshot(&path), SnapshotLoad::Loaded(sample()));

        // overwrite in place
        let mut second = sample();
        second.volume = 42;
        second.position_ms = 999;
        save_snapshot(&path, &second).unwrap();
        assert_eq!(load_snapshot(&path), SnapshotLoad::Loaded(second.clone()));

        let entries: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["default.json".to_string()]);

        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn corrupt_snapshot_is_backed_up_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("default.json");
        fs::write(&path, b"{not json at all").unwrap();
        match load_snapshot(&path) {
            SnapshotLoad::Ignored { reason, backup } => {
                assert!(reason.contains("corrupt"), "{reason}");
                let backup = backup.expect("corrupt snapshot should be backed up");
                assert_eq!(backup, snapshot_backup_path(&path));
                assert_eq!(fs::read(&backup).unwrap(), b"{not json at all");
                assert!(!path.exists());
            }
            other => panic!("expected ignored, got {other:?}"),
        }
        // a second load finds nothing and does not crash
        assert_eq!(load_snapshot(&path), SnapshotLoad::Missing);
    }

    #[test]
    fn wrong_version_snapshot_is_backed_up_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("default.json");
        let mut old = sample();
        old.version = 99;
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        match load_snapshot(&path) {
            SnapshotLoad::Ignored { reason, backup } => {
                assert!(reason.contains("unsupported snapshot version 99"), "{reason}");
                let backup = backup.unwrap();
                assert!(backup.exists());
                assert!(!path.exists());
            }
            other => panic!("expected ignored, got {other:?}"),
        }
    }

    #[test]
    fn remote_queue_entries_round_trip_and_legacy_snapshots_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote.json");
        let uri = "online://netease/song/12345";
        let mut remote = Track::new(uri).with_title("Remote Song").with_duration_ms(3210);
        remote.artist = "Remote Artist".into();
        let mut snap = sample();
        snap.queue.push(uri.to_string());
        snap.remote_tracks.insert(uri.to_string(), remote.clone());
        save_snapshot(&path, &snap).unwrap();
        assert_eq!(load_snapshot(&path), SnapshotLoad::Loaded(snap.clone()));
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"remote_tracks\""), "{raw}");
        assert!(raw.contains("online://netease/song/12345"), "{raw}");

        // A snapshot without remote_tracks (legacy local-only file) loads.
        let legacy = r#"{"version":1,"library_roots":[],"queue":["/m/a.flac"],"queue_pos":0,"order":"seq","repeat":"off","now":"/m/a.flac","position_ms":0,"volume":70,"muted":false,"updated_at":""}"#;
        fs::write(&path, legacy).unwrap();
        match load_snapshot(&path) {
            SnapshotLoad::Loaded(loaded) => {
                assert_eq!(loaded.queue, vec!["/m/a.flac".to_string()]);
                assert!(loaded.remote_tracks.is_empty());
            }
            other => panic!("expected loaded, got {other:?}"),
        }
    }

    #[test]
    fn backup_path_appends_bak_suffix() {
        assert_eq!(
            snapshot_backup_path(Path::new("/state/default.json")),
            PathBuf::from("/state/default.json.bak")
        );
    }
}
