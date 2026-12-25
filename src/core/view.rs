//! Browse views: All / Albums / Artists / Folders groupings (docs/ymp.md 4.2, 7).
//!
//! Pure aggregation over a LibrarySnapshot: no disk or UI access. Grouping
//! keys, counts, total durations and playback order are computed here so the
//! UI/daemon never rescans or re-sorts.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::core::library::{effective_artist, folder_display_name, folder_of, UNKNOWN_ALBUM};
use crate::core::track::{LibrarySnapshot, Track};

/// The browse views cycled by cycle_view (s). `Settings` is the in-TUI
/// preferences page (not a library grouping).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowseView {
    All,
    Albums,
    Artists,
    Folders,
    Settings,
}

impl BrowseView {
    pub const ALL: [BrowseView; 5] = [
        BrowseView::All,
        BrowseView::Albums,
        BrowseView::Artists,
        BrowseView::Folders,
        BrowseView::Settings,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Folders => "folders",
            Self::Settings => "settings",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "albums" | "album" => Some(Self::Albums),
            "artists" | "artist" => Some(Self::Artists),
            "folders" | "folder" => Some(Self::Folders),
            "settings" | "setting" | "config" | "preferences" => Some(Self::Settings),
            _ => None,
        }
    }

    /// Next view in the cycle All -> Albums -> Artists -> Folders -> Settings -> All.
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Albums,
            Self::Albums => Self::Artists,
            Self::Artists => Self::Folders,
            Self::Folders => Self::Settings,
            Self::Settings => Self::All,
        }
    }
}

impl fmt::Display for BrowseView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One row in a browse view: a group of tracks with aggregate data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// Stable group key. Album keys include the folder so identically named
    /// albums in different directories stay separate.
    pub key: String,
    /// Primary display text (album title / artist / folder name).
    pub title: String,
    /// Secondary display text (album artist / full folder path; empty for
    /// artists).
    pub subtitle: String,
    /// Indices into LibrarySnapshot::tracks in playback order.
    pub track_indices: Vec<usize>,
    pub total_duration_ms: u64,
    pub year: Option<u32>,
}

impl Group {
    /// Number of tracks in the group.
    pub fn count(&self) -> usize {
        self.track_indices.len()
    }

    pub fn len(&self) -> usize {
        self.track_indices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.track_indices.is_empty()
    }

    /// Tracks of this group in playback order, resolved against the snapshot.
    /// Used by "play group" / "add group to queue".
    pub fn queue_tracks(&self, snapshot: &LibrarySnapshot) -> Vec<Track> {
        self.track_indices
            .iter()
            .filter_map(|&index| snapshot.tracks.get(index).cloned())
            .collect()
    }
}

/// Resolve a group into the track list used to replace the queue
/// (play-selected semantics: the group becomes the visible list).
pub fn group_tracks(snapshot: &LibrarySnapshot, group: &Group) -> Vec<Track> {
    group.queue_tracks(snapshot)
}

fn album_title(track: &Track) -> String {
    let album = track.album.trim();
    if !album.is_empty() {
        return album.to_string();
    }
    let folder = folder_of(&track.path);
    let name = folder_display_name(&folder);
    if name.is_empty() || name == "." {
        UNKNOWN_ALBUM.to_string()
    } else {
        name
    }
}

fn disc_key(track: &Track) -> u32 {
    track.disc_no.unwrap_or(0)
}

fn track_key(track: &Track) -> u32 {
    track.track_no.unwrap_or(u32::MAX)
}

fn total_duration(tracks: &[Track], indices: &[usize]) -> u64 {
    indices
        .iter()
        .filter_map(|&i| tracks.get(i))
        .fold(0u64, |acc, track| acc.saturating_add(track.duration_ms))
}

/// Album group playback order: disc -> track (missing last) -> title ci -> path.
fn sort_album_indices(indices: &mut [usize], tracks: &[Track]) {
    indices.sort_by(|&a, &b| {
        let ta = &tracks[a];
        let tb = &tracks[b];
        disc_key(ta)
            .cmp(&disc_key(tb))
            .then_with(|| track_key(ta).cmp(&track_key(tb)))
            .then_with(|| {
                ta.display_title()
                    .to_lowercase()
                    .cmp(&tb.display_title().to_lowercase())
            })
            .then_with(|| ta.path.cmp(&tb.path))
    });
}

