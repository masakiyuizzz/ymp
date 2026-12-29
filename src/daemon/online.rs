//! Online provider integration host for one daemon session (protocol v2).
//!
//! # Contract summary (hand-off contract for UI-2)
//!
//! ## Lazy lifecycle
//!
//! Every session owns an `OnlineHost` (cheap, no thread, no network). The
//! W4 `online::OnlineService` worker thread is created **only on demand**:
//!
//! - non-forced online operations (catalog/audio/lyrics/cover/refresh/playback
//!   resolution/prefetch) start the worker when
//!   `providers.netease.enabled == true`. Anonymous browsing works without a
//!   credential file: the worker decides whether a request is anonymously
//!   allowed and returns `NotAuthenticated` / `EmptyUrl { LoginRequired }`
//!   for login-required operations (personal playlists, writes, high-quality
//!   playback, ...);
//! - explicit login commands (`online_login_*`) may start the worker while
//!   `enabled = false` (the user clicked "sign in"); no request is sent until
//!   the client actually calls one of those commands;
//! - with the default `enabled = false` config the worker is never created,
//!   no online request is issued and `OnlineStatusDto::worker_started` /
//!   `requests_sent` stay `false` / `0`;
//! - `online_status`, `online_auth_state`, config write-back commands, cached
//!   `online_cache_audio` / `online_lyrics` / `online_cover` hits and local
//!   cache maintenance never start the worker;
//! - a daemon shutdown always stops the worker (`OnlineHost::shutdown`), and
//!   logout stops it too after credentials are cleared.
//!
//! ## Config mapping
//!
//! | config | online |
//! | --- | --- |
//! | `providers.netease.enabled` | `OnlineSettings.enabled` (+ config write-back on login/logout) |
//! | `providers.netease.quality` | `OnlineSettings.quality` (all 10 tiers map 1:1) |
//! | `providers.netease.cache.directory` | `OnlinePaths.cache_dir` |
//! | `providers.netease.cache.max_size_mb` | `OnlineSettings.cache_max_mb` |
//! | `providers.netease.cache.max_age_days` | `OnlineSettings.cache_max_age_days` |
//! | `providers.netease.cache.clean_on_startup` | `OnlineSettings.clean_on_startup` |
//! | `providers.netease.download.directory` | `OnlinePaths.download_dir` |
//! | `providers.netease.download.transcode` | `OnlineSettings.download_transcode` (`aac` stays a W4 placeholder) |
//! | (no config key) | `OnlineSettings.timeout_secs = 15` |
//! | `<config_root>/providers/netease/auth.json` | `OnlinePaths.auth_path` |
//!
//! Directories: trimmed; empty → default (`~/Music/ymp/cache` /
//! `~/Music/ymp/downloads`); `~/` expands against the derived home; relative
//! paths resolve against the daemon cwd; everything becomes absolute. The
//! home directory is derived from `Paths::from_home` when the config root ends
//! in `.config/ym/ymp` (keeps daemon tests hermetic) and falls back to
//! `$HOME`.
//!
//! Config write-back failures never corrupt in-memory state: the new value is
//! kept in memory and an `online_notice` (plus a plain notice) with code
//! `config_write_failed` is broadcast.
//!
//! ## RPC / event mapping (see `daemon::protocol`)
//!
//! Sync (answered inside the actor, never block on the network):
//! `online_status`, `online_auth_state`, `online_set_enabled`,
//! `online_set_quality`, `online_play`, cached hits for
//! `online_cache_audio`/`online_lyrics`/`online_cover`, and local cache
//! sweeps when the worker is not running.
//!
//! Async (actor registers the RPC, forwards a W4 `Command`, answers the
//! original client when `Event::Response` arrives, so the actor loop, audio
//! and other clients never block): `online_refresh_account`, `online_logout`
//! (when the worker is running), all `online_login_*`, catalog
//! (`online_search`, `online_user_playlists`, `online_playlist_detail`,
//! `online_playlist_tracks`, `online_album`, `online_artist`,
//! `online_artist_songs`, `online_artist_albums`), `online_resolve_audio`,
//! cache-miss `online_cache_audio`, `online_download_audio`,
//! `online_lyrics`, `online_cover`, and cache sweeps while the worker runs.
//!
//! Events (broadcast to every client):
//! - `online_progress`: worker `Event::Progress` (request_id, optional rpc_id,
//!   track_id, kind, stage, bytes_done/total, cancellable);
//! - `online_auth_changed`: `Event::AuthChanged`, any `Response::Auth` and QR
//!   authorization; also triggers the `enabled` config write-back;
//! - `online_notice`: structured notice/error (`kind`, `code`, `message`,
//!   `track_id`, `request_id`, `retryable`, `needs_login`).
//!
//! Sensitive input (passwords/captchas/cookies/QR keys/phone) only travels in
//! `SecretString` fields; signed audio URLs never leave the daemon.
//!
//! ## Playback, prefetch, snapshot and offline semantics
//!
//! - Remote tracks are `Track`s whose `path` is `online://netease/song/<id>`
//!   (see `core::track_source`). Queue/status keep exposing that URI so the UI
//!   can recognise remote entries.
//! - Resolution order for a remote current track:
//!   1. exact-quality cache hit (`cache/netease/audio/<id>/<quality>.*`) →
//!      handed to the engine through the backend cache resolver, no worker,
//!      no network;
//!   2. any other cached quality of the same track → offline fallback, no
//!      worker, no network;
//!   3. otherwise `CacheAudio` through the lazily started worker (progress
//!      events; the result path is read back from disk by the backend).
//!   While resolving, `StatusSnapshot.buffering = true` (state stays
//!   `playing` when autoplay was requested, `paused` otherwise).
//! - Any resolution/playback failure keeps the queue entry, pauses the session
//!   (`state = paused`, `buffering = false`), and emits `online_notice` +
//!   `notice`; remote failures are **never auto-skipped** (local missing/bad
//!   files keep the existing auto-skip). Manual `next`/`prev` still works.
//!   A resume (`play`/`toggle` while paused) retries resolution.
//! - Prefetch: when the current track is playing, `playback.prefetch_next`
//!   is true and the next queued track is remote and not cached, the actor
//!   issues a generation-checked `CacheAudio` in the background. Track
//!   changes cancel superseded requests via `Command::Cancel`; a prefetch
//!   request is reused when the track becomes current; once ready the existing
//!   gapless `SetNext` path preloads the cached file. Prefetch failures are
//!   silent (the real load reports errors).
//! - Snapshot: remote queue entries persist as URI strings (`queue`/`now`)
//!   plus a `remote_tracks` metadata map so titles survive without a cache.
//!   Restore never starts the worker and never pops a login: cached remote
//!   tracks load offline, uncached ones stay queued as paused/awaiting the
//!   next explicit play or reconnection, with a warning notice.
//! - Local-first: with online disabled / logged out / offline, scanning,
//!   browsing, local playback, lyrics and settings are untouched; online
//!   failures only affect remote commands/entries.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(test)]
use std::sync::mpsc::{self, Receiver, Sender};
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
#[cfg(test)]
use crate::online::Response;

use crate::config::{self, Config, NeteaseQuality, Paths};
use crate::core::track_source::{online_track_to_track, placeholder_remote_track};
use crate::core::Track;
use crate::online::{
    self, auth, cache, AccountSummary, AudioEndpoint, AudioSource, AuthSnapshot, AuthState,
    CachedAudio, Command, CoverResult, DownloadResult, DownloadTranscode, Event, LyricPayload,
    OnlineAlbum, OnlineAlbumRef, OnlineAlbumSummary, OnlineArtist, OnlineArtistDetail,
    OnlineArtistSummary, OnlinePaths, OnlinePlaylist, OnlinePlaylistDetail, OnlineService,
    OnlineSettings, OnlineTrack, Page, PlaylistCover, Progress, ProviderError, QrLoginStart,
    QrPollOutcome, QrPollState, Quality, SearchKind, SearchOutcome, SweepReport, VipInfoHint,
};

use super::protocol::{
    ErrorCode, Notice, NoticeKind, OnlineAccountInfo, OnlineAlbumDto, OnlineAlbumRefDto,
    OnlineAlbumSummaryDto, OnlineArtistDetailDto, OnlineArtistDto, OnlineArtistOrder,
    OnlineArtistSummaryDto, OnlineAudioDto, OnlineAuthSnapshotDto, OnlineAuthState,
    OnlineCacheReportDto, OnlineCachedAudioDto, OnlineCoverDto, OnlineDownloadDto,
    OnlineLikedSongsDto, OnlineLoginQrPollDto, OnlineLoginQrStartDto, OnlineLyricsDto,
    OnlineNoticeEvent, OnlinePage, OnlineSongLikeDto,
    OnlinePlaylistCoverDto, OnlinePlaylistDetailDto, OnlinePlaylistDto, OnlineProgressEvent,
    OnlineQuality,
    OnlineQrMatrixDto, OnlineQrPollState, OnlineSearchKind, OnlineSearchResultDto,
    OnlineStatusDto, OnlineTrackDto, OnlineTransferKind, OnlineTransferStage, OnlineVipHint,
    RpcError, RpcResult,
};

/// Default cache directory (matching `config::OnlineCacheConfig::default`).
pub const DEFAULT_CACHE_DIR: &str = "~/Music/ymp/cache";
/// Default downloads directory (matching `config::OnlineDownloadConfig::default`).
pub const DEFAULT_DOWNLOAD_DIR: &str = "~/Music/ymp/downloads";
/// Fixed per-request timeout (seconds) until config grows a dedicated key.
pub const DEFAULT_TIMEOUT_SECS: u64 = 15;

// ---------------------------------------------------------------------------
// Config mapping
// ---------------------------------------------------------------------------

