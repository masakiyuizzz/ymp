//! NetEase Cloud Music online provider service (`src/online`).
//!
//! # Credits
//!
//! The network protocol layer is provided by **CRIA** (`cria-api` 0.1.2, MIT
//! License, <https://github.com/alpaca-herd/cria>), a native Rust client for the
//! NetEase Cloud Music API running on the compio runtime. This module only adds
//! a dedicated worker thread, credential storage, catalog/audio/lyric parsing,
//! quality reporting, cache and download management. No CNMPlayer (AGPL-3.0)
//! code was copied; only public API usage and response field names were
//! consulted.
//!
//! # Threading model
//!
//! [`OnlineService::start`] spawns one dedicated thread named `ymp-online`. That
//! thread builds a thread-local `compio` runtime and a `cria::ApiClient` (both
//! `!Send` and never leave the thread) and runs an async command loop:
//!
//! - callers push [`OnlineRequest`]s through [`OnlineService::send`] /
//!   [`OnlineService::send_with`] / [`OnlineService::submit`] (non-blocking);
//! - every request has a caller-visible `request_id` and a `generation`;
//! - results, progress and unsolicited auth changes arrive as [`Event`]s on the
//!   handle (`recv`, `recv_timeout`, `try_recv`);
//! - most network commands run as independent compio tasks on the worker thread,
//!   so slow catalog requests or downloads do not block auth or other commands.
//!
//! ## Cancellation and generations
//!
//! - A `generation` is stamped on each request when it is sent. Scoped commands
//!   (search/catalog/audio/cache/download/lyrics/cover) belong to a generation;
//!   bumping the generation ([`OnlineService::bump_generation`] /
//!   [`OnlineService::set_generation`]) cancels in-flight scoped tasks and drops
//!   their late responses/progress (for example when the prefetch target or the
//!   active UI view changes).
//! - [`OnlineService::cancel_request`] sends `Command::Cancel { target_request_id }`
//!   which cancels one in-flight task; that task answers `Err(Cancelled)`.
//! - Auth/login/lifecycle commands are not generation-scoped; they can still be
//!   cancelled explicitly. `Command::SetGeneration` is internal and produces no
//!   response.
//!
//! ## Commands (see [`Command`])
//!
//! Lifecycle: `SetEnabled`, `SetSettings`, `AuthState`, `RefreshAccount`,
//! `Logout`, `Cancel`, `Shutdown`.
//! Login: `LoginQrStart`, `LoginQrPoll { key }`, `LoginQrCancel { key }`,
//! `LoginEmail { email, password }`, `LoginPhoneSendCode { phone, country_code }`,
//! `LoginPhoneSubmit { phone, captcha, country_code }`, `LoginCookie { cookie }`.
//! Catalog: `Search { query, kind, limit, offset }`,
//! `UserPlaylists { uid?, limit, offset }`, `PlaylistDetail { playlist_id }`,
//! `PlaylistTracks { playlist_id, limit, offset }`,
//! `RecommendedPlaylists { limit }`, `DailySongs`, `PersonalFm`,
//! `LikedSongs`, `SetSongLike { track_id, like }`,
//! `AlbumDetail { album_id }`, `ArtistDetail { artist_id }`,
//! `ArtistSongs { artist_id, limit, offset, order }`,
//! `ArtistAlbums { artist_id, limit, offset }`.
//! Audio: `ResolveAudio { track_id, quality }`,
//! `CacheAudio { track_id, quality, track? }`,
//! `DownloadAudio { track, quality, include_cover, include_lyrics }`.
//! Lyrics/cover: `FetchLyrics { track_id, refresh }`,
//! `FetchCover { track_id, url?, refresh }`,
//! `FetchPlaylistCover { playlist_id, url?, refresh }`.
//! Cache: `CleanupCache`, `ClearCache`, `ClearDownloads` (caller must confirm).
//!
//! Lifecycle/cleanup commands answer `Response::Ack` / `Response::Auth(_)` /
//! `Response::CacheReport(_)` / `Response::DownloadsCleared(_)`. Network
//! commands answer the matching [`Response`] variant or `ProviderError`.
//!
//! ## Events (see [`Event`])
//!
//! - `Response { request_id, result }` — exactly one per request that was not
//!   dropped as stale;
//! - `Progress { request_id, progress }` — throttled progress of `CacheAudio` /
//!   `DownloadAudio` (stages `Resolving → Downloading → Finalizing → Done`);
//! - `AuthChanged { auth }` — login/logout/expiry/enable changes;
//! - `Closed` — the worker thread is exiting (after a `Shutdown` response).
//!
//! ## Privacy
//!
//! Cookies, passwords, captchas, QR keys/URLs and complete signed media URLs
//! never appear in `Debug`/`Display` output, logs or error values. `AudioSource`
//! redacts its URL in `Debug`; `Command`, `AuthFile`, `QrLoginStart` and
//! `OnlineRequest` redact sensitive fields. Cache metadata never stores cookies
//! or signed URLs. The credential file is written with mode `0600` inside a
//! `0700` directory using an atomic temp-file + rename sequence.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::thread::JoinHandle;
use std::time::Duration;