/// Artist group playback order: album ci -> disc -> track -> title ci -> path.
fn sort_artist_indices(indices: &mut [usize], tracks: &[Track]) {
    indices.sort_by(|&a, &b| {
        let ta = &tracks[a];
        let tb = &tracks[b];
        album_title(ta)
            .to_lowercase()
            .cmp(&album_title(tb).to_lowercase())
            .then_with(|| disc_key(ta).cmp(&disc_key(tb)))
            .then_with(|| track_key(ta).cmp(&track_key(tb)))
            .then_with(|| {
                ta.display_title()
                    .to_lowercase()
                    .cmp(&tb.display_title().to_lowercase())
            })
            .then_with(|| ta.path.cmp(&tb.path))
    });
}

fn build_album_groups(snapshot: &LibrarySnapshot) -> Vec<(Group, String)> {
    let tracks = &snapshot.tracks;
    // key -> (indices, album artist lowercase, first year)
    let mut buckets: BTreeMap<String, (Vec<usize>, String, Option<u32>)> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        let title = album_title(track);
        let artist = effective_artist(track).to_string();
        let folder = folder_of(&track.path);
        let album_lower = title.to_lowercase();
        let artist_lower = artist.to_lowercase();
        let key = format!("album:{}|{}|{}", album_lower, artist_lower, folder.display());
        let entry = buckets
            .entry(key)
            .or_insert_with(|| (Vec::new(), artist_lower, None));
        entry.0.push(index);
        if entry.2.is_none() {
            entry.2 = track.year;
        }
    }

    let mut groups: Vec<(Group, String)> = Vec::new();
    for (key, (mut indices, artist_lower, year)) in buckets {
        sort_album_indices(&mut indices, tracks);
        let first = &tracks[indices[0]];
        let display_title = album_title(first);
        let display_artist = effective_artist(first).to_string();
        let total = total_duration(tracks, &indices);
        let group = Group {
            key,
            title: display_title,
            subtitle: display_artist,
            track_indices: indices,
            total_duration_ms: total,
            year,
        };
        groups.push((group, artist_lower));
    }
    groups.sort_by(|(a, _), (b, _)| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.subtitle.to_lowercase().cmp(&b.subtitle.to_lowercase()))
            .then_with(|| a.key.cmp(&b.key))
    });
    groups
}

fn build_artist_groups(snapshot: &LibrarySnapshot) -> Vec<Group> {
    let tracks = &snapshot.tracks;
    let mut buckets: BTreeMap<String, (Vec<usize>, String)> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        let display = effective_artist(track).to_string();
        let lower = display.to_lowercase();
        buckets
            .entry(lower)
            .or_insert_with(|| (Vec::new(), display))
            .0
            .push(index);
    }
    let mut groups: Vec<Group> = buckets
        .into_iter()
        .map(|(lower, (mut indices, display))| {
            sort_artist_indices(&mut indices, tracks);
            let total = total_duration(tracks, &indices);
            Group {
                key: format!("artist:{lower}"),
                title: display,
                subtitle: String::new(),
                track_indices: indices,
                total_duration_ms: total,
                year: None,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.key.cmp(&b.key))
    });
    groups
}

fn build_folder_groups(snapshot: &LibrarySnapshot) -> Vec<Group> {
    let tracks = &snapshot.tracks;
    let mut buckets: BTreeMap<String, (PathBuf, Vec<usize>)> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        let folder = folder_of(&track.path);
        let key = format!("folder:{}", folder.display());
        buckets
            .entry(key)
            .or_insert_with(|| (folder.clone(), Vec::new()))
            .1
            .push(index);
    }
    let mut groups: Vec<Group> = buckets
        .into_iter()
        .map(|(key, (folder, mut indices))| {
            // Folder view mirrors a directory listing: ascending path order.
            indices.sort_by(|&a, &b| tracks[a].path.cmp(&tracks[b].path));
            let total = total_duration(tracks, &indices);
            let title = folder
                .file_name()
                .map(|n| n.to_string_lossy().trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| folder.display().to_string());
            Group {
                key,
                title,
                subtitle: folder.display().to_string(),
                track_indices: indices,
                total_duration_ms: total,
                year: None,
            }
        })
        .collect();
    groups.sort_by(|a, b| a.key.cmp(&b.key));
    groups
}