/// Home directory used to expand `~/` in online cache/download paths.
///
/// `Paths::from_home(home)` produces `<home>/.config/ym/ymp`; when the config
/// root has that shape the original home is recovered so daemon tests using a
/// temporary home stay hermetic. Otherwise (XDG / `--config-dir` / custom
/// config file) `$HOME` is used.
pub fn default_home_for_paths(paths: &Paths) -> Option<PathBuf> {
    let root = paths.config_root();
    let file = root.file_name();
    let parent = root.parent();
    let grand = parent.and_then(|p| p.parent());
    let great = grand.and_then(|p| p.parent());
    if file == Some(std::ffi::OsStr::new("ymp"))
        && parent.and_then(|p| p.file_name()) == Some(std::ffi::OsStr::new("ym"))
        && grand.and_then(|p| p.file_name()) == Some(std::ffi::OsStr::new(".config"))
    {
        if let Some(home) = great {
            return Some(home.to_path_buf());
        }
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Expand an online directory setting into an absolute path.
///
/// Rules (deterministic, unit-tested):
/// - surrounding whitespace is ignored; an empty value falls back to
///   `fallback_raw` (the config default string);
/// - `~` / `~/rest` expand against `home`; without a home they are treated as
///   relative (`cwd/rest`);
/// - relative results resolve against `cwd`;
/// - absolute paths are kept as-is.
pub fn expand_online_dir(
    raw: &str,
    home: Option<&Path>,
    cwd: &Path,
    fallback_raw: &str,
) -> PathBuf {
    let trimmed = raw.trim();
    let chosen = if trimmed.is_empty() {
        fallback_raw.trim()
    } else {
        trimmed
    };
    let expanded = if chosen == "~" {
        match home {
            Some(home) => home.to_path_buf(),
            None => PathBuf::new(),
        }
    } else if let Some(rest) = chosen.strip_prefix("~/") {
        match home {
            Some(home) => home.join(rest),
            None => PathBuf::from(rest),
        }
    } else {
        PathBuf::from(chosen)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

/// Map config -> `OnlinePaths` (auth file next to `config.toml`).
pub fn online_paths_from_config(
    config: &Config,
    paths: &Paths,
    home: Option<&Path>,
    cwd: &Path,
) -> OnlinePaths {
    OnlinePaths {
        auth_path: paths
            .config_root()
            .join("providers")
            .join("netease")
            .join("auth.json"),
        cache_dir: expand_online_dir(
            &config.providers.netease.cache.directory,
            home,
            cwd,
            DEFAULT_CACHE_DIR,
        ),
        download_dir: expand_online_dir(
            &config.providers.netease.download.directory,
            home,
            cwd,
            DEFAULT_DOWNLOAD_DIR,
        ),
    }
}

/// Map a config quality tier onto `online::Quality` (all 10 tiers 1:1).
pub fn online_quality_from_config(quality: NeteaseQuality) -> Quality {
    match quality {
        NeteaseQuality::Standard => Quality::Standard,
        NeteaseQuality::Higher => Quality::Higher,
        NeteaseQuality::Exhigh => Quality::Exhigh,
        NeteaseQuality::Lossless => Quality::Lossless,
        NeteaseQuality::Hires => Quality::Hires,
        NeteaseQuality::Jyeffect => Quality::Jyeffect,
        NeteaseQuality::Vivid => Quality::Vivid,
        NeteaseQuality::Sky => Quality::Sky,
        NeteaseQuality::Dolby => Quality::Dolby,
        NeteaseQuality::Jymaster => Quality::Jymaster,
    }
}

/// Reverse mapping used when persisting a quality chosen over RPC.
pub fn config_quality_from_online(quality: Quality) -> NeteaseQuality {
    match quality {
        Quality::Standard => NeteaseQuality::Standard,
        Quality::Higher => NeteaseQuality::Higher,
        Quality::Exhigh => NeteaseQuality::Exhigh,
        Quality::Lossless => NeteaseQuality::Lossless,
        Quality::Hires => NeteaseQuality::Hires,
        Quality::Jyeffect => NeteaseQuality::Jyeffect,
        Quality::Vivid => NeteaseQuality::Vivid,
        Quality::Sky => NeteaseQuality::Sky,
        Quality::Dolby => NeteaseQuality::Dolby,
        Quality::Jymaster => NeteaseQuality::Jymaster,
    }
}

/// Map config -> `OnlineSettings` for the W4 worker.
pub fn online_settings_from_config(config: &Config) -> OnlineSettings {
    let netease = &config.providers.netease;
    OnlineSettings {
        enabled: netease.enabled,
        quality: online_quality_from_config(netease.quality),
        cache_max_mb: netease.cache.max_size_mb as u64,
        cache_max_age_days: netease.cache.max_age_days as u64,
        download_transcode: match netease.download.transcode {
            config::DownloadTranscode::Original => DownloadTranscode::Original,
            config::DownloadTranscode::Aac => DownloadTranscode::Aac,
        },
        timeout_secs: DEFAULT_TIMEOUT_SECS,
        clean_on_startup: netease.cache.clean_on_startup,
    }
}

/// Protocol quality -> worker quality.
pub fn online_quality(quality: OnlineQuality) -> Quality {
    match quality {
        OnlineQuality::Standard => Quality::Standard,
        OnlineQuality::Higher => Quality::Higher,
        OnlineQuality::Exhigh => Quality::Exhigh,
        OnlineQuality::Lossless => Quality::Lossless,
        OnlineQuality::Hires => Quality::Hires,
        OnlineQuality::Jyeffect => Quality::Jyeffect,
        OnlineQuality::Vivid => Quality::Vivid,
        OnlineQuality::Sky => Quality::Sky,
        OnlineQuality::Dolby => Quality::Dolby,
        OnlineQuality::Jymaster => Quality::Jymaster,
    }
}

/// Worker quality -> protocol quality.
pub fn protocol_quality(quality: Quality) -> OnlineQuality {
    match quality {
        Quality::Standard => OnlineQuality::Standard,
        Quality::Higher => OnlineQuality::Higher,
        Quality::Exhigh => OnlineQuality::Exhigh,
        Quality::Lossless => OnlineQuality::Lossless,
        Quality::Hires => OnlineQuality::Hires,
        Quality::Jyeffect => OnlineQuality::Jyeffect,
        Quality::Vivid => OnlineQuality::Vivid,
        Quality::Sky => OnlineQuality::Sky,
        Quality::Dolby => OnlineQuality::Dolby,
        Quality::Jymaster => OnlineQuality::Jymaster,
    }
}

/// Protocol search kind -> worker search kind.
pub fn online_search_kind(kind: OnlineSearchKind) -> SearchKind {
    match kind {
        OnlineSearchKind::Song => SearchKind::Song,
        OnlineSearchKind::Album => SearchKind::Album,
        OnlineSearchKind::Artist => SearchKind::Artist,
        OnlineSearchKind::Playlist => SearchKind::Playlist,
    }
}

/// Protocol artist order -> worker artist order.
pub fn online_artist_order(order: OnlineArtistOrder) -> online::ArtistSongOrder {
    match order {
        OnlineArtistOrder::Hot => online::ArtistSongOrder::Hot,
        OnlineArtistOrder::Time => online::ArtistSongOrder::Time,
    }
}

// ---------------------------------------------------------------------------
// Errors and notices
// ---------------------------------------------------------------------------

/// Machine-readable provider error code (maps `EmptyUrl` to its reason so the
/// UI can show login/VIP/copyright/region hints directly).
pub fn provider_error_code(err: &ProviderError) -> &'static str {
    match err {
        ProviderError::EmptyUrl { reason, .. } => reason.as_str(),
        other => other.code(),
    }
}

/// Map a worker error onto the protocol `ErrorCode` category.
pub fn rpc_error_from_provider(err: &ProviderError) -> RpcError {
    let code = match err {
        ProviderError::NotEnabled => ErrorCode::OnlineDisabled,
        ProviderError::NotAuthenticated
        | ProviderError::LoginExpired
        | ProviderError::BadCredentials { .. }
        | ProviderError::LoginRejected { .. } => ErrorCode::OnlineAuth,
        ProviderError::Offline | ProviderError::Timeout => ErrorCode::OnlineOffline,
        ProviderError::RateLimited { .. } => ErrorCode::OnlineRateLimited,
        ProviderError::VipRequired
        | ProviderError::CopyrightRestricted
        | ProviderError::RegionRestricted => ErrorCode::OnlineRestricted,
        ProviderError::EmptyUrl { reason, .. } => match reason {
            online::AudioUnavailableReason::LoginRequired => ErrorCode::OnlineAuth,
            _ => ErrorCode::OnlineRestricted,
        },
        ProviderError::UnsupportedFormat { .. } | ProviderError::NotImplemented { .. } => {
            ErrorCode::OnlineUnsupported
        }
        ProviderError::InvalidInput { .. } => ErrorCode::InvalidArgument,
        ProviderError::NotFound { .. } => ErrorCode::NotFound,
        ProviderError::Storage { .. } | ProviderError::Io { .. } => ErrorCode::OnlineStorage,
        ProviderError::Busy | ProviderError::Cancelled => ErrorCode::InvalidState,
        ProviderError::WorkerUnavailable
        | ProviderError::ProtocolError { .. }
        | ProviderError::Internal { .. } => ErrorCode::OnlineInternal,
    };
    RpcError::new(code, err.to_string())
}

/// Build a structured online notice from a worker error.
pub fn online_notice_from_error(
    err: &ProviderError,
    track_id: Option<i64>,
    request_id: Option<u64>,
) -> OnlineNoticeEvent {
    let needs_login = err.needs_login()
        || matches!(
            err,
            ProviderError::EmptyUrl {
                reason: online::AudioUnavailableReason::LoginRequired,
                ..
            }
        );
    OnlineNoticeEvent {
        kind: NoticeKind::Error,
        code: provider_error_code(err).to_string(),
        message: err.to_string(),
        track_id,
        request_id,
        retryable: err.is_retryable(),
        needs_login,
    }
}

/// Pair of a plain `Notice` and the structured `online_notice` used for
/// config write-back failures (memory state is kept).
pub fn config_write_notice(detail: &str) -> (Notice, OnlineNoticeEvent) {
    let message = format!("could not write online settings to config.toml: {detail}");
    (
        Notice::new(NoticeKind::Warning, message.clone()),
        OnlineNoticeEvent {
            kind: NoticeKind::Warning,
            code: "config_write_failed".to_string(),
            message,
            track_id: None,
            request_id: None,
            retryable: true,
            needs_login: false,
        },
    )
}

// ---------------------------------------------------------------------------
// Wire <-> worker conversions
// ---------------------------------------------------------------------------

fn vip_hint_dto(vip: &VipInfoHint) -> OnlineVipHint {
    OnlineVipHint {
        vip_code: vip.vip_code,
        is_sign: vip.is_sign,
        expire_time_ms: vip.expire_time_ms,
        red_vip_level: vip.red_vip_level,
        redplus_level: vip.redplus_level,
        music_package_vip_code: vip.music_package_vip_code,
        music_package_is_sign: vip.music_package_is_sign,
        music_package_expire_time_ms: vip.music_package_expire_time_ms,
        associator_vip_code: vip.associator_vip_code,
        associator_is_sign: vip.associator_is_sign,
        associator_expire_time_ms: vip.associator_expire_time_ms,
        active_hint: vip.active_hint,
    }
}

/// Account summary -> wire DTO.
pub fn account_info_dto(account: &AccountSummary) -> OnlineAccountInfo {
    OnlineAccountInfo {
        uid: account.uid,
        nickname: account.nickname.clone(),
        avatar_url: account.avatar_url.clone(),
        vip: account.vip.as_ref().map(vip_hint_dto),
    }
}

/// Auth state -> wire DTO.
pub fn auth_state_dto(state: &AuthState) -> OnlineAuthState {
    match state {
        AuthState::LoggedOut => OnlineAuthState::LoggedOut,
        AuthState::LoggedIn(account) => OnlineAuthState::LoggedIn {
            account: account_info_dto(account),
        },
        AuthState::Expired(account) => OnlineAuthState::Expired {
            account: account_info_dto(account),
        },
    }
}

/// Auth snapshot -> wire DTO.
pub fn auth_snapshot_dto(snapshot: &AuthSnapshot) -> OnlineAuthSnapshotDto {
    OnlineAuthSnapshotDto {
        enabled: snapshot.enabled,
        state: auth_state_dto(&snapshot.state),
    }
}

impl From<&OnlineArtist> for OnlineArtistDto {
    fn from(value: &OnlineArtist) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            avatar_url: value.avatar_url.clone(),
        }
    }
}

impl From<&OnlineArtistDto> for OnlineArtist {
    fn from(value: &OnlineArtistDto) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            avatar_url: value.avatar_url.clone(),
        }
    }
}