pub mod auth;
pub mod cache;
pub mod client;
pub mod parse;
pub mod quality;
pub mod types;

#[cfg(test)]
mod tests;

pub use types::*;

/// A command addressed to the online worker, wrapped with an id and generation.
///
/// `Debug` delegates to [`Command`], which redacts credentials.
#[derive(Clone)]
pub struct OnlineRequest {
    /// Caller-chosen id echoed in every `Event::Response` / `Event::Progress`.
    pub request_id: u64,
    /// Generation stamped when sent; used to discard stale scoped results.
    pub generation: u64,
    pub command: Command,
}

impl OnlineRequest {
    pub fn new(request_id: u64, generation: u64, command: Command) -> Self {
        Self {
            request_id,
            generation,
            command,
        }
    }
}

impl fmt::Debug for OnlineRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnlineRequest")
            .field("request_id", &self.request_id)
            .field("generation", &self.generation)
            .field("command", &self.command)
            .finish()
    }
}

/// Commands accepted by the online worker.
///
/// `Debug` never prints credential material (passwords, captchas, cookies, QR
/// keys, phone numbers or e-mail addresses are shown as `<redacted>`).
#[derive(Clone)]
pub enum Command {
    /// Allow or block online operations. This is the only command that flips
    /// enablement directly: it updates the worker's live `settings.enabled`,
    /// cancels in-flight tasks and clears pending QR sessions when disabling,
    /// answers `Response::Auth` and emits `Event::AuthChanged`; credentials
    /// are kept until `Logout`.
    SetEnabled { enabled: bool },
    /// Replace runtime settings (timeout, cache budgets, default quality, ...).
    ///
    /// The `enabled` field of `settings` is ignored: enablement is owned by
    /// the worker and changes only through `SetEnabled`, a successful login
    /// (`true`) or `Logout` (`false`). A stale settings snapshot therefore
    /// never overrides a login/logout result. Answers `Response::Ack` and emits
    /// no `AuthChanged` (enablement cannot change here).
    SetSettings { settings: OnlineSettings },
    /// Internal: notify the worker that the shared generation advanced.
    /// Sent by [`OnlineService::bump_generation`] / `set_generation`; produces
    /// no response.
    SetGeneration { generation: u64 },
    /// Return the in-memory auth snapshot without network access.
    AuthState,
    /// Validate the stored session (`login_status`) and refresh account + VIP
    /// hints (`user_account`, `vip_info_v2` → `vip_info`).
    RefreshAccount,
    /// Request a QR login key + URL (800/801/802/803 are polled separately).
    LoginQrStart,
    /// Poll one QR login state: `Response::LoginQr(QrPollOutcome)`.
    LoginQrPoll { key: String },
    /// Forget a pending QR session (`None` = forget all).
    LoginQrCancel { key: Option<String> },
    /// E-mail + password login (`login`).
    LoginEmail { email: String, password: String },
    /// Send an SMS login captcha (`captcha_sent`).
    LoginPhoneSendCode { phone: String, country_code: String },
    /// Submit phone + SMS captcha (`login_cellphone`).
    LoginPhoneSubmit {
        phone: String,
        captcha: String,
        country_code: String,
    },
    /// Import a cookie string; validated with `login_status` before saving.
    LoginCookie { cookie: String },
    /// Best-effort remote logout, delete auth file, clear session, cancel
    /// in-flight tasks; `enabled` becomes `false`.
    Logout,
    /// `cloudsearch` for songs / albums / artists / playlists.
    Search {
        query: String,
        kind: SearchKind,
        limit: u32,
        offset: u32,
    },
    /// User playlists (created + subscribed); `uid = None` means current user.
    UserPlaylists {
        uid: Option<i64>,
        limit: u32,
        offset: u32,
    },
    /// Playlist detail (`playlist_detail`).
    PlaylistDetail { playlist_id: i64 },
    /// One page of playlist tracks (`playlist_detail` snapshot →
    /// `playlist_tracks_page`).
    PlaylistTracks {
        playlist_id: i64,
        limit: u32,
        offset: u32,
    },
    /// Recommended playlists (`personalized`, works anonymous or signed in).
    RecommendedPlaylists { limit: u32 },
    /// Daily recommended songs (`recommend_songs_v1`, requires login; never
    /// cached on disk).
    DailySongs,
    /// Personal FM tracks (`personal_fm`, requires login; never cached on
    /// disk).
    PersonalFm,
    /// Current user's liked song ids (`likelist`, requires login; parsed from
    /// `ids` / `data.ids` / `data` array, positive ids deduplicated + sorted).
    LikedSongs,
    /// Like or unlike one song for the current user (`song_like`, requires
    /// login; `track_id` must be positive). Answers
    /// `Response::SongLike { track_id, liked }` echoing the requested state.
    SetSongLike { track_id: i64, like: bool },
    /// Album detail with songs (`album`).
    AlbumDetail { album_id: i64 },
    /// Artist detail with hot songs (`artists`).
    ArtistDetail { artist_id: i64 },
    /// Artist songs page (`artist_songs`).
    ArtistSongs {
        artist_id: i64,
        limit: u32,
        offset: u32,
        order: ArtistSongOrder,
    },
    /// Artist albums page (`artist_album`).
    ArtistAlbums {
        artist_id: i64,
        limit: u32,
        offset: u32,
    },
    /// Resolve a playable URL (`song_url_v1`, legacy `song_url` fallback).
    ResolveAudio { track_id: i64, quality: Quality },
    /// Resolve and cache a full audio file under `cache/netease/audio/...`.
    /// `track` supplies optional metadata for the offline `meta.json`.
    CacheAudio {
        track_id: i64,
        quality: Quality,
        track: Option<OnlineTrack>,
    },
    /// Resolve (`song_download_url_v1` → `song_url_v1` → `song_url`) and save
    /// a track under `downloads/netease/<artist>/<album>/...`.
    DownloadAudio {
        track: OnlineTrack,
        quality: Quality,
        include_cover: bool,
        include_lyrics: bool,
    },
    /// Fetch raw lyrics (`lyric_new`), using `lyrics/<id>.json` cache unless
    /// `refresh` is true.
    FetchLyrics { track_id: i64, refresh: bool },
    /// Fetch and cache a cover; `url = None` tries cached metadata then
    /// `song_detail`.
    FetchCover {
        track_id: i64,
        url: Option<String>,
        refresh: bool,
    },
    /// Fetch and cache a playlist cover under `covers/playlists/<id>.<ext>`;
    /// `url = None` only serves a cache hit (a miss returns an error).
    FetchPlaylistCover {
        playlist_id: i64,
        url: Option<String>,
        refresh: bool,
    },
    /// Cancel one in-flight request (`Cancel` itself answers `Ack`).
    Cancel { target_request_id: u64 },
    /// Evict cache entries by age/size and remove orphan `.part` files.
    /// `protected_tracks` is merged with the worker's active operations
    /// (current/next playback, pending resolution, in-flight transfers) and
    /// those files are never removed.
    CleanupCache { protected_tracks: HashSet<i64> },
    /// Clear `cache/netease` (keeps protected + in-flight track files; never
    /// touches downloads).
    ClearCache { protected_tracks: HashSet<i64> },
    /// Clear `downloads/netease` (caller must have explicit user confirmation).
    /// `protected_dirs` is merged with the album directories of active
    /// downloads so in-progress download output is never deleted.
    ClearDownloads { protected_dirs: Vec<PathBuf> },
    /// Graceful shutdown: answer `Ack`, emit `Closed`, stop the worker thread.
    Shutdown,
}