/// Build the groups for one browse view.
///
/// - All: a single group ("all") holding every track index in snapshot order.
/// - Albums: grouped by (album, album_artist-or-artist, folder), tracks sorted
///   by disc_no then track_no (missing last), title, path.
/// - Artists: grouped by album_artist when present, else artist; tracks sorted
///   by album, disc, track, title, path.
/// - Folders: grouped by parent directory, tracks in path order.
pub fn build_view(snapshot: &LibrarySnapshot, view: BrowseView) -> Vec<Group> {
    match view {
        BrowseView::All => {
            let indices: Vec<usize> = (0..snapshot.tracks.len()).collect();
            let total = total_duration(&snapshot.tracks, &indices);
            vec![Group {
                key: "all".to_string(),
                title: "All".to_string(),
                subtitle: String::new(),
                track_indices: indices,
                total_duration_ms: total,
                year: None,
            }]
        }
        BrowseView::Albums => build_album_groups(snapshot)
            .into_iter()
            .map(|(group, _)| group)
            .collect(),
        BrowseView::Artists => build_artist_groups(snapshot),
        BrowseView::Folders => build_folder_groups(snapshot),
        // The settings page is pure UI state; it has no library groups.
        BrowseView::Settings => Vec::new(),
    }
}

/// Drill-down helper for the Artists view: album groups whose album artist
/// (album_artist or artist) matches the artist group (accepts either the
/// "artist:name" key or the plain display name, case-insensitively).
pub fn artist_albums(snapshot: &LibrarySnapshot, artist_key: &str) -> Vec<Group> {
    let raw = artist_key.trim();
    let wanted = raw
        .strip_prefix("artist:")
        .unwrap_or(raw)
        .trim()
        .to_lowercase();
    build_album_groups(snapshot)
        .into_iter()
        .filter(|(_, artist_lower)| *artist_lower == wanted)
        .map(|(group, _)| group)
        .collect()
}