impl From<&OnlineAlbumRef> for OnlineAlbumRefDto {
    fn from(value: &OnlineAlbumRef) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            cover_url: value.cover_url.clone(),
        }
    }
}

impl From<&OnlineAlbumRefDto> for OnlineAlbumRef {
    fn from(value: &OnlineAlbumRefDto) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            cover_url: value.cover_url.clone(),
        }
    }
}

impl From<&OnlineTrack> for OnlineTrackDto {
    fn from(value: &OnlineTrack) -> Self {
        Self {
            id: value.id,
            title: value.title.clone(),
            artists: value.artists.iter().map(OnlineArtistDto::from).collect(),
            album: value.album.as_ref().map(OnlineAlbumRefDto::from),
            duration_ms: value.duration_ms,
            cover_url: value.cover_url.clone(),
            track_no: value.track_no,
            disc_no: value.disc_no,
            play_count: value.play_count,
            fee: value.fee,
            alias: value.alias.clone(),
            publish_time_ms: value.publish_time_ms,
        }
    }
}

impl From<&OnlineTrackDto> for OnlineTrack {
    fn from(value: &OnlineTrackDto) -> Self {
        Self {
            id: value.id,
            title: value.title.clone(),
            artists: value.artists.iter().map(OnlineArtist::from).collect(),
            album: value.album.as_ref().map(OnlineAlbumRef::from),
            duration_ms: value.duration_ms,
            cover_url: value.cover_url.clone(),
            track_no: value.track_no,
            disc_no: value.disc_no,
            play_count: value.play_count,
            fee: value.fee,
            alias: value.alias.clone(),
            publish_time_ms: value.publish_time_ms,
        }
    }
}

impl From<&OnlinePlaylist> for OnlinePlaylistDto {
    fn from(value: &OnlinePlaylist) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            cover_url: value.cover_url.clone(),
            creator: value.creator.clone(),
            creator_id: value.creator_id,
            track_count: value.track_count,
            play_count: value.play_count,
            subscribed: value.subscribed,
            description: value.description.clone(),
            updated_at_ms: value.updated_at_ms,
        }
    }
}

impl From<&OnlinePlaylistDetail> for OnlinePlaylistDetailDto {
    fn from(value: &OnlinePlaylistDetail) -> Self {
        Self {
            playlist: OnlinePlaylistDto::from(&value.playlist),
            tracks: value.tracks.iter().map(OnlineTrackDto::from).collect(),
            track_ids: value.track_ids.clone(),
        }
    }
}

impl From<&OnlineAlbumSummary> for OnlineAlbumSummaryDto {
    fn from(value: &OnlineAlbumSummary) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            cover_url: value.cover_url.clone(),
            artist_names: value.artist_names.clone(),
            track_count: value.track_count,
            publish_time_ms: value.publish_time_ms,
        }
    }
}

impl From<&OnlineAlbum> for OnlineAlbumDto {
    fn from(value: &OnlineAlbum) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            cover_url: value.cover_url.clone(),
            artists: value.artists.iter().map(OnlineArtistDto::from).collect(),
            publish_time_ms: value.publish_time_ms,
            description: value.description.clone(),
            track_count: value.track_count,
            songs: value.songs.iter().map(OnlineTrackDto::from).collect(),
        }
    }
}

impl From<&OnlineArtistSummary> for OnlineArtistSummaryDto {
    fn from(value: &OnlineArtistSummary) -> Self {
        Self {
            id: value.id,
            name: value.name.clone(),
            avatar_url: value.avatar_url.clone(),
            album_count: value.album_count,
            song_count: value.song_count,
        }
    }
}

impl From<&OnlineArtistDetail> for OnlineArtistDetailDto {
    fn from(value: &OnlineArtistDetail) -> Self {
        Self {
            artist: OnlineArtistDto::from(&value.artist),
            alias: value.alias.clone(),
            brief_desc: value.brief_desc.clone(),
            album_count: value.album_count,
            song_count: value.song_count,
            hot_songs: value.hot_songs.iter().map(OnlineTrackDto::from).collect(),
        }
    }
}

/// Convert a worker page into a wire page.
pub fn page_dto<T, U>(page: &Page<T>, f: impl Fn(&T) -> U) -> OnlinePage<U> {
    OnlinePage {
        items: page.items.iter().map(f).collect(),
        total: page.total,
        limit: page.limit,
        offset: page.offset,
        has_more: page.has_more,
    }
}

impl From<&SearchOutcome> for OnlineSearchResultDto {
    fn from(value: &SearchOutcome) -> Self {
        match value {
            SearchOutcome::Songs(page) => {
                OnlineSearchResultDto::Songs(page_dto(page, |t| OnlineTrackDto::from(t)))
            }
            SearchOutcome::Albums(page) => {
                OnlineSearchResultDto::Albums(page_dto(page, |t| OnlineAlbumSummaryDto::from(t)))
            }
            SearchOutcome::Artists(page) => {
                OnlineSearchResultDto::Artists(page_dto(page, |t| OnlineArtistSummaryDto::from(t)))
            }
            SearchOutcome::Playlists(page) => {
                OnlineSearchResultDto::Playlists(page_dto(page, |t| OnlinePlaylistDto::from(t)))
            }
        }
    }
}

impl From<&AudioSource> for OnlineAudioDto {
    fn from(value: &AudioSource) -> Self {
        Self {
            track_id: value.track_id,
            file_type: value.file_type.clone(),
            level: value.level.clone(),
            actual_quality: value.actual_quality.map(protocol_quality),
            requested: protocol_quality(value.requested),
            br: value.br,
            size: value.size,
            trial: value.trial,
            downgraded: value.downgraded,
            endpoint: match value.endpoint {
                AudioEndpoint::PlayV1 => "play_v1".to_string(),
                AudioEndpoint::Legacy => "legacy".to_string(),
                AudioEndpoint::DownloadV1 => "download_v1".to_string(),
            },
        }
    }
}

impl From<&CachedAudio> for OnlineCachedAudioDto {
    fn from(value: &CachedAudio) -> Self {
        Self {
            track_id: value.track_id,
            requested: protocol_quality(value.requested),
            level: value.level.clone(),
            actual_quality: value.actual_quality.map(protocol_quality),
            file_type: value.file_type.clone(),
            path: value.path.to_string_lossy().into_owned(),
            size: value.size,
            br: value.br,
            cache_hit: value.cache_hit,
            downgraded: value.downgraded,
            trial: value.trial,
        }
    }
}

impl From<&DownloadResult> for OnlineDownloadDto {
    fn from(value: &DownloadResult) -> Self {
        Self {
            track_id: value.track_id,
            path: value.path.to_string_lossy().into_owned(),
            file_type: value.file_type.clone(),
            requested: protocol_quality(value.requested),
            level: value.level.clone(),
            actual_quality: value.actual_quality.map(protocol_quality),
            br: value.br,
            size: value.size,
            downgraded: value.downgraded,
            cover_path: value
                .cover_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            lyric_path: value
                .lyric_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        }
    }
}

/// Raw lyrics payload -> wire DTO.
pub fn lyrics_dto(track_id: i64, payload: &LyricPayload) -> OnlineLyricsDto {
    OnlineLyricsDto {
        track_id,
        lrc: payload.lrc.clone(),
        yrc: payload.yrc.clone(),
        tlyric: payload.tlyric.clone(),
        ytlrc: payload.ytlrc.clone(),
    }
}

impl From<&CoverResult> for OnlineCoverDto {
    fn from(value: &CoverResult) -> Self {
        Self {
            track_id: value.track_id,
            path: value.path.to_string_lossy().into_owned(),
            file_type: value.file_type.clone(),
            size: value.size,
            cache_hit: value.cache_hit,
        }
    }
}

impl From<&PlaylistCover> for OnlinePlaylistCoverDto {
    fn from(value: &PlaylistCover) -> Self {
        Self {
            playlist_id: value.playlist_id,
            path: value.path.to_string_lossy().into_owned(),
            file_type: value.file_type.clone(),
            size: value.size,
            cache_hit: value.cache_hit,
        }
    }
}

impl From<&SweepReport> for OnlineCacheReportDto {
    fn from(value: &SweepReport) -> Self {
        Self {
            removed_files: value.removed_files,
            removed_bytes: value.removed_bytes,
            remaining_bytes: value.remaining_bytes,
            skipped_active_files: value.skipped_active_files,
            skipped_active_bytes: value.skipped_active_bytes,
        }
    }
}

impl From<&QrLoginStart> for OnlineLoginQrStartDto {
    fn from(value: &QrLoginStart) -> Self {
        Self {
            key: value.key.clone(),
            url: value.url.clone(),
            matrix: OnlineQrMatrixDto {
                width: value.matrix.width,
                height: value.matrix.height,
                modules: value.matrix.modules.clone(),
            },
        }
    }
}

fn qr_poll_state_dto(state: QrPollState) -> OnlineQrPollState {
    match state {
        QrPollState::Expired => OnlineQrPollState::Expired,
        QrPollState::WaitingScan => OnlineQrPollState::WaitingScan,
        QrPollState::WaitingConfirm => OnlineQrPollState::WaitingConfirm,
        QrPollState::Authorized => OnlineQrPollState::Authorized,
        QrPollState::Unknown(code) => OnlineQrPollState::Unknown(code),
    }
}

impl From<&QrPollOutcome> for OnlineLoginQrPollDto {
    fn from(value: &QrPollOutcome) -> Self {
        Self {
            state: qr_poll_state_dto(value.state),
            message: value.message.clone(),
            auth: value.auth.as_ref().map(auth_snapshot_dto),
        }
    }
}

/// Worker transfer progress -> wire progress event.
pub fn progress_event(
    request_id: u64,
    rpc_id: Option<u64>,
    progress: &Progress,
) -> OnlineProgressEvent {
    OnlineProgressEvent {
        request_id,
        rpc_id,
        track_id: progress.track_id,
        kind: match progress.kind {
            online::TransferKind::CacheAudio => OnlineTransferKind::CacheAudio,
            online::TransferKind::DownloadAudio => OnlineTransferKind::DownloadAudio,
            online::TransferKind::Cover => OnlineTransferKind::Cover,
        },
        stage: match progress.stage {
            online::TransferStage::Resolving => OnlineTransferStage::Resolving,
            online::TransferStage::Downloading => OnlineTransferStage::Downloading,
            online::TransferStage::Finalizing => OnlineTransferStage::Finalizing,
            online::TransferStage::Done => OnlineTransferStage::Done,
        },
        bytes_done: progress.bytes_done,
        bytes_total: progress.bytes_total,
        cancellable: !matches!(progress.stage, online::TransferStage::Done),
    }
}

/// Liked-song ids -> wire DTO.
pub fn liked_songs_dto(ids: Vec<i64>) -> OnlineLikedSongsDto {
    OnlineLikedSongsDto { ids }
}