impl Command {
    /// Commands whose results belong to a generation and can be dropped when it
    /// advances.
    pub(crate) fn is_scoped(&self) -> bool {
        matches!(
            self,
            Command::Search { .. }
                | Command::UserPlaylists { .. }
                | Command::PlaylistDetail { .. }
                | Command::PlaylistTracks { .. }
                | Command::RecommendedPlaylists { .. }
                | Command::DailySongs
                | Command::PersonalFm
                | Command::AlbumDetail { .. }
                | Command::ArtistDetail { .. }
                | Command::ArtistSongs { .. }
                | Command::ArtistAlbums { .. }
                | Command::ResolveAudio { .. }
                | Command::CacheAudio { .. }
                | Command::DownloadAudio { .. }
                | Command::FetchLyrics { .. }
                | Command::FetchCover { .. }
                | Command::FetchPlaylistCover { .. }
        )
    }

    /// Track id associated with the command, used to protect active files from
    /// cleanup.
    pub(crate) fn track_id(&self) -> Option<i64> {
        match self {
            Command::ResolveAudio { track_id, .. }
            | Command::CacheAudio { track_id, .. }
            | Command::FetchLyrics { track_id, .. }
            | Command::FetchCover { track_id, .. } => Some(*track_id),
            Command::DownloadAudio { track, .. } => Some(track.id),
            _ => None,
        }
    }