/// Filter track indices by a search query (Unicode lowercase substring over
/// title, artist, album artist, album, file name and full path). Empty query
/// returns every index. Used for the search overlay (section 4.2).
pub fn filter_track_indices(snapshot: &LibrarySnapshot, query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return (0..snapshot.tracks.len()).collect();
    }
    snapshot
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| {
            track.display_title().to_lowercase().contains(needle.as_str())
                || track.artist.to_lowercase().contains(needle.as_str())
                || track.album_artist.to_lowercase().contains(needle.as_str())
                || track.album.to_lowercase().contains(needle.as_str())
                || track
                    .path
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(needle.as_str())
        })
        .map(|(index, _)| index)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn track(
        path: &str,
        album: &str,
        artist: &str,
        album_artist: &str,
        disc: Option<u32>,
        track_no: Option<u32>,
        title: &str,
        year: Option<u32>,
        duration_ms: u64,
    ) -> Track {
        Track {
            album: album.to_string(),
            artist: artist.to_string(),
            album_artist: album_artist.to_string(),
            disc_no: disc,
            track_no,
            year,
            duration_ms,
            ..Track::new(path).with_title(title)
        }
    }

    fn snapshot(tracks: Vec<Track>) -> LibrarySnapshot {
        LibrarySnapshot::new(vec![PathBuf::from("/m")], tracks)
    }

    #[test]
    fn all_view_keeps_snapshot_order_and_total_duration() {
        let snap = snapshot(vec![
            track("/m/c.flac", "B", "A", "", None, None, "C", None, 100),
            track("/m/a.flac", "A", "A", "", None, None, "A", None, 250),
            track("/m/b.flac", "A", "A", "", None, None, "B", None, 50),
        ]);
        let groups = build_view(&snap, BrowseView::All);
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.key, "all");
        assert_eq!(group.track_indices, vec![0, 1, 2]);
        assert_eq!(group.count(), 3);
        assert_eq!(group.total_duration_ms, 400);
        let queued = group.queue_tracks(&snap);
        let titles: Vec<&str> = queued.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["C", "A", "B"]);
        assert_eq!(group_tracks(&snap, group).len(), 3);
    }

    #[test]
    fn albums_group_by_album_artist_folder_and_sort_multi_disc() {
        let snap = snapshot(vec![
            track("/m/AlbumX/01.flac", "Album X", "Guest A", "Various Artists", Some(1), Some(2), "One", Some(2020), 100),
            track("/m/AlbumX/02.flac", "Album X", "Guest B", "Various Artists", Some(1), Some(1), "Two", Some(2020), 200),
            track("/m/AlbumX/d2_01.flac", "Album X", "Guest A", "Various Artists", Some(2), Some(1), "Three", Some(2020), 300),
            track("/m/AlbumX/d2_02.flac", "Album X", "Guest B", "Various Artists", Some(2), Some(2), "Four", Some(2020), 50),
            track("/m/AlbumX/none.flac", "Album X", "Guest A", "Various Artists", Some(2), None, "Hidden", None, 10),
            track("/m/Other/albumx.flac", "album x", "Guest A", "Various Artists", None, Some(1), "Same Name Other Folder", None, 70),
        ]);
        let groups = build_view(&snap, BrowseView::Albums);
        assert_eq!(groups.len(), 2, "folder is part of the album group key");

        let first = &groups[0];
        assert_eq!(first.key, "album:album x|various artists|/m/AlbumX");
        assert_eq!(first.title, "Album X");
        assert_eq!(first.subtitle, "Various Artists");
        assert_eq!(first.year, Some(2020));
        assert_eq!(first.count(), 5);
        assert_eq!(first.track_indices, vec![1, 0, 2, 3, 4]);
        assert_eq!(first.total_duration_ms, 660);
        let queued = first.queue_tracks(&snap);
        let titles: Vec<&str> = queued.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["Two", "One", "Three", "Four", "Hidden"]);

        let second = &groups[1];
        assert_eq!(second.key, "album:album x|various artists|/m/Other");
        assert_eq!(second.title, "album x");
        assert_eq!(second.subtitle, "Various Artists");
        assert_eq!(second.track_indices, vec![5]);
        assert_eq!(second.total_duration_ms, 70);
    }

    #[test]
    fn artists_group_by_album_artist_with_album_drilldown() {
        let snap = snapshot(vec![
            track("/m/A/1.flac", "Shared Album", "Singer A", "Various Artists", Some(1), Some(1), "One", None, 100),
            track("/m/A/2.flac", "Shared Album", "Singer B", "Various Artists", Some(1), Some(2), "Two", None, 100),
            track("/m/Solo/1.flac", "Solo Album", "Solo Act", "", Some(1), Some(2), "B Side", None, 100),
            track("/m/Solo/2.flac", "Solo Album", "Solo Act", "Solo Act", Some(1), Some(1), "A Side", None, 100),
            track("/m/Solo/3.flac", "Another Album", "Solo Act", "", Some(1), Some(1), "Single", None, 50),
        ]);
        let groups = build_view(&snap, BrowseView::Artists);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].key, "artist:solo act");
        assert_eq!(groups[0].title, "Solo Act");
        assert_eq!(groups[0].subtitle, "");
        // album -> disc -> track -> title -> path: Another Album first.
        assert_eq!(groups[0].track_indices, vec![4, 3, 2]);
        assert_eq!(groups[0].total_duration_ms, 250);

        assert_eq!(groups[1].key, "artist:various artists");
        assert_eq!(groups[1].title, "Various Artists");
        assert_eq!(groups[1].track_indices, vec![0, 1]);
        assert_eq!(groups[1].total_duration_ms, 200);

        // Drill-down: album groups where album_artist/artist matches.
        let va_albums = artist_albums(&snap, &groups[1].key);
        assert_eq!(va_albums.len(), 1);
        assert_eq!(va_albums[0].title, "Shared Album");
        assert_eq!(va_albums[0].track_indices, vec![0, 1]);
        // Plain display name works too (case-insensitive).
        assert_eq!(artist_albums(&snap, "various artists").len(), 1);
        let solo_albums = artist_albums(&snap, "Solo Act");
        assert_eq!(
            solo_albums.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(),
            vec!["Another Album", "Solo Album"]
        );
        assert_eq!(solo_albums[1].track_indices, vec![3, 2]);
        // Guest singer is not a separate artist group because album_artist wins.
        assert!(artist_albums(&snap, "Singer A").is_empty());
    }

    #[test]
    fn missing_tags_fall_back_to_folder_album_and_unknown_artist() {
        let snap = snapshot(vec![
            Track::new("/m/Loose/song.flac"),
            track("/m/Loose/other.flac", "", "", "", None, None, "Other", None, 10),
        ]);
        let albums = build_view(&snap, BrowseView::Albums);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].key, "album:loose|unknown artist|/m/Loose");
        assert_eq!(albums[0].title, "Loose");
        assert_eq!(albums[0].subtitle, "Unknown Artist");
        assert_eq!(albums[0].track_indices, vec![1, 0]); // "Other" < "song" ci

        let artists = build_view(&snap, BrowseView::Artists);
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].key, "artist:unknown artist");
        assert_eq!(artists[0].title, "Unknown Artist");
        assert_eq!(artists[0].track_indices, vec![1, 0]);

        let folders = build_view(&snap, BrowseView::Folders);
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].key, "folder:/m/Loose");
        assert_eq!(folders[0].title, "Loose");
        assert_eq!(folders[0].subtitle, "/m/Loose");
        assert_eq!(folders[0].total_duration_ms, 10);

        // Truly unknown album (no album, no folder name) gets UNKNOWN_ALBUM.
        let rootless = snapshot(vec![Track::new("floating.flac")]);
        let albums = build_view(&rootless, BrowseView::Albums);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].title, UNKNOWN_ALBUM);
        assert_eq!(albums[0].key, "album:unknown album|unknown artist|.");
    }

    #[test]
    fn folders_group_by_directory_in_path_order() {
        let snap = snapshot(vec![
            track("/m/B/z.flac", "Z", "A", "", None, None, "Z", None, 30),
            track("/m/A/b.flac", "B", "A", "", None, None, "B", None, 20),
            track("/m/A/a.flac", "A", "A", "", None, None, "A", None, 10),
        ]);
        let groups = build_view(&snap, BrowseView::Folders);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].key, "folder:/m/A");
        assert_eq!(groups[0].title, "A");
        assert_eq!(groups[0].subtitle, "/m/A");
        assert_eq!(groups[0].track_indices, vec![2, 1]);
        assert_eq!(groups[0].total_duration_ms, 30);
        assert_eq!(groups[1].key, "folder:/m/B");
        assert_eq!(groups[1].title, "B");
        assert_eq!(groups[1].track_indices, vec![0]);
        assert_eq!(groups[1].total_duration_ms, 30);
    }

    #[test]
    fn view_cycle_parse_serde_and_empty_snapshot() {
        assert_eq!(BrowseView::ALL.len(), 5);
        assert_eq!(BrowseView::All.next(), BrowseView::Albums);
        assert_eq!(BrowseView::Albums.next(), BrowseView::Artists);
        assert_eq!(BrowseView::Artists.next(), BrowseView::Folders);
        assert_eq!(BrowseView::Folders.next(), BrowseView::Settings);
        assert_eq!(BrowseView::Settings.next(), BrowseView::All);
        assert_eq!(BrowseView::parse("settings"), Some(BrowseView::Settings));
        assert_eq!(BrowseView::parse("Albums"), Some(BrowseView::Albums));
        assert_eq!(BrowseView::parse("ARTISTS"), Some(BrowseView::Artists));
        assert_eq!(BrowseView::parse(" folders "), Some(BrowseView::Folders));
        assert_eq!(BrowseView::parse("track"), None);
        assert_eq!(BrowseView::Folders.as_str(), "folders");
        assert_eq!(BrowseView::Albums.to_string(), "albums");

        let json = serde_json::to_string(&BrowseView::Artists).unwrap();
        assert_eq!(json, "\"artists\"");
        assert_eq!(
            serde_json::from_str::<BrowseView>(&json).unwrap(),
            BrowseView::Artists
        );

        let group = Group {
            key: "artist:x".into(),
            title: "X".into(),
            subtitle: String::new(),
            track_indices: vec![0, 2],
            total_duration_ms: 123,
            year: Some(2024),
        };
        let gjson = serde_json::to_string(&group).unwrap();
        assert_eq!(serde_json::from_str::<Group>(&gjson).unwrap(), group);
        assert_eq!(group.len(), 2);
        assert!(!group.is_empty());

        let empty = LibrarySnapshot::default();
        let all = build_view(&empty, BrowseView::All);
        assert_eq!(all.len(), 1);
        assert!(all[0].is_empty());
        assert_eq!(all[0].total_duration_ms, 0);
        assert!(all[0].queue_tracks(&empty).is_empty());
        assert!(build_view(&empty, BrowseView::Albums).is_empty());
        assert!(build_view(&empty, BrowseView::Artists).is_empty());
        assert!(build_view(&empty, BrowseView::Folders).is_empty());
    }

    #[test]
    fn filter_matches_title_artist_album_and_path_case_insensitively() {
        let snap = snapshot(vec![
            track("/音乐/专辑/01.flac", "夜曲", "周杰伦", "", None, None, "夜曲", None, 10),
            track("/m/Other.flac", "Other Album", "Some Artist", "Band", None, None, "Track", None, 10),
        ]);
        assert_eq!(filter_track_indices(&snap, ""), vec![0, 1]);
        assert_eq!(filter_track_indices(&snap, "   "), vec![0, 1]);
        assert_eq!(filter_track_indices(&snap, "夜曲"), vec![0]);
        assert_eq!(filter_track_indices(&snap, "周杰伦"), vec![0]);
        assert_eq!(filter_track_indices(&snap, "band"), vec![1]);
        assert_eq!(filter_track_indices(&snap, "other album"), vec![1]);
        assert_eq!(filter_track_indices(&snap, "01.flac"), vec![0]);
        assert!(filter_track_indices(&snap, "nothing").is_empty());
    }
}