/// Like/unlike outcome -> wire DTO.
pub fn song_like_dto(track_id: i64, liked: bool) -> OnlineSongLikeDto {
    OnlineSongLikeDto { track_id, liked }
}

/// Convert a plain worker response (catalog/audio/download/lyrics/cover/cache)
/// into the matching wire result.
pub fn response_to_rpc_result(
    response: online::Response,
    track_id_hint: Option<i64>,
) -> Result<RpcResult, RpcError> {
    match response {
        online::Response::Search(outcome) => Ok(RpcResult::OnlineSearch(
            OnlineSearchResultDto::from(&outcome),
        )),
        online::Response::UserPlaylists(page) => Ok(RpcResult::OnlineUserPlaylists(page_dto(
            &page,
            |t| OnlinePlaylistDto::from(t),
        ))),
        online::Response::RecommendedPlaylists(page) => {
            Ok(RpcResult::OnlineRecommendPlaylists(page_dto(&page, |t| {
                OnlinePlaylistDto::from(t)
            })))
        }
        online::Response::DailySongs(page) => Ok(RpcResult::OnlineDailySongs(page_dto(
            &page,
            |t| OnlineTrackDto::from(t),
        ))),
        online::Response::PersonalFm(page) => Ok(RpcResult::OnlinePersonalFm(page_dto(
            &page,
            |t| OnlineTrackDto::from(t),
        ))),
        online::Response::LikedSongs(ids) => {
            Ok(RpcResult::OnlineLikedSongs(liked_songs_dto(ids)))
        }
        online::Response::SongLike { track_id, liked } => {
            Ok(RpcResult::OnlineSongLike(song_like_dto(track_id, liked)))
        }
        online::Response::PlaylistDetail(detail) => Ok(RpcResult::OnlinePlaylistDetail(
            OnlinePlaylistDetailDto::from(&detail),
        )),
        online::Response::PlaylistTracks(page) => Ok(RpcResult::OnlinePlaylistTracks(
            page_dto(&page, |t| OnlineTrackDto::from(t)),
        )),
        online::Response::Album(album) => {
            Ok(RpcResult::OnlineAlbum(OnlineAlbumDto::from(&album)))
        }
        online::Response::Artist(detail) => Ok(RpcResult::OnlineArtist(
            OnlineArtistDetailDto::from(&detail),
        )),
        online::Response::ArtistSongs(page) => Ok(RpcResult::OnlineArtistSongs(page_dto(
            &page,
            |t| OnlineTrackDto::from(t),
        ))),
        online::Response::ArtistAlbums(page) => Ok(RpcResult::OnlineArtistAlbums(
            page_dto(&page, |t| OnlineAlbumSummaryDto::from(t)),
        )),
        online::Response::Audio(source) => {
            Ok(RpcResult::OnlineAudio(OnlineAudioDto::from(&source)))
        }
        online::Response::CachedAudio(cached) => Ok(RpcResult::OnlineCachedAudio(
            OnlineCachedAudioDto::from(&cached),
        )),
        online::Response::Lyrics(payload) => Ok(RpcResult::OnlineLyrics(lyrics_dto(
            track_id_hint.unwrap_or(0),
            &payload,
        ))),
        online::Response::Cover(cover) => Ok(RpcResult::OnlineCover(OnlineCoverDto::from(&cover))),
        online::Response::PlaylistCover(cover) => Ok(RpcResult::OnlinePlaylistCover(
            OnlinePlaylistCoverDto::from(&cover),
        )),
        online::Response::Download(download) => Ok(RpcResult::OnlineDownload(
            OnlineDownloadDto::from(&download),
        )),
        online::Response::CacheReport(report) => Ok(RpcResult::OnlineCacheReport(
            OnlineCacheReportDto::from(&report),
        )),
        online::Response::DownloadsCleared(report) => Ok(RpcResult::OnlineDownloadsCleared(
            OnlineCacheReportDto::from(&report),
        )),
        online::Response::Ack
        | online::Response::Auth(_)
        | online::Response::LoginQrStart(_)
        | online::Response::LoginQr(_) => Err(RpcError::new(
            ErrorCode::OnlineInternal,
            "unexpected online response for this command",
        )),
    }
}

// ---------------------------------------------------------------------------
// Cache helpers (pure local lookups shared by actor, backend and tests)
// ---------------------------------------------------------------------------

/// Fallback tier order used when the requested quality is unavailable: the
/// five basic tiers first (Hires → Lossless → Exhigh → Higher → Standard),
/// then the special/experimental tiers (Jymaster → Dolby → Sky → Vivid →
/// Jyeffect). Special tiers must never outrank a cached basic tier.
pub const FALLBACK_QUALITY_ORDER: [Quality; 10] = [
    Quality::Hires,
    Quality::Lossless,
    Quality::Exhigh,
    Quality::Higher,
    Quality::Standard,
    Quality::Jymaster,
    Quality::Dolby,
    Quality::Sky,
    Quality::Vivid,
    Quality::Jyeffect,
];

/// Look up the best cached *other* quality of `track_id` using
/// [`FALLBACK_QUALITY_ORDER`]. Returns `None` when only the requested tier
/// (or nothing) is cached.
pub fn lookup_cached_fallback_in(
    cache: &cache::CacheLayout,
    track_id: i64,
    quality: Quality,
) -> Option<CachedAudio> {
    for other in FALLBACK_QUALITY_ORDER {
        if other == quality {
            continue;
        }
        if let Some(hit) = cache::lookup_audio(cache, track_id, other) {
            return Some(hit);
        }
    }
    None
}

/// Look up cached audio for `(track_id, quality)`, falling back to the best
/// cached other quality of the same track (basic tiers first, then special)
/// so cached remote tracks stay playable offline when the configured tier
/// changed or misses.
pub fn lookup_cached_audio_in(
    cache: &cache::CacheLayout,
    track_id: i64,
    quality: Quality,
) -> Option<CachedAudio> {
    if let Some(hit) = cache::lookup_audio(cache, track_id, quality) {
        return Some(hit);
    }
    lookup_cached_fallback_in(cache, track_id, quality)
}

/// Rebuild a remote `Track` from the cache metadata (verbatim OnlineTrack
/// saved in `meta.json`) or fall back to a placeholder carrying the URI.
pub fn track_for_remote_uri(uri: &Path, cache_dir: &Path) -> Track {
    if let Some(id) = crate::core::track_source::netease_song_id(uri) {
        let layout = cache::CacheLayout::new(cache_dir);
        if let Some(meta) = cache::read_audio_meta(&layout, id) {
            if let Some(online_track) = meta.track {
                let mut track = online_track_to_track(&online_track, Some(cache_dir));
                track.path = uri.to_path_buf();
                return track;
            }
        }
    }
    placeholder_remote_track(uri)
}

/// Build the metadata payload sent with `CacheAudio` so `meta.json` can
/// restore the track offline later.
pub fn online_track_meta_from_track(track: &Track, id: i64) -> OnlineTrack {
    let mut meta = OnlineTrack {
        id,
        title: track.title.clone(),
        duration_ms: track.duration_ms,
        track_no: track.track_no,
        disc_no: track.disc_no,
        ..OnlineTrack::default()
    };
    if !track.artist.trim().is_empty() {
        meta.artists.push(OnlineArtist {
            id: 0,
            name: track.artist.clone(),
            avatar_url: None,
        });
    }
    if !track.album.trim().is_empty() {
        meta.album = Some(OnlineAlbumRef {
            id: 0,
            name: track.album.clone(),
            cover_url: None,
        });
    }
    meta
}

/// Result of a config write triggered by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUpdate {
    /// Snapshot that was recorded.
    pub snapshot: AuthSnapshot,
    /// True when `enabled` changed and was written back to `config.toml`.
    pub enabled_changed: bool,
    /// Write-back failure detail (memory state is kept regardless).
    pub persist_error: Option<String>,
}

/// Local cache operation chosen for `online_cleanup_cache` /
/// `online_clear_cache` / `online_clear_downloads`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSweep {
    Cleanup,
    ClearCache,
    ClearDownloads,
}


// ---------------------------------------------------------------------------
// Worker handle abstraction (real OnlineService + offline test worker)
// ---------------------------------------------------------------------------

enum WorkerHandle {
    Real(OnlineService),
    #[cfg(test)]
    Fake(FakeOnlineWorker),
}

impl WorkerHandle {
    fn send_with(&mut self, request_id: u64, command: Command) -> Result<(), ProviderError> {
        match self {
            WorkerHandle::Real(service) => service.send_with(request_id, command).map(|_| ()),
            #[cfg(test)]
            WorkerHandle::Fake(worker) => worker.send_with(request_id, command),
        }
    }

    fn try_recv(&self) -> Option<Event> {
        match self {
            WorkerHandle::Real(service) => service.try_recv(),
            #[cfg(test)]
            WorkerHandle::Fake(worker) => worker.try_recv(),
        }
    }

    fn is_running(&self) -> bool {
        match self {
            WorkerHandle::Real(service) => service.is_running(),
            #[cfg(test)]
            WorkerHandle::Fake(worker) => worker.is_running(),
        }
    }

    fn shutdown(&mut self) {
        match self {
            WorkerHandle::Real(service) => service.shutdown(),
            #[cfg(test)]
            WorkerHandle::Fake(worker) => worker.shutdown(),
        }
    }
}

/// In-process offline test worker shared state (injected through
/// `OnlineHost::install_fake_worker_factory`; never compiled in production).
#[cfg(test)]
struct FakeOnlineShared {
    commands: Mutex<Vec<(u64, Command)>>,
    events_tx: Mutex<Option<Sender<Event>>>,
    running: AtomicBool,
    shutdowns: AtomicU32,
    created: AtomicU32,
    local_sweeps: AtomicBool,
}

/// Factory handed to the daemon test server; `ensure_service` asks it for a
/// fresh fake worker each time the lazy gate passes.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct FakeOnlineFactory {
    shared: Arc<FakeOnlineShared>,
}

/// Test-side controls for the fake online worker.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct FakeOnlineControl {
    shared: Arc<FakeOnlineShared>,
}

#[cfg(test)]
impl FakeOnlineFactory {
    pub(crate) fn new() -> (Self, FakeOnlineControl) {
        let shared = Arc::new(FakeOnlineShared {
            commands: Mutex::new(Vec::new()),
            events_tx: Mutex::new(None),
            running: AtomicBool::new(false),
            shutdowns: AtomicU32::new(0),
            created: AtomicU32::new(0),
            local_sweeps: AtomicBool::new(false),
        });
        (
            Self {
                shared: shared.clone(),
            },
            FakeOnlineControl { shared },
        )
    }

    fn spawn(&self, _paths: OnlinePaths, _settings: OnlineSettings) -> FakeOnlineWorker {
        let (tx, rx) = mpsc::channel();
        {
            let mut slot = self
                .shared
                .events_tx
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *slot = Some(tx.clone());
        }
        self.shared.running.store(true, Ordering::SeqCst);
        self.shared.created.fetch_add(1, Ordering::SeqCst);
        FakeOnlineWorker {
            events: rx,
            events_tx: tx,
            shared: self.shared.clone(),
            paths: _paths,
            settings: _settings,
        }
    }
}