    /// Single-flight dedup key for cache/download/lyrics/cover operations.
    pub(crate) fn dedup_key(&self) -> Option<String> {
        match self {
            Command::CacheAudio {
                track_id, quality, ..
            } => Some(format!("cache:{track_id}:{}", quality.as_str())),
            Command::DownloadAudio {
                track, quality, ..
            } => Some(format!("download:{}:{}", track.id, quality.as_str())),
            Command::FetchCover {
                track_id,
                refresh: false,
                ..
            } => Some(format!("cover:{track_id}")),
            Command::FetchPlaylistCover {
                playlist_id,
                refresh: false,
                ..
            } => Some(format!("playlist_cover:{playlist_id}")),
            Command::FetchLyrics {
                track_id,
                refresh: false,
            } => Some(format!("lyrics:{track_id}")),
            _ => None,
        }
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::SetEnabled { enabled } => f
                .debug_struct("SetEnabled")
                .field("enabled", enabled)
                .finish(),
            Command::SetSettings { settings } => f
                .debug_struct("SetSettings")
                .field("settings", settings)
                .finish(),
            Command::SetGeneration { generation } => f
                .debug_struct("SetGeneration")
                .field("generation", generation)
                .finish(),
            Command::AuthState => f.write_str("AuthState"),
            Command::RefreshAccount => f.write_str("RefreshAccount"),
            Command::LoginQrStart => f.write_str("LoginQrStart"),
            Command::LoginQrPoll { .. } => f.write_str("LoginQrPoll { key: <redacted> }"),
            Command::LoginQrCancel { .. } => f.write_str("LoginQrCancel { key: <redacted> }"),
            Command::LoginEmail { .. } => {
                f.write_str("LoginEmail { email: <redacted>, password: <redacted> }")
            }
            Command::LoginPhoneSendCode { .. } => {
                f.write_str("LoginPhoneSendCode { phone: <redacted>, country_code: <redacted> }")
            }
            Command::LoginPhoneSubmit { .. } => f.write_str(
                "LoginPhoneSubmit { phone: <redacted>, captcha: <redacted>, country_code: <redacted> }",
            ),
            Command::LoginCookie { .. } => f.write_str("LoginCookie { cookie: <redacted> }"),
            Command::Logout => f.write_str("Logout"),
            Command::Search {
                query,
                kind,
                limit,
                offset,
            } => f
                .debug_struct("Search")
                .field("query", query)
                .field("kind", kind)
                .field("limit", limit)
                .field("offset", offset)
                .finish(),
            Command::UserPlaylists {
                uid,
                limit,
                offset,
            } => f
                .debug_struct("UserPlaylists")
                .field("uid", uid)
                .field("limit", limit)
                .field("offset", offset)
                .finish(),
            Command::PlaylistDetail { playlist_id } => f
                .debug_struct("PlaylistDetail")
                .field("playlist_id", playlist_id)
                .finish(),
            Command::PlaylistTracks {
                playlist_id,
                limit,
                offset,
            } => f
                .debug_struct("PlaylistTracks")
                .field("playlist_id", playlist_id)
                .field("limit", limit)
                .field("offset", offset)
                .finish(),
            Command::RecommendedPlaylists { limit } => f
                .debug_struct("RecommendedPlaylists")
                .field("limit", limit)
                .finish(),
            Command::DailySongs => f.write_str("DailySongs"),
            Command::PersonalFm => f.write_str("PersonalFm"),
            Command::LikedSongs => f.write_str("LikedSongs"),
            Command::SetSongLike { track_id, like } => f
                .debug_struct("SetSongLike")
                .field("track_id", track_id)
                .field("like", like)
                .finish(),
            Command::AlbumDetail { album_id } => f
                .debug_struct("AlbumDetail")
                .field("album_id", album_id)
                .finish(),
            Command::ArtistDetail { artist_id } => f
                .debug_struct("ArtistDetail")
                .field("artist_id", artist_id)
                .finish(),
            Command::ArtistSongs {
                artist_id,
                limit,
                offset,
                order,
            } => f
                .debug_struct("ArtistSongs")
                .field("artist_id", artist_id)
                .field("limit", limit)
                .field("offset", offset)
                .field("order", order)
                .finish(),
            Command::ArtistAlbums {
                artist_id,
                limit,
                offset,
            } => f
                .debug_struct("ArtistAlbums")
                .field("artist_id", artist_id)
                .field("limit", limit)
                .field("offset", offset)
                .finish(),
            Command::ResolveAudio {
                track_id, quality,
            } => f
                .debug_struct("ResolveAudio")
                .field("track_id", track_id)
                .field("quality", quality)
                .finish(),
            Command::CacheAudio {
                track_id,
                quality,
                track,
            } => f
                .debug_struct("CacheAudio")
                .field("track_id", track_id)
                .field("quality", quality)
                .field("has_track", &track.is_some())
                .finish(),
            Command::DownloadAudio {
                track,
                quality,
                include_cover,
                include_lyrics,
            } => f
                .debug_struct("DownloadAudio")
                .field("track_id", &track.id)
                .field("quality", quality)
                .field("include_cover", include_cover)
                .field("include_lyrics", include_lyrics)
                .finish(),
            Command::FetchLyrics { track_id, refresh } => f
                .debug_struct("FetchLyrics")
                .field("track_id", track_id)
                .field("refresh", refresh)
                .finish(),
            Command::FetchCover {
                track_id,
                url,
                refresh,
            } => f
                .debug_struct("FetchCover")
                .field("track_id", track_id)
                .field("url", &url.as_ref().map(|u| parse::redact_url(u)))
                .field("refresh", refresh)
                .finish(),
            Command::FetchPlaylistCover {
                playlist_id,
                url,
                refresh,
            } => f
                .debug_struct("FetchPlaylistCover")
                .field("playlist_id", playlist_id)
                .field("url", &url.as_ref().map(|u| parse::redact_url(u)))
                .field("refresh", refresh)
                .finish(),
            Command::Cancel {
                target_request_id,
            } => f
                .debug_struct("Cancel")
                .field("target_request_id", target_request_id)
                .finish(),
            Command::CleanupCache { protected_tracks } => f
                .debug_struct("CleanupCache")
                .field("protected_tracks", &protected_tracks.len())
                .finish(),
            Command::ClearCache { protected_tracks } => f
                .debug_struct("ClearCache")
                .field("protected_tracks", &protected_tracks.len())
                .finish(),
            Command::ClearDownloads { protected_dirs } => f
                .debug_struct("ClearDownloads")
                .field("protected_dirs", &protected_dirs.len())
                .finish(),
            Command::Shutdown => f.write_str("Shutdown"),
        }
    }
}

