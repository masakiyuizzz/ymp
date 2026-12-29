//! Pure playback-domain types and state machines.
//!
//! Nothing in here touches the terminal, audio devices or the UI, so every
//! rule from docs/ymp.md §4.1–4.2 can be unit tested without a running app.
#![allow(dead_code, unused_imports)]

pub mod history;
pub mod mode;
pub mod queue;
pub mod rng;
pub mod track;
pub mod track_source;

pub use history::History;
pub use mode::{PlaybackMode, PlaybackOrder, Preset, Repeat};
pub use queue::{AdvanceOutcome, Queue, RemoveOutcome};
pub use rng::{shuffle, ShuffleRng, SplitMix64};
pub use track::{CoverRef, LibrarySnapshot, Track};
pub use track_source::{
    is_remote_path, is_remote_uri, netease_song_id, netease_song_path, online_track_to_track,
    parse_remote_uri, placeholder_remote_track, remote_key, remote_path, remote_uri,
    source_of_path, track_is_remote, track_netease_song_id, track_source, RemoteUri, TrackSource,
    NETEASE_PROVIDER, ONLINE_URI_PREFIX, REMOTE_KIND_SONG,
};

pub mod cover_probe;
pub mod index;
pub mod library;
pub mod lyrics;
pub mod playlist;
pub mod view;

#[cfg(test)]
mod test_support;

pub use cover_probe::{has_embedded_cover, CoverProbeStats};
pub use index::{CacheLoad, FileFingerprint, IndexCache, IndexEntry, INDEX_SCHEMA_VERSION};
pub use library::{
    load_cached_snapshot, scan_and_cache, scan_library, LibraryDiff, ScanOutcome, ScanProgress,
    ScanSettings, ScanStats,
};
pub use lyrics::{
    load_lyrics, load_lyrics_for_track, parse_lrc, parse_online_lyrics, LyricLine, LyricWord,
    Lyrics, LyricsSource, LyricsView, LyricViewLine, LINE_PROGRESS_FALLBACK_MS,
    TRANSLATION_ALIGN_TOLERANCE_MS,
};
pub use playlist::{LoadedPlaylist, PlaylistEntry, PlaylistError};
pub use view::{build_view, BrowseView, Group};