#[cfg(test)]
impl FakeOnlineControl {
    pub(crate) fn commands(&self) -> Vec<(u64, Command)> {
        self.shared
            .commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub(crate) fn worker_created(&self) -> u32 {
        self.shared.created.load(Ordering::SeqCst)
    }

    pub(crate) fn shutdowns(&self) -> u32 {
        self.shared.shutdowns.load(Ordering::SeqCst)
    }

    pub(crate) fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    /// Make the fake worker execute real local cache sweeps for
    /// `CleanupCache` / `ClearCache` / `ClearDownloads` and answer with the
    /// report (the same local work the real worker performs).
    pub(crate) fn enable_local_sweeps(&self) {
        self.shared.local_sweeps.store(true, Ordering::SeqCst);
    }

    pub(crate) fn send_event(&self, event: Event) -> bool {
        let sender = self
            .shared
            .events_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        sender.map(|tx| tx.send(event).is_ok()).unwrap_or(false)
    }

    pub(crate) fn respond(&self, request_id: u64, result: Result<Response, ProviderError>) -> bool {
        self.send_event(Event::Response { request_id, result })
    }

    pub(crate) fn progress(&self, request_id: u64, progress: Progress) -> bool {
        self.send_event(Event::Progress {
            request_id,
            progress,
        })
    }

    pub(crate) fn auth_changed(&self, auth: AuthSnapshot) -> bool {
        self.send_event(Event::AuthChanged { auth })
    }

    /// Worker thread exited after emitting `Event::Closed`.
    pub(crate) fn close(&self) -> bool {
        self.shared.running.store(false, Ordering::SeqCst);
        self.send_event(Event::Closed)
    }

    /// Simulate a worker thread that died without emitting `Event::Closed`.
    pub(crate) fn crash(&self) {
        self.shared.running.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
struct FakeOnlineWorker {
    events: Receiver<Event>,
    events_tx: Sender<Event>,
    shared: Arc<FakeOnlineShared>,
    paths: OnlinePaths,
    settings: OnlineSettings,
}

#[cfg(test)]
impl FakeOnlineWorker {
    fn send_with(&mut self, request_id: u64, command: Command) -> Result<(), ProviderError> {
        self.shared
            .commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push((request_id, command.clone()));
        if let Some(response) = self.local_sweep_response(&command) {
            let _ = self.events_tx.send(Event::Response {
                request_id,
                result: Ok(response),
            });
        }
        Ok(())
    }

    fn local_sweep_response(&self, command: &Command) -> Option<Response> {
        if !self.shared.local_sweeps.load(Ordering::SeqCst) {
            return None;
        }
        let cache = cache::CacheLayout::new(&self.paths.cache_dir);
        let now = SystemTime::now();
        match command {
            Command::CleanupCache { protected_tracks } => {
                cache::cleanup_cache(&cache, &self.settings, protected_tracks, now)
                    .ok()
                    .map(Response::CacheReport)
            }
            Command::ClearCache { protected_tracks } => Some(Response::CacheReport(
                cache::clear_cache(&cache, protected_tracks, now),
            )),
            Command::ClearDownloads { protected_dirs } => {
                Some(Response::DownloadsCleared(cache::clear_downloads(
                    &self.paths.netease_download_root(),
                    protected_dirs,
                    now,
                )))
            }
            _ => None,
        }
    }

    fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    fn shutdown(&mut self) {
        if self.shared.running.swap(false, Ordering::SeqCst) {
            self.shared.shutdowns.fetch_add(1, Ordering::SeqCst);
        }
        let mut slot = self
            .shared
            .events_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *slot = None;
    }
}

#[cfg(test)]
impl Drop for FakeOnlineWorker {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        let mut slot = self
            .shared
            .events_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *slot = None;
    }
}

// ---------------------------------------------------------------------------
// OnlineHost
// ---------------------------------------------------------------------------

/// Per-session owner of the lazily started online worker.
///
/// Lives inside the single-threaded session actor; all methods are
/// non-blocking (channel sends + try_recv only), except shutdown which joins
/// the worker thread.
pub struct OnlineHost {
    daemon_paths: Paths,
    paths: OnlinePaths,
    settings: OnlineSettings,
    add_to_library: bool,
    cache: cache::CacheLayout,
    service: Option<WorkerHandle>,
    last_auth: Option<AuthSnapshot>,
    next_request_id: u64,
    requests_sent: u64,
    worker_starts: u32,
    #[cfg(test)]
    fake_factory: Option<FakeOnlineFactory>,
}

impl OnlineHost {
    /// Build the host from config; never starts a thread or performs I/O.
    pub fn new_from_config(
        config: &Config,
        daemon_paths: &Paths,
        home: Option<&Path>,
        cwd: &Path,
    ) -> Self {
        let paths = online_paths_from_config(config, daemon_paths, home, cwd);
        let settings = online_settings_from_config(config);
        let cache = cache::CacheLayout::new(&paths.cache_dir);
        let add_to_library = config.providers.netease.download.add_to_library;
        Self {
            daemon_paths: daemon_paths.clone(),
            paths,
            settings,
            add_to_library,
            cache,
            service: None,
            last_auth: None,
            next_request_id: 1,
            requests_sent: 0,
            worker_starts: 0,
            #[cfg(test)]
            fake_factory: None,
        }
    }

    /// Test hook: install an offline fake worker factory used whenever the
    /// lazy-start gate would create the real `OnlineService`.
    #[cfg(test)]
    pub(crate) fn install_fake_worker_factory(&mut self, factory: FakeOnlineFactory) {
        self.fake_factory = Some(factory);
    }

    pub fn paths(&self) -> &OnlinePaths {
        &self.paths
    }

    pub fn settings(&self) -> &OnlineSettings {
        &self.settings
    }

    pub fn cache_layout(&self) -> &cache::CacheLayout {
        &self.cache
    }

    pub fn enabled(&self) -> bool {
        self.settings.enabled
    }

    pub fn quality(&self) -> Quality {
        self.settings.quality
    }

    pub fn auth_file_present(&self) -> bool {
        self.paths.auth_path.is_file()
    }

    pub fn worker_started(&self) -> bool {
        self.service
            .as_ref()
            .map(|service| service.is_running())
            .unwrap_or(false)
    }

    pub fn requests_sent(&self) -> u64 {
        self.requests_sent
    }

    pub fn worker_starts(&self) -> u32 {
        self.worker_starts
    }

    /// True while the actor should poll online events promptly (a worker
    /// handle exists; a dead worker without `Closed` is cleaned up by the
    /// actor's event drain so this never spins forever).
    pub fn has_worker(&self) -> bool {
        self.service.is_some()
    }

    /// True when a logged-in (or expired-but-stored) session exists, so the
    /// worker can attempt exact-quality resolution. Anonymous sessions report
    /// false (offline cached-quality fallback is allowed instead).
    pub fn auth_available(&self) -> bool {
        if self.auth_file_present() {
            return true;
        }
        matches!(
            self.current_auth_snapshot().state,
            AuthState::LoggedIn(_) | AuthState::Expired(_)
        )
    }

    /// True when the actor should request the exact quality from the worker
    /// (`enabled` plus an available credential session).
    pub fn can_resolve_exact(&self) -> bool {
        self.settings.enabled && self.auth_available()
    }

    pub fn cache_usage_bytes(&self) -> u64 {
        cache::cache_usage_bytes(&self.cache)
    }

    /// Latest known auth snapshot; falls back to a local credential-file read
    /// (no network, no worker start).
    pub fn current_auth_snapshot(&self) -> AuthSnapshot {
        if let Some(last) = &self.last_auth {
            return last.clone();
        }
        let enabled = self.settings.enabled;
        match auth::load_auth(&self.paths.auth_path) {
            Ok(Some(file)) => AuthSnapshot {
                enabled,
                state: AuthState::LoggedIn(file.account),
            },
            _ => AuthSnapshot::logged_out(enabled),
        }
    }

    /// Wire status snapshot (read-only; never starts the worker).
    pub fn status_dto(&self, prefetch_next: bool) -> OnlineStatusDto {
        let auth = self.current_auth_snapshot();
        OnlineStatusDto {
            enabled: self.settings.enabled,
            worker_started: self.worker_started(),
            auth: auth_snapshot_dto(&auth),
            quality: protocol_quality(self.settings.quality),
            prefetch_next,
            cache_directory: self.paths.cache_dir.to_string_lossy().into_owned(),
            cache_max_mb: self.settings.cache_max_mb,
            cache_max_age_days: self.settings.cache_max_age_days,
            clean_on_startup: self.settings.clean_on_startup,
            download_directory: self.paths.download_dir.to_string_lossy().into_owned(),
            download_transcode: self.settings.download_transcode.as_str().to_string(),
            add_to_library: self.add_to_library,
            cache_usage_bytes: self.cache_usage_bytes(),
            requests_sent: self.requests_sent,
        }
    }

    /// Record a worker-reported auth snapshot: updates in-memory state and
    /// persists `providers.netease.enabled` when the enable flag flipped
    /// (login → true, logout → false). A write-back failure is returned in
    /// `persist_error` and never reverts the memory state.
    pub fn record_auth(&mut self, snapshot: AuthSnapshot) -> AuthUpdate {
        let enabled_changed = self.settings.enabled != snapshot.enabled;
        self.settings.enabled = snapshot.enabled;
        let mut persist_error = None;
        if enabled_changed {
            if let Err(error) =
                config::write_netease_enabled_to_paths(&self.daemon_paths, snapshot.enabled)
            {
                persist_error = Some(error.to_string());
            }
        }
        self.last_auth = Some(snapshot.clone());
        AuthUpdate {
            snapshot,
            enabled_changed,
            persist_error,
        }
    }

    /// Explicit enable/disable: updates memory, forwards `SetEnabled` to a
    /// running worker (no worker is created), and persists the config key.
    /// Returns the write-back error (if any) while keeping memory state.
    pub fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
        self.settings.enabled = enabled;
        if let Some(snapshot) = self.last_auth.as_mut() {
            snapshot.enabled = enabled;
        }
        let _ = self.send_internal(Command::SetEnabled { enabled });
        config::write_netease_enabled_to_paths(&self.daemon_paths, enabled)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Explicit quality change: updates memory, forwards `SetSettings` to a
    /// running worker (no worker is created), and persists the config key.
    pub fn set_quality(&mut self, quality: Quality) -> Result<(), String> {
        self.settings.quality = quality;
        let _ = self.send_internal(Command::SetSettings {
            settings: self.settings.clone(),
        });
        config::write_netease_quality_to_paths(
            &self.daemon_paths,
            config_quality_from_online(quality),
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    /// Update runtime preferences without touching config.toml.
    ///
    /// Updates the host's in-memory settings (and `add_to_library`) and
    /// forwards `SetSettings` to a running worker; a stopped worker is never
    /// started and no network access happens. Cache limits are used by later
    /// cleanup sweeps, `clean_on_startup` by the next worker start, and
    /// `add_to_library` by later successful downloads.
    pub fn set_prefs(
        &mut self,
        cache_max_mb: Option<u32>,
        cache_max_age_days: Option<u32>,
        clean_on_startup: Option<bool>,
        add_to_library: Option<bool>,
    ) {
        let previous = self.settings.clone();
        if let Some(value) = cache_max_mb {
            self.settings.cache_max_mb = u64::from(value);
        }
        if let Some(value) = cache_max_age_days {
            self.settings.cache_max_age_days = u64::from(value);
        }
        if let Some(value) = clean_on_startup {
            self.settings.clean_on_startup = value;
        }
        if let Some(value) = add_to_library {
            self.add_to_library = value;
        }
        if self.settings != previous {
            let _ = self.send_internal(Command::SetSettings {
                settings: self.settings.clone(),
            });
        }
    }

    /// Whether a successful download should add the downloads directory to
    /// the local library roots (`providers.netease.download.add_to_library`).
    pub fn add_to_library(&self) -> bool {
        self.add_to_library
    }

    /// Lazily create/start the worker.
    ///
    /// `force = true` is used by explicit login commands. Otherwise the gate
    /// is `providers.netease.enabled == true`; anonymous browsing is allowed
    /// without a credential file (login-required operations are rejected by
    /// the worker, not by the host). `NotEnabled` is returned without
    /// starting a thread when the provider is disabled.
    pub fn ensure_service(&mut self, force: bool) -> Result<(), ProviderError> {
        if self.worker_started() {
            return Ok(());
        }
        // Drop a finished handle before restarting.
        if self.service.is_some() {
            self.service = None;
        }
        if !force && !self.settings.enabled {
            return Err(ProviderError::NotEnabled);
        }
        #[cfg(test)]
        let handle = match self.fake_factory.as_ref() {
            Some(factory) => {
                WorkerHandle::Fake(factory.spawn(self.paths.clone(), self.settings.clone()))
            }
            None => WorkerHandle::Real(OnlineService::start(
                self.paths.clone(),
                self.settings.clone(),
            )?),
        };
        #[cfg(not(test))]
        let handle = WorkerHandle::Real(OnlineService::start(
            self.paths.clone(),
            self.settings.clone(),
        )?);
        self.service = Some(handle);
        self.worker_starts = self.worker_starts.saturating_add(1);
        Ok(())
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }

    /// Send a worker command, applying the lazy-start gate unless `force_start`.
    /// Returns the online request id (echoed in events).
    pub fn send(&mut self, command: Command, force_start: bool) -> Result<u64, ProviderError> {
        self.ensure_service(force_start)?;
        let id = self.alloc_id();
        let Some(service) = self.service.as_mut() else {
            return Err(ProviderError::WorkerUnavailable);
        };
        service.send_with(id, command)?;
        self.requests_sent = self.requests_sent.saturating_add(1);
        Ok(id)
    }

    /// Send `LikedSongs` through the normal lazy-start gate (requires login;
    /// the worker rejects unauthenticated calls without network access).
    pub fn send_liked_songs(&mut self) -> Result<u64, ProviderError> {
        self.send(Command::LikedSongs, false)
    }

    /// Send `SetSongLike { track_id, like }` through the normal lazy-start gate.
    pub fn send_set_song_like(
        &mut self,
        track_id: i64,
        like: bool,
    ) -> Result<u64, ProviderError> {
        self.send(Command::SetSongLike { track_id, like }, false)
    }

    /// Send a command only if the worker is already running (used for config
    /// updates and cancellation); never starts the worker.
    pub fn send_internal(&mut self, command: Command) -> Option<u64> {
        if !self.worker_started() {
            return None;
        }
        let id = self.alloc_id();
        let service = self.service.as_mut()?;
        if service.send_with(id, command).is_err() {
            return None;
        }
        self.requests_sent = self.requests_sent.saturating_add(1);
        Some(id)
    }

    /// Ask the worker to cancel one in-flight request (no-op when stopped).
    pub fn cancel_request(&mut self, target_request_id: u64) {
        let _ = self.send_internal(Command::Cancel { target_request_id });
    }

    /// Non-blocking poll for one worker event.
    pub fn poll_event(&mut self) -> Option<Event> {
        self.service.as_ref().and_then(|service| service.try_recv())
    }

    /// React to `Event::Closed` (worker thread exited on its own).
    pub fn worker_closed(&mut self) {
        self.service = None;
    }

    /// Stop and join the worker thread (idempotent).
    pub fn stop_worker(&mut self) {
        if let Some(mut service) = self.service.take() {
            service.shutdown();
        }
    }

    /// Stop the worker when the session ends.
    pub fn shutdown(&mut self) {
        self.stop_worker();
    }

    /// Local-only logout used when the worker is not running: deletes the
    /// credential file, sets enabled=false and writes the config back.
    pub fn offline_logout(&mut self) -> Result<AuthUpdate, ProviderError> {
        auth::delete_auth(&self.paths.auth_path)?;
        let prev_enabled = self.settings.enabled;
        self.settings.enabled = false;
        let mut persist_error = None;
        if prev_enabled {
            if let Err(error) = config::write_netease_enabled_to_paths(&self.daemon_paths, false)
            {
                persist_error = Some(error.to_string());
            }
        }
        let snapshot = AuthSnapshot::logged_out(false);
        self.last_auth = Some(snapshot.clone());
        Ok(AuthUpdate {
            snapshot,
            enabled_changed: prev_enabled,
            persist_error,
        })
    }

    /// Exact-quality cache lookup.
    pub fn lookup_cached_exact(&self, track_id: i64, quality: Quality) -> Option<CachedAudio> {
        cache::lookup_audio(&self.cache, track_id, quality)
    }

    /// Exact quality first, then the best cached other quality (offline
    /// fallback, basic tiers before special tiers).
    pub fn lookup_cached_audio(&self, track_id: i64, quality: Quality) -> Option<CachedAudio> {
        lookup_cached_audio_in(&self.cache, track_id, quality)
    }

    /// Best cached *other* quality for offline fallback (never returns the
    /// requested tier; use `lookup_cached_exact` for that).
    pub fn lookup_cached_fallback(
        &self,
        track_id: i64,
        quality: Quality,
    ) -> Option<CachedAudio> {
        lookup_cached_fallback_in(&self.cache, track_id, quality)
    }

    /// Cached raw lyrics (local read, no worker).
    pub fn cached_lyrics(&self, track_id: i64) -> Option<LyricPayload> {
        cache::load_cached_lyrics(&self.cache, track_id)
    }

    /// Cached cover path/ext (local read, no worker).
    pub fn cached_cover(&self, track_id: i64) -> Option<(PathBuf, String)> {
        self.cache.find_cover(track_id)
    }

    /// Cached playlist cover path/ext (local read, no worker).
    pub fn cached_playlist_cover(&self, playlist_id: i64) -> Option<(PathBuf, String)> {
        self.cache.find_playlist_cover(playlist_id)
    }

    /// Run a cache sweep locally without a worker (used when the worker is
    /// not running so maintenance works with online disabled).
    pub fn local_sweep(
        &self,
        sweep: CacheSweep,
        protected_tracks: &HashSet<i64>,
        protected_dirs: &[PathBuf],
    ) -> Result<SweepReport, ProviderError> {
        let now = SystemTime::now();
        match sweep {
            CacheSweep::Cleanup => {
                cache::cleanup_cache(&self.cache, &self.settings, protected_tracks, now)
            }
            CacheSweep::ClearCache => Ok(cache::clear_cache(&self.cache, protected_tracks, now)),
            CacheSweep::ClearDownloads => Ok(cache::clear_downloads(
                &self.paths.netease_download_root(),
                protected_dirs,
                now,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::cache::{AudioCacheMeta, AUDIO_META_VERSION};
    use crate::online::{OnlineArtist, OnlineTrack};

    fn temp_config_paths(home: &Path) -> (Config, Paths) {
        (Config::default(), Paths::from_home(home))
    }

    #[test]
    fn quality_maps_between_config_worker_and_protocol() {
        let pairs = [
            (NeteaseQuality::Standard, Quality::Standard, OnlineQuality::Standard),
            (NeteaseQuality::Higher, Quality::Higher, OnlineQuality::Higher),
            (NeteaseQuality::Exhigh, Quality::Exhigh, OnlineQuality::Exhigh),
            (NeteaseQuality::Lossless, Quality::Lossless, OnlineQuality::Lossless),
            (NeteaseQuality::Hires, Quality::Hires, OnlineQuality::Hires),
            (NeteaseQuality::Jyeffect, Quality::Jyeffect, OnlineQuality::Jyeffect),
            (NeteaseQuality::Vivid, Quality::Vivid, OnlineQuality::Vivid),
            (NeteaseQuality::Sky, Quality::Sky, OnlineQuality::Sky),
            (NeteaseQuality::Dolby, Quality::Dolby, OnlineQuality::Dolby),
            (NeteaseQuality::Jymaster, Quality::Jymaster, OnlineQuality::Jymaster),
        ];
        for (cfg, worker, proto) in pairs {
            assert_eq!(online_quality_from_config(cfg), worker);
            assert_eq!(config_quality_from_online(worker), cfg);
            assert_eq!(online_quality(proto), worker);
            assert_eq!(protocol_quality(worker), proto);
        }
        assert_eq!(online_quality_from_config(NeteaseQuality::DEFAULT), Quality::Hires);
        for special in NeteaseQuality::SPECIAL {
            assert!(online_quality_from_config(*special).is_special());
        }
    }

    #[test]
    fn settings_default_and_custom_mapping_from_config() {
        let defaults = online_settings_from_config(&Config::default());
        assert!(!defaults.enabled);
        assert_eq!(defaults.quality, Quality::Hires);
        assert_eq!(defaults.cache_max_mb, 2048);
        assert_eq!(defaults.cache_max_age_days, 30);
        assert!(defaults.clean_on_startup);
        assert_eq!(defaults.download_transcode, DownloadTranscode::Original);
        assert_eq!(defaults.timeout_secs, 15);
        assert_eq!(defaults, OnlineSettings::default());

        let mut cfg = Config::default();
        cfg.providers.netease.enabled = true;
        cfg.providers.netease.quality = NeteaseQuality::Dolby;
        cfg.providers.netease.cache.max_size_mb = 512;
        cfg.providers.netease.cache.max_age_days = 7;
        cfg.providers.netease.cache.clean_on_startup = false;
        cfg.providers.netease.download.transcode = config::DownloadTranscode::Aac;
        let mapped = online_settings_from_config(&cfg);
        assert!(mapped.enabled);
        assert_eq!(mapped.quality, Quality::Dolby);
        assert_eq!(mapped.cache_max_mb, 512);
        assert_eq!(mapped.cache_max_age_days, 7);
        assert!(!mapped.clean_on_startup);
        assert_eq!(mapped.download_transcode, DownloadTranscode::Aac);
    }

    #[test]
    fn host_set_prefs_updates_status_without_starting_worker() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (config, paths) = temp_config_paths(home);
        let mut host = OnlineHost::new_from_config(&config, &paths, Some(home), home);
        let before = host.status_dto(config.playback.prefetch_next);
        assert!(!before.worker_started);
        assert_eq!(before.cache_max_mb, 2048);
        assert_eq!(before.cache_max_age_days, 30);
        assert!(before.clean_on_startup);
        assert!(!before.add_to_library);

        host.set_prefs(Some(512), Some(7), Some(false), Some(true));
        let after = host.status_dto(false);
        assert_eq!(after.cache_max_mb, 512);
        assert_eq!(after.cache_max_age_days, 7);
        assert!(!after.clean_on_startup);
        assert!(after.add_to_library);
        assert!(!after.prefetch_next);
        assert!(!after.worker_started);
        assert_eq!(host.worker_starts(), 0);
        assert_eq!(host.requests_sent(), 0);
        assert_eq!(host.settings().cache_max_mb, 512);
        assert_eq!(host.settings().cache_max_age_days, 7);
        assert!(!host.settings().clean_on_startup);
        assert!(host.add_to_library());

        // Partial updates leave untouched fields alone and still never start
        // the worker.
        host.set_prefs(None, Some(30), None, None);
        assert_eq!(host.settings().cache_max_mb, 512);
        assert_eq!(host.settings().cache_max_age_days, 30);
        assert!(!host.settings().clean_on_startup);
        assert!(host.add_to_library());
        assert_eq!(host.worker_starts(), 0);
        assert_eq!(host.requests_sent(), 0);
    }

    #[test]
    fn dir_expansion_defaults_tilde_relative_and_empty() {
        let home = Path::new("/home/tester");
        let cwd = Path::new("/work/cwd");
        assert_eq!(
            expand_online_dir("", Some(home), cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/home/tester/Music/ymp/cache")
        );
        assert_eq!(
            expand_online_dir("   ", Some(home), cwd, DEFAULT_DOWNLOAD_DIR),
            PathBuf::from("/home/tester/Music/ymp/downloads")
        );
        assert_eq!(
            expand_online_dir("~/Music/other", Some(home), cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/home/tester/Music/other")
        );
        assert_eq!(
            expand_online_dir("~", Some(home), cwd, DEFAULT_CACHE_DIR),
            home.to_path_buf()
        );
        assert_eq!(
            expand_online_dir("/abs/cache", Some(home), cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/abs/cache")
        );
        assert_eq!(
            expand_online_dir("rel/cache", Some(home), cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/work/cwd/rel/cache")
        );
        assert_eq!(
            expand_online_dir("  /abs/padded  ", Some(home), cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/abs/padded")
        );
        // No home: tilde paths become relative to cwd deterministically.
        assert_eq!(
            expand_online_dir("~/Music/x", None, cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/work/cwd/Music/x")
        );
        assert_eq!(
            expand_online_dir("", None, cwd, DEFAULT_CACHE_DIR),
            PathBuf::from("/work/cwd/Music/ymp/cache")
        );
    }

    #[test]
    fn online_paths_from_config_places_auth_under_config_root() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (mut cfg, paths) = temp_config_paths(home);
        cfg.providers.netease.cache.directory = "  ".into();
        cfg.providers.netease.download.directory = "rel/downloads".into();
        let derived = default_home_for_paths(&paths).unwrap();
        assert_eq!(derived, home);
        let cwd = Path::new("/daemon/cwd");
        let online_paths = online_paths_from_config(&cfg, &paths, Some(&derived), cwd);
        assert_eq!(
            online_paths.auth_path,
            paths.config_root().join("providers/netease/auth.json")
        );
        assert_eq!(online_paths.cache_dir, home.join("Music/ymp/cache"));
        assert_eq!(online_paths.download_dir, cwd.join("rel/downloads"));
        assert!(online_paths.auth_path.to_string_lossy().ends_with("providers/netease/auth.json"));

        // Custom absolute + tilde directories are honored.
        cfg.providers.netease.cache.directory = "/var/tmp/ymp-cache".into();
        cfg.providers.netease.download.directory = "~/Music/dl".into();
        let custom = online_paths_from_config(&cfg, &paths, Some(&derived), cwd);
        assert_eq!(custom.cache_dir, PathBuf::from("/var/tmp/ymp-cache"));
        assert_eq!(custom.download_dir, home.join("Music/dl"));
    }

    #[test]
    fn provider_error_mapping_and_notices() {
        assert_eq!(provider_error_code(&ProviderError::NotEnabled), "not_enabled");
        assert_eq!(
            provider_error_code(&ProviderError::EmptyUrl {
                track_id: 1,
                requested: Quality::Hires,
                reason: online::AudioUnavailableReason::VipRequired,
            }),
            "vip_required"
        );
        assert_eq!(provider_error_code(&ProviderError::Offline), "offline");

        assert_eq!(
            rpc_error_from_provider(&ProviderError::NotEnabled).code,
            ErrorCode::OnlineDisabled
        );
        assert_eq!(
            rpc_error_from_provider(&ProviderError::NotAuthenticated).code,
            ErrorCode::OnlineAuth
        );
        assert_eq!(
            rpc_error_from_provider(&ProviderError::Offline).code,
            ErrorCode::OnlineOffline
        );
        assert_eq!(
            rpc_error_from_provider(&ProviderError::RateLimited { retry_after_ms: None }).code,
            ErrorCode::OnlineRateLimited
        );
        assert_eq!(
            rpc_error_from_provider(&ProviderError::VipRequired).code,
            ErrorCode::OnlineRestricted
        );
        let empty_login = ProviderError::EmptyUrl {
            track_id: 5,
            requested: Quality::Hires,
            reason: online::AudioUnavailableReason::LoginRequired,
        };
        assert_eq!(
            rpc_error_from_provider(&empty_login).code,
            ErrorCode::OnlineAuth
        );
        let notice = online_notice_from_error(&empty_login, Some(5), Some(9));
        assert_eq!(notice.kind, NoticeKind::Error);
        assert_eq!(notice.code, "login_required");
        assert!(notice.needs_login);
        assert!(!notice.retryable);
        assert_eq!(notice.track_id, Some(5));
        assert_eq!(notice.request_id, Some(9));

        let offline = online_notice_from_error(&ProviderError::Offline, None, None);
        assert!(offline.retryable);
        assert!(!offline.needs_login);
        assert_eq!(offline.code, "offline");
        let (plain, structured) = config_write_notice("read-only");
        assert_eq!(plain.kind, NoticeKind::Warning);
        assert_eq!(structured.code, "config_write_failed");
        assert!(structured.retryable);
    }

    #[test]
    fn dto_conversions_round_trip() {
        let track = OnlineTrack {
            id: 42,
            title: "Song".into(),
            artists: vec![OnlineArtist {
                id: 1,
                name: "Artist".into(),
                avatar_url: None,
            }],
            album: Some(OnlineAlbumRef {
                id: 9,
                name: "Album".into(),
                cover_url: Some("https://img/x.jpg".into()),
            }),
            duration_ms: 1000,
            cover_url: None,
            track_no: Some(2),
            disc_no: Some(1),
            play_count: Some(7),
            fee: Some(0),
            alias: vec!["Alias".into()],
            publish_time_ms: Some(123),
        };
        let dto = OnlineTrackDto::from(&track);
        let back = OnlineTrack::from(&dto);
        assert_eq!(back, track);
        let json = serde_json::to_string(&dto).unwrap();
        assert_eq!(serde_json::from_str::<OnlineTrackDto>(&json).unwrap(), dto);

        let account = AccountSummary {
            uid: Some(7),
            nickname: Some("N".into()),
            avatar_url: None,
            vip: Some(VipInfoHint {
                vip_code: Some(11),
                active_hint: true,
                ..VipInfoHint::default()
            }),
        };
        let snapshot = AuthSnapshot {
            enabled: true,
            state: AuthState::LoggedIn(account.clone()),
        };
        let auth_dto = auth_snapshot_dto(&snapshot);
        assert!(auth_dto.enabled);
        match &auth_dto.state {
            OnlineAuthState::LoggedIn { account } => {
                assert_eq!(account.uid, Some(7));
                assert!(account.vip.as_ref().unwrap().active_hint);
            }
            other => panic!("unexpected state {other:?}"),
        }
        let json = serde_json::to_string(&auth_dto).unwrap();
        assert!(json.contains("\"status\":\"logged_in\""), "{json}");
        assert_eq!(
            serde_json::from_str::<OnlineAuthSnapshotDto>(&json).unwrap(),
            auth_dto
        );

        let outcome = QrPollOutcome {
            state: QrPollState::Unknown(777),
            message: Some("m".into()),
            auth: None,
        };
        let poll = OnlineLoginQrPollDto::from(&outcome);
        assert_eq!(poll.state, OnlineQrPollState::Unknown(777));
        let json = serde_json::to_string(&poll).unwrap();
        assert!(json.contains("\"state\":\"unknown\""), "{json}");
        assert_eq!(
            serde_json::from_str::<OnlineLoginQrPollDto>(&json).unwrap(),
            poll
        );
        let authorized = QrPollOutcome {
            state: QrPollState::Authorized,
            message: None,
            auth: Some(AuthSnapshot::logged_out(true)),
        };
        let poll = OnlineLoginQrPollDto::from(&authorized);
        assert!(poll.auth.is_some());
    }

    #[test]
    fn cache_lookup_prefers_exact_then_falls_back_to_other_quality() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let audio = cache_dir.join("netease/audio/42");
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("lossless.flac"), b"flac bytes").unwrap();
        let layout = cache::CacheLayout::new(&cache_dir);
        assert!(lookup_cached_audio_in(&layout, 42, Quality::Hires).is_some());
        let hit = lookup_cached_audio_in(&layout, 42, Quality::Hires).unwrap();
        assert_eq!(hit.file_type, "flac");
        assert_eq!(hit.path, audio.join("lossless.flac"));
        assert!(hit.cache_hit);
        assert!(lookup_cached_audio_in(&layout, 42, Quality::Standard).is_some());
        assert!(lookup_cached_audio_in(&layout, 43, Quality::Hires).is_none());

        // Exact quality is preferred when two files exist.
        std::fs::write(audio.join("hires.flac"), b"hires bytes").unwrap();
        let exact = lookup_cached_audio_in(&layout, 42, Quality::Hires).unwrap();
        assert_eq!(exact.path, audio.join("hires.flac"));
    }

    #[test]
    fn cache_fallback_prefers_basic_tiers_then_special_tiers() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let audio = cache_dir.join("netease/audio/42");
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("dolby.flac"), b"dolby bytes").unwrap();
        let layout = cache::CacheLayout::new(&cache_dir);
        // A special tier is used only when no basic tier is cached.
        let hit = lookup_cached_fallback_in(&layout, 42, Quality::Hires).unwrap();
        assert_eq!(hit.path, audio.join("dolby.flac"));
        // A cached basic tier always outranks a cached special tier.
        std::fs::write(audio.join("exhigh.flac"), b"exhigh bytes").unwrap();
        let hit = lookup_cached_fallback_in(&layout, 42, Quality::Hires).unwrap();
        assert_eq!(hit.path, audio.join("exhigh.flac"));
        // Among basic tiers the highest available wins (lossless > exhigh).
        std::fs::write(audio.join("lossless.flac"), b"lossless bytes").unwrap();
        let hit = lookup_cached_fallback_in(&layout, 42, Quality::Hires).unwrap();
        assert_eq!(hit.path, audio.join("lossless.flac"));
        // The requested tier itself is never returned by the fallback helper.
        let other = lookup_cached_fallback_in(&layout, 42, Quality::Lossless).unwrap();
        assert_ne!(other.path, audio.join("lossless.flac"));
        assert_eq!(other.path, audio.join("exhigh.flac"));
        // Exact hits still win over fallbacks.
        std::fs::write(audio.join("hires.flac"), b"hires bytes").unwrap();
        let exact = lookup_cached_audio_in(&layout, 42, Quality::Hires).unwrap();
        assert_eq!(exact.path, audio.join("hires.flac"));
    }

    #[test]
    fn track_for_remote_uri_uses_cache_metadata_or_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let audio = cache_dir.join("netease/audio/42");
        std::fs::create_dir_all(&audio).unwrap();
        let meta = AudioCacheMeta {
            version: AUDIO_META_VERSION,
            track_id: 42,
            requested_quality: Quality::Hires,
            level: "hires".into(),
            actual_quality: Some(Quality::Hires),
            file_type: "flac".into(),
            file_name: "hires.flac".into(),
            br: 0,
            size: 10,
            downgraded: false,
            trial: false,
            track: Some(OnlineTrack {
                id: 42,
                title: "Meta Title".into(),
                artists: vec![OnlineArtist {
                    id: 1,
                    name: "Meta Artist".into(),
                    avatar_url: None,
                }],
                album: Some(OnlineAlbumRef {
                    id: 2,
                    name: "Meta Album".into(),
                    cover_url: None,
                }),
                duration_ms: 4321,
                ..OnlineTrack::default()
            }),
            cached_at_ms: 1,
        };
        std::fs::write(
            audio.join("meta.json"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
        let uri = PathBuf::from("online://netease/song/42");
        let track = track_for_remote_uri(&uri, &cache_dir);
        assert_eq!(track.path, uri);
        assert_eq!(track.title, "Meta Title");
        assert_eq!(track.artist, "Meta Artist");
        assert_eq!(track.album, "Meta Album");
        assert_eq!(track.duration_ms, 4321);

        let missing = PathBuf::from("online://netease/song/99");
        let placeholder = track_for_remote_uri(&missing, &cache_dir);
        assert_eq!(placeholder.path, missing);
        assert_eq!(placeholder.title, "Track 99");
        assert!(placeholder.is_playable());

        let meta_from_track = online_track_meta_from_track(&track, 42);
        assert_eq!(meta_from_track.id, 42);
        assert_eq!(meta_from_track.title, "Meta Title");
        assert_eq!(meta_from_track.artists[0].name, "Meta Artist");
        assert_eq!(meta_from_track.duration_ms, 4321);
    }

    #[test]
    fn host_stays_lazy_and_disabled_without_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, paths) = temp_config_paths(dir.path());
        let cwd = dir.path().join("cwd");
        let mut host = OnlineHost::new_from_config(&cfg, &paths, Some(dir.path()), &cwd);
        assert!(!host.enabled());
        assert!(!host.worker_started());
        assert_eq!(host.requests_sent(), 0);
        assert_eq!(host.worker_starts(), 0);
        assert!(!host.auth_file_present());

        // Status is local-only and reflects the defaults.
        let status = host.status_dto(true);
        assert!(!status.enabled);
        assert!(!status.worker_started);
        assert_eq!(status.requests_sent, 0);
        assert_eq!(status.quality, OnlineQuality::Hires);
        assert_eq!(status.auth.state, OnlineAuthState::LoggedOut);
        assert_eq!(
            status.cache_directory,
            dir.path().join("Music/ymp/cache").to_string_lossy()
        );

        // Non-forced sends are rejected at the gate without starting a worker.
        let err = host
            .send(
                Command::Search {
                    query: "x".into(),
                    kind: SearchKind::Song,
                    limit: 10,
                    offset: 0,
                },
                false,
            )
            .unwrap_err();
        assert_eq!(err, ProviderError::NotEnabled);
        assert!(!host.worker_started());
        assert_eq!(host.requests_sent(), 0);
        assert_eq!(host.worker_starts(), 0);

        // Enabled but without credentials: anonymous browsing is allowed at
        // the gate (M1); the worker starts and receives the command. The
        // offline test worker keeps this test network-free.
        let mut cfg2 = Config::default();
        cfg2.providers.netease.enabled = true;
        let mut host2 = OnlineHost::new_from_config(&cfg2, &paths, Some(dir.path()), &cwd);
        let (factory, control) = FakeOnlineFactory::new();
        host2.install_fake_worker_factory(factory);
        let id = host2.send(Command::AuthState, false).unwrap();
        assert!(host2.worker_started());
        assert_eq!(host2.worker_starts(), 1);
        assert_eq!(host2.requests_sent(), 1);
        assert_eq!(control.worker_created(), 1);
        assert!(control
            .commands()
            .iter()
            .any(|(rid, cmd)| *rid == id && matches!(cmd, Command::AuthState)));
        assert!(control.respond(id, Ok(online::Response::Auth(AuthSnapshot::logged_out(true)))));
        let mut saw = false;
        for _ in 0..100 {
            if let Some(Event::Response { request_id, result }) = host2.poll_event() {
                if request_id == id {
                    assert!(matches!(result, Ok(online::Response::Auth(_))));
                    saw = true;
                    break;
                }
            }
        }
        assert!(saw, "fake worker response must reach the host event queue");
        host2.stop_worker();
        assert_eq!(control.shutdowns(), 1);
        assert!(!host2.worker_started());

        // rpc_error_from_provider still maps auth errors to the auth category.
        assert_eq!(
            rpc_error_from_provider(&ProviderError::NotAuthenticated).code,
            ErrorCode::OnlineAuth
        );
    }

    #[test]
    fn auth_snapshot_reads_credentials_locally_and_record_auth_writes_config() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (mut cfg, paths) = temp_config_paths(home);
        cfg.providers.netease.enabled = false;
        let cwd = home.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let online_paths = online_paths_from_config(&cfg, &paths, Some(home), &cwd);
        let file = auth::AuthFile::new(
            "MUSIC_U=abc; __csrf=def",
            "device-1",
            AccountSummary {
                uid: Some(11),
                nickname: Some("Tester".into()),
                avatar_url: None,
                vip: None,
            },
        );
        auth::save_auth(&online_paths.auth_path, &file).unwrap();
        let mut host = OnlineHost::new_from_config(&cfg, &paths, Some(home), &cwd);
        assert!(host.auth_file_present());
        let snapshot = host.current_auth_snapshot();
        assert!(!snapshot.enabled);
        match snapshot.state {
            AuthState::LoggedIn(account) => assert_eq!(account.nickname.as_deref(), Some("Tester")),
            other => panic!("expected logged in, got {other:?}"),
        }

        // Login flips enabled=true in the worker snapshot -> config write-back.
        config::write_netease_enabled_to_paths(&paths, false).unwrap();
        let logged_in = AuthSnapshot {
            enabled: true,
            state: AuthState::LoggedIn(AccountSummary {
                uid: Some(11),
                nickname: Some("Tester".into()),
                avatar_url: None,
                vip: None,
            }),
        };
        let update = host.record_auth(logged_in.clone());
        assert!(update.enabled_changed);
        assert!(update.persist_error.is_none());
        assert!(host.enabled());
        let text = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("enabled = true"), "{text}");
        assert_eq!(host.current_auth_snapshot(), logged_in);

        // Logout flips it back to false.
        let update = host.record_auth(AuthSnapshot::logged_out(false));
        assert!(update.enabled_changed);
        assert!(update.persist_error.is_none());
        assert!(!host.enabled());
        let text = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("enabled = false"), "{text}");

        // Offline logout deletes the credential file and disables online.
        let update = host.offline_logout().unwrap();
        assert!(!host.auth_file_present());
        assert_eq!(update.snapshot.state, AuthState::LoggedOut);
        assert!(!host.enabled());
    }

    #[test]
    fn set_enabled_and_quality_persist_and_keep_memory_on_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (cfg, paths) = temp_config_paths(home);
        let cwd = home.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut host = OnlineHost::new_from_config(&cfg, &paths, Some(home), &cwd);
        host.set_enabled(true).unwrap();
        assert!(host.enabled());
        host.set_quality(Quality::Dolby).unwrap();
        assert_eq!(host.quality(), Quality::Dolby);
        let text = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("enabled = true"), "{text}");
        assert!(text.contains("quality = \"dolby\""), "{text}");
        // No worker was started by config writes.
        assert!(!host.worker_started());

        // Force a write failure by pointing the config file at a directory.
        std::fs::remove_file(paths.config_file()).unwrap();
        std::fs::create_dir_all(paths.config_file()).unwrap();
        let err = host.set_enabled(false).unwrap_err();
        assert!(!err.is_empty());
        assert!(!host.enabled(), "memory state still applies after write failure");
        let err = host.set_quality(Quality::Sky).unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(host.quality(), Quality::Sky);
    }

    #[test]
    fn local_sweep_and_cache_hits_work_without_worker() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (mut cfg, paths) = temp_config_paths(home);
        let cache_dir = home.join("cache");
        cfg.providers.netease.cache.directory = cache_dir.to_string_lossy().into_owned();
        let downloads_dir = home.join("downloads");
        cfg.providers.netease.download.directory = downloads_dir.to_string_lossy().into_owned();
        let cwd = home.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let host = OnlineHost::new_from_config(&cfg, &paths, Some(home), &cwd);
        std::fs::create_dir_all(cache_dir.join("netease/audio/5")).unwrap();
        std::fs::write(cache_dir.join("netease/audio/5/hires.flac"), b"abc").unwrap();
        std::fs::create_dir_all(downloads_dir.join("netease/Artist")).unwrap();
        std::fs::write(downloads_dir.join("netease/Artist/a.mp3"), b"mp3").unwrap();
        assert!(host.lookup_cached_exact(5, Quality::Hires).is_some());
        assert!(host.cache_usage_bytes() >= 3);

        let report = host
            .local_sweep(CacheSweep::ClearDownloads, &HashSet::new(), &[])
            .unwrap();
        assert_eq!(report.removed_files, 1);
        assert!(!downloads_dir.join("netease/Artist/a.mp3").exists());
        // Clearing downloads never touches cache.
        assert!(cache_dir.join("netease/audio/5/hires.flac").exists());

        // Protected tracks survive clear_cache.
        let mut protected = HashSet::new();
        protected.insert(5);
        let report = host.local_sweep(CacheSweep::ClearCache, &protected, &[]).unwrap();
        assert_eq!(report.removed_files, 0);
        assert!(report.skipped_active_files >= 1);
        assert!(cache_dir.join("netease/audio/5/hires.flac").exists());
        let report = host.local_sweep(CacheSweep::ClearCache, &HashSet::new(), &[]).unwrap();
        assert_eq!(report.removed_files, 1);
        assert!(!cache_dir.join("netease/audio/5/hires.flac").exists());
    }
}