/// Successful response payload, matched to the command that produced it.
#[derive(Debug, Clone)]
pub enum Response {
    /// Lifecycle/settings/cancel/logout-without-error acknowledgements.
    Ack,
    /// `AuthState`, `RefreshAccount`, `Logout`, `SetEnabled`, and successful
    /// email/phone/cookie logins.
    Auth(AuthSnapshot),
    /// `LoginQrStart`: key, URL and renderable matrix.
    LoginQrStart(QrLoginStart),
    /// `LoginQrPoll`: 800/801/802/803 state; `auth` is set for 803.
    LoginQr(QrPollOutcome),
    /// `Search`.
    Search(SearchOutcome),
    /// `UserPlaylists`.
    UserPlaylists(Page<OnlinePlaylist>),
    /// `PlaylistDetail`.
    PlaylistDetail(OnlinePlaylistDetail),
    /// `PlaylistTracks`.
    PlaylistTracks(Page<OnlineTrack>),
    /// `RecommendedPlaylists`.
    RecommendedPlaylists(Page<OnlinePlaylist>),
    /// `DailySongs`.
    DailySongs(Page<OnlineTrack>),
    /// `PersonalFm`.
    PersonalFm(Page<OnlineTrack>),
    /// `LikedSongs` (positive ids, deduplicated and sorted ascending).
    LikedSongs(Vec<i64>),
    /// `SetSongLike` (echoes the applied `track_id` and desired `liked`).
    SongLike { track_id: i64, liked: bool },
    /// `AlbumDetail`.
    Album(OnlineAlbum),
    /// `ArtistDetail`.
    Artist(OnlineArtistDetail),
    /// `ArtistSongs`.
    ArtistSongs(Page<OnlineTrack>),
    /// `ArtistAlbums`.
    ArtistAlbums(Page<OnlineAlbumSummary>),
    /// `ResolveAudio`.
    Audio(AudioSource),
    /// `CacheAudio` (new or cache hit).
    CachedAudio(CachedAudio),
    /// `FetchLyrics`.
    Lyrics(LyricPayload),
    /// `FetchCover`.
    Cover(CoverResult),
    /// `FetchPlaylistCover`.
    PlaylistCover(PlaylistCover),
    /// `DownloadAudio`.
    Download(DownloadResult),
    /// `CleanupCache` / `ClearCache`.
    CacheReport(SweepReport),
    /// `ClearDownloads`.
    DownloadsCleared(SweepReport),
}

/// Events emitted by the online worker.
#[derive(Debug, Clone)]
pub enum Event {
    /// Exactly one response per request that was not dropped as stale.
    Response {
        request_id: u64,
        result: Result<Response, ProviderError>,
    },
    /// Throttled transfer progress (only for `CacheAudio` / `DownloadAudio`).
    Progress { request_id: u64, progress: Progress },
    /// Unsolicited auth/enablement change (login, logout, expiry, enable).
    AuthChanged { auth: AuthSnapshot },
    /// Worker thread is exiting (sent after the `Shutdown` response).
    Closed,
}

struct QueueInner {
    items: VecDeque<OnlineRequest>,
    waker: Option<Waker>,
    closed: bool,
}

/// Single-producer/multi-consumer ready queue bridging the handle threads and
/// the compio worker loop (the worker awaits [`CommandQueue::recv`]).
pub(crate) struct CommandQueue {
    inner: Mutex<QueueInner>,
}

impl CommandQueue {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                items: VecDeque::new(),
                waker: None,
                closed: false,
            }),
        }
    }

    /// Push a request and wake the worker; returns `false` once closed.
    pub(crate) fn push(&self, request: OnlineRequest) -> bool {
        let waker = {
            let mut inner = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
            if inner.closed {
                return false;
            }
            inner.items.push_back(request);
            inner.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    /// Close the queue; pending items are still delivered, then `recv` yields `None`.
    pub(crate) fn close(&self) {
        let waker = {
            let mut inner = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
            inner.closed = true;
            inner.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) async fn recv(&self) -> Option<OnlineRequest> {
        std::future::poll_fn(|cx| {
            let mut inner = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
            if let Some(item) = inner.items.pop_front() {
                return Poll::Ready(Some(item));
            }
            if inner.closed {
                return Poll::Ready(None);
            }
            inner.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

/// Handle to the dedicated online worker thread.
///
/// `send*` methods never block on network I/O; results are read as [`Event`]s
/// from the handle. Dropping the handle performs a graceful [`shutdown`]
/// (sends `Shutdown`, closes the queue, joins the worker thread).
///
/// [`shutdown`]: OnlineService::shutdown
pub struct OnlineService {
    queue: Arc<CommandQueue>,
    events: Receiver<Event>,
    generation: Arc<AtomicU64>,
    next_request_id: AtomicU64,
    thread: Option<JoinHandle<()>>,
    shutdown_sent: bool,
}

impl OnlineService {
    /// Start the worker thread with the given paths and initial settings.
    ///
    /// No network request is sent at startup. When `settings.enabled` is true
    /// and `settings.clean_on_startup` is set, one local cache cleanup pass runs
    /// on the worker thread.
    pub fn start(paths: OnlinePaths, settings: OnlineSettings) -> Result<Self, ProviderError> {
        let queue = Arc::new(CommandQueue::new());
        let (tx, rx): (Sender<Event>, Receiver<Event>) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let worker_queue = queue.clone();
        let worker_generation = generation.clone();
        let thread = std::thread::Builder::new()
            .name("ymp-online".to_string())
            .spawn(move || {
                client::worker_main(paths, settings, worker_queue, tx, worker_generation);
            })
            .map_err(|err| ProviderError::Internal {
                detail: format!("could not start online worker ({})", err.kind()),
            })?;
        Ok(Self {
            queue,
            events: rx,
            generation,
            next_request_id: AtomicU64::new(1),
            thread: Some(thread),
            shutdown_sent: false,
        })
    }

    /// Send a command with an auto-assigned `request_id` (starting at 1) and the
    /// current generation. Returns the assigned `request_id`.
    pub fn send(&self, command: Command) -> Result<u64, ProviderError> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        self.send_with(request_id, command)
    }

    /// Send a command with a caller-chosen `request_id` and the current
    /// generation. Returns `request_id`.
    pub fn send_with(&self, request_id: u64, command: Command) -> Result<u64, ProviderError> {
        self.next_request_id
            .fetch_max(request_id.saturating_add(1), Ordering::Relaxed);
        let request = OnlineRequest {
            request_id,
            generation: self.generation.load(Ordering::SeqCst),
            command,
        };
        self.submit(request)?;
        Ok(request_id)
    }

    /// Submit a fully-formed request (explicit `request_id` and `generation`).
    /// Requests whose scoped generation is older than the current one are
    /// discarded by the worker without a response.
    pub fn submit(&self, request: OnlineRequest) -> Result<(), ProviderError> {
        let worker_dead = self
            .thread
            .as_ref()
            .map(|thread| thread.is_finished())
            .unwrap_or(true);
        if self.shutdown_sent || worker_dead || !self.queue.push(request) {
            return Err(ProviderError::WorkerUnavailable);
        }
        Ok(())
    }

    /// Bump the shared generation: cancels in-flight scoped tasks and drops
    /// their late responses/progress. Returns the new generation.
    pub fn bump_generation(&self) -> u64 {
        let next = self
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        self.notify_generation(next);
        next
    }

    /// Set the shared generation explicitly (see [`bump_generation`]).
    ///
    /// [`bump_generation`]: OnlineService::bump_generation
    pub fn set_generation(&self, generation: u64) -> u64 {
        self.generation.store(generation, Ordering::SeqCst);
        self.notify_generation(generation);
        generation
    }

    fn notify_generation(&self, generation: u64) {
        if self.shutdown_sent {
            return;
        }
        let _ = self.queue.push(OnlineRequest {
            request_id: 0,
            generation,
            command: Command::SetGeneration { generation },
        });
    }

    /// Current shared generation.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Ask the worker to cancel one in-flight request. The `Cancel` command
    /// itself answers `Ack`; the cancelled target answers `Err(Cancelled)`.
    pub fn cancel_request(&self, target_request_id: u64) -> Result<u64, ProviderError> {
        self.send(Command::Cancel { target_request_id })
    }

    /// Non-blocking poll for the next event.
    pub fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Wait for the next event with a timeout.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Event, RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Block until the next event (returns `Err` after the worker exits).
    pub fn recv(&self) -> Result<Event, RecvError> {
        self.events.recv()
    }

    /// Whether the worker thread is still alive.
    pub fn is_running(&self) -> bool {
        self.thread
            .as_ref()
            .map(|thread| !thread.is_finished())
            .unwrap_or(false)
    }

    /// Gracefully stop the worker (idempotent). Sends `Shutdown`, closes the
    /// command queue and joins the worker thread.
    pub fn shutdown(&mut self) {
        if !self.shutdown_sent {
            self.shutdown_sent = true;
            let _ = self.queue.push(OnlineRequest {
                request_id: 0,
                generation: self.generation.load(Ordering::SeqCst),
                command: Command::Shutdown,
            });
            self.queue.close();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for OnlineService {
    fn drop(&mut self) {
        self.shutdown();
    }
}
