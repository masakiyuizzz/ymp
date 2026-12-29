//! Public data model and structured errors for the NetEase Cloud Music
//! online provider (`src/online`).
//!
//! Nothing in this module depends on `crate::config`: the integration layer
//! maps its own config types onto [`OnlineSettings`] / [`OnlinePaths`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The five basic quality tiers that are always offered in settings.
pub const BASIC_QUALITIES: [Quality; 5] = [
    Quality::Standard,
    Quality::Higher,
    Quality::Exhigh,
    Quality::Lossless,
    Quality::Hires,
];

/// Audio quality tiers accepted by `song_url_v1` / `song_download_url_v1`.
///
/// The five basic tiers ([`BASIC_QUALITIES`]) are always selectable; the five
/// special tiers are only meaningful when the server actually returns them or
/// the account/track metadata confirms them. The service never hard-codes
/// which membership maps to which tier: the requested tier is sent as-is and
/// the actual tier is read back from the response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Standard,
    Higher,
    Exhigh,
    Lossless,
    Hires,
    Jyeffect,
    Vivid,
    Sky,
    Dolby,
    Jymaster,
}

impl Quality {
    /// The five basic tiers (alias of [`BASIC_QUALITIES`]).
    pub const BASIC: [Quality; 5] = BASIC_QUALITIES;

    /// Every tier, ordered from lowest to highest rank.
    pub const ALL: [Quality; 10] = [
        Quality::Standard,
        Quality::Higher,
        Quality::Exhigh,
        Quality::Lossless,
        Quality::Hires,
        Quality::Jyeffect,
        Quality::Vivid,
        Quality::Sky,
        Quality::Dolby,
        Quality::Jymaster,
    ];

    /// Canonical lowercase name, also used by persisted files and config.
    pub const fn as_str(self) -> &'static str {
        match self {
            Quality::Standard => "standard",
            Quality::Higher => "higher",
            Quality::Exhigh => "exhigh",
            Quality::Lossless => "lossless",
            Quality::Hires => "hires",
            Quality::Jyeffect => "jyeffect",
            Quality::Vivid => "vivid",
            Quality::Sky => "sky",
            Quality::Dolby => "dolby",
            Quality::Jymaster => "jymaster",
        }
    }

    /// Value passed as `level` to `song_url_v1` / `song_download_url_v1`.
    pub const fn as_api_level(self) -> &'static str {
        self.as_str()
    }

    /// Parse a tier name (case-insensitive, surrounding whitespace ignored).
    pub fn parse_from_str(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "standard" => Some(Quality::Standard),
            "higher" => Some(Quality::Higher),
            "exhigh" => Some(Quality::Exhigh),
            "lossless" => Some(Quality::Lossless),
            "hires" => Some(Quality::Hires),
            "jyeffect" => Some(Quality::Jyeffect),
            "vivid" => Some(Quality::Vivid),
            "sky" => Some(Quality::Sky),
            "dolby" => Some(Quality::Dolby),
            "jymaster" => Some(Quality::Jymaster),
            _ => None,
        }
    }

    /// True for the five special tiers (`jyeffect/vivid/sky/dolby/jymaster`).
    pub const fn is_special(self) -> bool {
        matches!(
            self,
            Quality::Jyeffect | Quality::Vivid | Quality::Sky | Quality::Dolby | Quality::Jymaster
        )
    }

    /// True for the five basic tiers.
    pub const fn is_base(self) -> bool {
        !self.is_special()
    }

    /// Position in [`Quality::ALL`]; used for downgrade detection.
    pub const fn rank(self) -> u8 {
        match self {
            Quality::Standard => 0,
            Quality::Higher => 1,
            Quality::Exhigh => 2,
            Quality::Lossless => 3,
            Quality::Hires => 4,
            Quality::Jyeffect => 5,
            Quality::Vivid => 6,
            Quality::Sky => 7,
            Quality::Dolby => 8,
            Quality::Jymaster => 9,
        }
    }

    /// True when `self` is a lower tier than the requested tier.
    pub const fn is_lower_than(self, requested: Quality) -> bool {
        self.rank() < requested.rank()
    }
}

impl Default for Quality {
    /// Default requested quality (matches the v0.0.3 default settings).
    fn default() -> Self {
        Quality::Hires
    }
}

impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned by `Quality::from_str`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownQuality(pub String);

impl fmt::Display for UnknownQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown quality tier")
    }
}

impl std::error::Error for UnknownQuality {}

impl FromStr for Quality {
    type Err = UnknownQuality;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Quality::parse_from_str(s).ok_or_else(|| UnknownQuality(s.to_string()))
    }
}

/// Download transcode policy. `Aac` is a reserved placeholder: no encoder is
/// bundled, so download requests under `Aac` fail with `NotImplemented`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadTranscode {
    #[default]
    Original,
    Aac,
}

impl DownloadTranscode {
    pub const fn as_str(self) -> &'static str {
        match self {
            DownloadTranscode::Original => "original",
            DownloadTranscode::Aac => "aac",
        }
    }

    pub fn parse_from_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "original" => Some(DownloadTranscode::Original),
            "aac" => Some(DownloadTranscode::Aac),
            _ => None,
        }
    }
}

impl fmt::Display for DownloadTranscode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Filesystem paths used by the online service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlinePaths {
    /// Credential file (chmod 0600, parent directory 0700).
    pub auth_path: PathBuf,
    /// Automatic playback cache root (`.../cache`).
    pub cache_dir: PathBuf,
    /// User-requested downloads root (`.../downloads`).
    pub download_dir: PathBuf,
}

impl OnlinePaths {
    /// Default layout below a given home directory:
    /// - `~/.config/ym/ymp/providers/netease/auth.json`
    /// - `~/Music/ymp/cache`
    /// - `~/Music/ymp/downloads`
    pub fn from_home(home: &Path) -> Self {
        Self {
            auth_path: home.join(".config/ym/ymp/providers/netease/auth.json"),
            cache_dir: home.join("Music/ymp/cache"),
            download_dir: home.join("Music/ymp/downloads"),
        }
    }

    /// Resolve default paths from `$HOME` (plus `YM_CONFIG_DIR` /
    /// `XDG_CONFIG_HOME` for the credential file, mirroring the app config
    /// path priority); `None` when `HOME` is unset or empty.
    ///
    /// Priority for the config root: absolute `YM_CONFIG_DIR` > absolute
    /// `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`, then `ymp`. Relative
    /// overrides are ignored. Cache and download roots stay below
    /// `$HOME/Music/ymp`.
    pub fn from_env() -> Option<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())?;
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let ym = std::env::var_os("YM_CONFIG_DIR").map(PathBuf::from);
        Some(Self::from_home_with_config_env(
            &home,
            xdg.as_deref(),
            ym.as_deref(),
        ))
    }

    /// Pure path resolution with explicit config-root environment inputs
    /// (same priority as `crate::config::Paths`).
    pub(super) fn from_home_with_config_env(
        home: &Path,
        xdg_config_home: Option<&Path>,
        ym_config_dir: Option<&Path>,
    ) -> Self {
        let config_base = ym_config_dir
            .filter(|path| path.is_absolute())
            .map(Path::to_path_buf)
            .or_else(|| {
                xdg_config_home
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join("ym"))
            })
            .unwrap_or_else(|| home.join(".config").join("ym"));
        let mut paths = Self::from_home(home);
        paths.auth_path = config_base
            .join("ymp")
            .join("providers/netease/auth.json");
        paths
    }

    /// `cache/netease` — everything owned by the provider inside the cache.
    pub fn netease_cache_root(&self) -> PathBuf {
        self.cache_dir.join("netease")
    }

    /// `downloads/netease` — everything owned by the provider inside downloads.
    pub fn netease_download_root(&self) -> PathBuf {
        self.download_dir.join("netease")
    }

    /// `cache/netease/tmp` — temporary `.part` files for atomic cache writes.
    pub fn cache_tmp_dir(&self) -> PathBuf {
        self.cache_dir.join("netease").join("tmp")
    }
}

/// Settings consumed by the online service. The integration layer owns the
/// mapping from `config.toml`; this module never reads config files itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineSettings {
    /// Whether online operations are allowed. Login commands still work while
    /// disabled; a successful login flips this to `true` in the reported state.
    ///
    /// This is the single source of truth for enablement. It seeds the worker
    /// at `OnlineService::start`; afterwards `SetEnabled`, a successful login
    /// (`true`) and `Logout` (`false`) are the only transitions, and
    /// `SetSettings` preserves the live value (the `enabled` field of a
    /// settings snapshot passed to `SetSettings` is ignored so stale settings
    /// never override a login/logout result).
    pub enabled: bool,
    /// Preferred quality tier (requested as-is; actual tier comes from the API).
    pub quality: Quality,
    /// Cache capacity budget in MiB (`0` disables size-based eviction).
    pub cache_max_mb: u64,
    /// Cache age budget in days (`0` disables age-based eviction).
    pub cache_max_age_days: u64,
    /// Download transcode policy (`Original` only; `Aac` is a placeholder).
    pub download_transcode: DownloadTranscode,
    /// Per-request network timeout in seconds.
    pub timeout_secs: u64,
    /// Run one cache cleanup pass when the worker starts enabled.
    pub clean_on_startup: bool,
}

impl Default for OnlineSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            quality: Quality::Hires,
            cache_max_mb: 2048,
            cache_max_age_days: 30,
            download_transcode: DownloadTranscode::Original,
            timeout_secs: 15,
            clean_on_startup: true,
        }
    }
}

impl OnlineSettings {
    /// Effective request timeout clamped to a sane range (1..=300 seconds).
    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.clamp(1, 300)
    }
}

/// Why an audio URL request did not yield a playable stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioUnavailableReason {
    LoginRequired,
    VipRequired,
    CopyrightRestricted,
    /// Kept for API stability: no documented NetEase per-track code maps to
    /// it, so unavailable-reason parsing never infers this variant.
    RegionRestricted,
    Unknown,
}

impl AudioUnavailableReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            AudioUnavailableReason::LoginRequired => "login_required",
            AudioUnavailableReason::VipRequired => "vip_required",
            AudioUnavailableReason::CopyrightRestricted => "copyright_restricted",
            AudioUnavailableReason::RegionRestricted => "region_restricted",
            AudioUnavailableReason::Unknown => "unavailable",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            AudioUnavailableReason::LoginRequired => "sign in to play this track",
            AudioUnavailableReason::VipRequired => "VIP membership is required",
            AudioUnavailableReason::CopyrightRestricted => "unavailable due to copyright restrictions",
            AudioUnavailableReason::RegionRestricted => "unavailable in this region",
            AudioUnavailableReason::Unknown => "no playable stream was returned",
        }
    }
}

impl fmt::Display for AudioUnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured provider error.
///
/// `Display` output is friendly and deliberately never contains cookies,
/// tokens, passwords, captchas, QR content or complete signed URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// Online operations are disabled (`enabled = false`).
    NotEnabled,
    /// The worker thread is no longer running.
    WorkerUnavailable,
    /// No valid session is available.
    NotAuthenticated,
    /// A stored session exists but the server rejected it.
    LoginExpired,
    /// Network/transport failure.
    Offline,
    /// Request exceeded the configured timeout.
    Timeout,
    /// Server-side throttling / risk control.
    RateLimited { retry_after_ms: Option<u64> },
    /// Wrong account or password.
    BadCredentials { code: Option<i64> },
    /// Other login rejection (captcha wrong, account missing, cookie invalid...).
    LoginRejected { code: Option<i64>, reason: String },
    /// Invalid caller input; `detail` never echoes secrets.
    InvalidInput { field: &'static str, detail: String },
    /// Requested resource was not found.
    NotFound { what: &'static str },
    /// VIP membership required (hint from URL/response metadata).
    VipRequired,
    /// Copyright restriction (hint from URL/response metadata).
    CopyrightRestricted,
    /// Region restriction. Kept for API stability; NetEase exposes no
    /// documented per-track code for it, so parsing never infers this variant.
    RegionRestricted,
    /// The URL endpoint returned an empty URL.
    EmptyUrl {
        track_id: i64,
        requested: Quality,
        reason: AudioUnavailableReason,
    },
    /// Unknown or unsupported (possibly encrypted) media format.
    UnsupportedFormat { format: String },
    /// Feature explicitly not implemented (for example AAC transcoding).
    NotImplemented { feature: &'static str },
    /// Unexpected/unmappable service response.
    ProtocolError { code: Option<i64>, detail: String },
    /// Credential/cache/download storage failure.
    Storage { detail: String },
    /// Local I/O failure.
    Io { detail: String },
    /// The same operation (same cache/download key) is already in progress.
    Busy,
    /// Operation was cancelled (explicit cancel or generation bump).
    Cancelled,
    /// Internal invariant failure.
    Internal { detail: String },
}

impl ProviderError {
    /// Stable machine-readable error code for RPC/status mapping.
    pub const fn code(&self) -> &'static str {
        match self {
            ProviderError::NotEnabled => "not_enabled",
            ProviderError::WorkerUnavailable => "worker_unavailable",
            ProviderError::NotAuthenticated => "not_authenticated",
            ProviderError::LoginExpired => "login_expired",
            ProviderError::Offline => "offline",
            ProviderError::Timeout => "timeout",
            ProviderError::RateLimited { .. } => "rate_limited",
            ProviderError::BadCredentials { .. } => "bad_credentials",
            ProviderError::LoginRejected { .. } => "login_rejected",
            ProviderError::InvalidInput { .. } => "invalid_input",
            ProviderError::NotFound { .. } => "not_found",
            ProviderError::VipRequired => "vip_required",
            ProviderError::CopyrightRestricted => "copyright_restricted",
            ProviderError::RegionRestricted => "region_restricted",
            ProviderError::EmptyUrl { .. } => "empty_url",
            ProviderError::UnsupportedFormat { .. } => "unsupported_format",
            ProviderError::NotImplemented { .. } => "not_implemented",
            ProviderError::ProtocolError { .. } => "protocol_error",
            ProviderError::Storage { .. } => "storage",
            ProviderError::Io { .. } => "io",
            ProviderError::Busy => "busy",
            ProviderError::Cancelled => "cancelled",
            ProviderError::Internal { .. } => "internal",
        }
    }

    /// Whether retrying later may succeed without user action.
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            ProviderError::Offline | ProviderError::Timeout | ProviderError::RateLimited { .. }
        )
    }

    /// Whether the user needs to sign in (again).
    pub const fn needs_login(&self) -> bool {
        matches!(
            self,
            ProviderError::NotAuthenticated | ProviderError::LoginExpired
        )
    }

    /// Convert an unavailable reason into a structured `ProviderError`.
    pub fn from_unavailable(
        track_id: i64,
        requested: Quality,
        reason: AudioUnavailableReason,
    ) -> Self {
        match reason {
            AudioUnavailableReason::LoginRequired => ProviderError::EmptyUrl {
                track_id,
                requested,
                reason,
            },
            AudioUnavailableReason::VipRequired => ProviderError::EmptyUrl {
                track_id,
                requested,
                reason,
            },
            AudioUnavailableReason::CopyrightRestricted => ProviderError::EmptyUrl {
                track_id,
                requested,
                reason,
            },
            AudioUnavailableReason::RegionRestricted => ProviderError::EmptyUrl {
                track_id,
                requested,
                reason,
            },
            AudioUnavailableReason::Unknown => ProviderError::EmptyUrl {
                track_id,
                requested,
                reason,
            },
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderError::NotEnabled => f.write_str("online provider is not enabled"),
            ProviderError::WorkerUnavailable => f.write_str("online service is not running"),
            ProviderError::NotAuthenticated => f.write_str("not signed in"),
            ProviderError::LoginExpired => f.write_str("login session has expired"),
            ProviderError::Offline => f.write_str("network unavailable"),
            ProviderError::Timeout => f.write_str("request timed out"),
            ProviderError::RateLimited { .. } => {
                f.write_str("too many requests; try again later")
            }
            ProviderError::BadCredentials { code } => match code {
                Some(code) => write!(f, "invalid account or password (code {code})"),
                None => f.write_str("invalid account or password"),
            },
            ProviderError::LoginRejected { code, reason } => match code {
                Some(code) => write!(f, "login rejected: {reason} (code {code})"),
                None => write!(f, "login rejected: {reason}"),
            },
            ProviderError::InvalidInput { field, detail } => {
                write!(f, "invalid {field}: {detail}")
            }
            ProviderError::NotFound { what } => write!(f, "{what} not found"),
            ProviderError::VipRequired => f.write_str("VIP membership is required"),
            ProviderError::CopyrightRestricted => {
                f.write_str("track is unavailable due to copyright restrictions")
            }
            ProviderError::RegionRestricted => {
                f.write_str("track is unavailable in this region")
            }
            ProviderError::EmptyUrl {
                track_id,
                requested,
                reason,
            } => write!(
                f,
                "no playable stream for track {track_id} at {requested}: {}",
                reason.message()
            ),
            ProviderError::UnsupportedFormat { format } => {
                write!(f, "unsupported media format: {format}")
            }
            ProviderError::NotImplemented { feature } => {
                write!(f, "{feature} is not implemented")
            }
            ProviderError::ProtocolError { code, detail } => match code {
                Some(code) => write!(f, "unexpected response from service (code {code}): {detail}"),
                None => write!(f, "unexpected response from service: {detail}"),
            },
            ProviderError::Storage { detail } => write!(f, "cache storage error: {detail}"),
            ProviderError::Io { detail } => write!(f, "i/o error: {detail}"),
            ProviderError::Busy => f.write_str("the same operation is already in progress"),
            ProviderError::Cancelled => f.write_str("operation cancelled"),
            ProviderError::Internal { detail } => write!(f, "internal error: {detail}"),
        }
    }
}

impl std::error::Error for ProviderError {}

/// Artist reference embedded in tracks/albums.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineArtist {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// Album reference embedded in a track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAlbumRef {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub cover_url: Option<String>,
}

/// A song/track returned by search, playlists, albums or artist lookups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineTrack {
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<OnlineArtist>,
    #[serde(default)]
    pub album: Option<OnlineAlbumRef>,
    /// Duration in milliseconds.
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub track_no: Option<u32>,
    #[serde(default)]
    pub disc_no: Option<u32>,
    #[serde(default)]
    pub play_count: Option<u64>,
    /// NetEase `fee` bitmask (display hint only, never a hard permission rule).
    #[serde(default)]
    pub fee: Option<i64>,
    #[serde(default)]
    pub alias: Vec<String>,
    #[serde(default)]
    pub publish_time_ms: Option<i64>,
}

impl OnlineTrack {
    /// Artist names in order.
    pub fn artist_names(&self) -> Vec<&str> {
        self.artists.iter().map(|a| a.name.as_str()).collect()
    }

    /// Joined artist display line (`"Unknown Artist"` when none).
    pub fn artist_display(&self) -> String {
        if self.artists.is_empty() {
            "Unknown Artist".to_string()
        } else {
            self.artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }

    /// Album name fallback.
    pub fn album_display(&self) -> String {
        self.album
            .as_ref()
            .map(|a| a.name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or("Unknown Album")
            .to_string()
    }
}

/// Playlist summary used in search, user playlists and playlist detail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlinePlaylist {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub creator: Option<String>,
    #[serde(default)]
    pub creator_id: Option<i64>,
    #[serde(default)]
    pub track_count: u32,
    #[serde(default)]
    pub play_count: Option<u64>,
    #[serde(default)]
    pub subscribed: Option<bool>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub updated_at_ms: Option<i64>,
}

/// Playlist detail with the (possibly partial) inline tracks and full ID list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlinePlaylistDetail {
    pub playlist: OnlinePlaylist,
    #[serde(default)]
    pub tracks: Vec<OnlineTrack>,
    /// Complete ordered track ID list (`playlist.trackIds`).
    #[serde(default)]
    pub track_ids: Vec<i64>,
}

/// Album summary (search results, artist albums).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAlbumSummary {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub artist_names: Vec<String>,
    #[serde(default)]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub publish_time_ms: Option<i64>,
}

/// Album detail with its songs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAlbum {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub artists: Vec<OnlineArtist>,
    #[serde(default)]
    pub publish_time_ms: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub track_count: u32,
    #[serde(default)]
    pub songs: Vec<OnlineTrack>,
}

/// Artist summary (search results).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineArtistSummary {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub album_count: Option<u32>,
    #[serde(default)]
    pub song_count: Option<u64>,
}

/// Artist detail with hot songs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineArtistDetail {
    pub artist: OnlineArtist,
    #[serde(default)]
    pub alias: Vec<String>,
    #[serde(default)]
    pub brief_desc: Option<String>,
    #[serde(default)]
    pub album_count: Option<u32>,
    #[serde(default)]
    pub song_count: Option<u64>,
    #[serde(default)]
    pub hot_songs: Vec<OnlineTrack>,
}

/// Generic paginated result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: Option<u64>,
    pub limit: u32,
    pub offset: u32,
    pub has_more: bool,
}

impl<T> Page<T> {
    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Page<U> {
        Page {
            items: self.items.into_iter().map(&mut f).collect(),
            total: self.total,
            limit: self.limit,
            offset: self.offset,
            has_more: self.has_more,
        }
    }
}

/// Search scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchKind {
    Song,
    Album,
    Artist,
    Playlist,
}

impl SearchKind {
    /// `cloudsearch` `type` parameter value.
    pub const fn api_type(self) -> &'static str {
        match self {
            SearchKind::Song => "1",
            SearchKind::Album => "10",
            SearchKind::Artist => "100",
            SearchKind::Playlist => "1000",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            SearchKind::Song => "song",
            SearchKind::Album => "album",
            SearchKind::Artist => "artist",
            SearchKind::Playlist => "playlist",
        }
    }

    pub fn parse_from_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "song" | "songs" | "track" | "1" => Some(SearchKind::Song),
            "album" | "albums" | "10" => Some(SearchKind::Album),
            "artist" | "artists" | "100" => Some(SearchKind::Artist),
            "playlist" | "playlists" | "1000" => Some(SearchKind::Playlist),
            _ => None,
        }
    }
}

/// Search result variant matching the requested [`SearchKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchOutcome {
    Songs(Page<OnlineTrack>),
    Albums(Page<OnlineAlbumSummary>),
    Artists(Page<OnlineArtistSummary>),
    Playlists(Page<OnlinePlaylist>),
}

/// Order for `artist_songs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ArtistSongOrder {
    #[default]
    Hot,
    Time,
}

impl ArtistSongOrder {
    pub const fn as_str(self) -> &'static str {
        match self {
            ArtistSongOrder::Hot => "hot",
            ArtistSongOrder::Time => "time",
        }
    }
}

/// Which URL endpoint produced an [`AudioSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioEndpoint {
    /// `song_download_url_v1` (download chain only).
    DownloadV1,
    /// `song_url_v1`.
    PlayV1,
    /// Legacy `song_url`.
    Legacy,
}

/// A resolved, playable audio stream.
///
/// `url` is a signed CDN URL: **never log or persist it**. The `Debug` impl
/// and [`AudioSource::redacted_url`] redact the query string; cache metadata
/// never stores the URL.
#[derive(Clone, PartialEq, Eq)]
pub struct AudioSource {
    pub track_id: i64,
    pub url: String,
    /// Actual container/codec type from the response, lowercase (`mp3`, `flac`, `m4a`...).
    pub file_type: String,
    /// Actual level string reported by the API; `"unknown"` when a legacy
    /// response omits `level` and the bitrate does not identify a tier.
    pub level: String,
    /// Parsed actual tier when the reported level is a known tier name.
    pub actual_quality: Option<Quality>,
    /// Tier that was requested.
    pub requested: Quality,
    /// Bitrate in bits per second (`0` when unknown).
    pub br: u64,
    /// Size in bytes (`0` when unknown).
    pub size: u64,
    /// True when a `freeTrialInfo` payload marks this as a preview clip.
    pub trial: bool,
    /// True when the actual tier is lower than the requested tier.
    pub downgraded: bool,
    /// Endpoint that produced this stream.
    pub endpoint: AudioEndpoint,
}

impl AudioSource {
    /// URL with userinfo and query/fragment redacted.
    pub fn redacted_url(&self) -> String {
        crate::online::parse::redact_url(&self.url)
    }
}

impl fmt::Debug for AudioSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioSource")
            .field("track_id", &self.track_id)
            .field("url", &self.redacted_url())
            .field("file_type", &self.file_type)
            .field("level", &self.level)
            .field("actual_quality", &self.actual_quality)
            .field("requested", &self.requested)
            .field("br", &self.br)
            .field("size", &self.size)
            .field("trial", &self.trial)
            .field("downgraded", &self.downgraded)
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// Raw lyric strings returned by `lyric_new` (verbatim; parsing lives in the
/// lyrics core module, not here).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricPayload {
    #[serde(default)]
    pub lrc: Option<String>,
    #[serde(default)]
    pub yrc: Option<String>,
    #[serde(default)]
    pub tlyric: Option<String>,
    #[serde(default)]
    pub ytlrc: Option<String>,
}

impl LyricPayload {
    pub fn is_empty(&self) -> bool {
        self.lrc.as_deref().map_or(true, str::is_empty)
            && self.yrc.as_deref().map_or(true, str::is_empty)
            && self.tlyric.as_deref().map_or(true, str::is_empty)
            && self.ytlrc.as_deref().map_or(true, str::is_empty)
    }

    pub fn has_word_lyrics(&self) -> bool {
        self.yrc.as_deref().is_some_and(|s| !s.is_empty())
    }

    /// Best single track text for a `.lrc` sidecar: `lrc` first, then `yrc`.
    pub fn sidecar_text(&self) -> Option<&str> {
        self.lrc
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.yrc.as_deref().filter(|s| !s.trim().is_empty()))
    }
}

/// VIP information hint extracted from `vip_info_v2` / `vip_info`.
///
/// This is display-only information; it is never used as a hard permission
/// decision. Actual availability always comes from the per-track URL response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VipInfoHint {
    #[serde(default)]
    pub vip_code: Option<i64>,
    #[serde(default)]
    pub is_sign: Option<bool>,
    #[serde(default)]
    pub expire_time_ms: Option<i64>,
    #[serde(default)]
    pub red_vip_level: Option<i64>,
    #[serde(default)]
    pub redplus_level: Option<i64>,
    #[serde(default)]
    pub music_package_vip_code: Option<i64>,
    #[serde(default)]
    pub music_package_is_sign: Option<bool>,
    #[serde(default)]
    pub music_package_expire_time_ms: Option<i64>,
    #[serde(default)]
    pub associator_vip_code: Option<i64>,
    #[serde(default)]
    pub associator_is_sign: Option<bool>,
    #[serde(default)]
    pub associator_expire_time_ms: Option<i64>,
    /// Structural hint: any positive level/code or a signed package flag.
    #[serde(default)]
    pub active_hint: bool,
}

impl VipInfoHint {
    /// True when no field carried any value.
    pub fn is_empty(&self) -> bool {
        self.vip_code.is_none()
            && self.is_sign.is_none()
            && self.expire_time_ms.is_none()
            && self.red_vip_level.is_none()
            && self.redplus_level.is_none()
            && self.music_package_vip_code.is_none()
            && self.music_package_is_sign.is_none()
            && self.music_package_expire_time_ms.is_none()
            && self.associator_vip_code.is_none()
            && self.associator_is_sign.is_none()
            && self.associator_expire_time_ms.is_none()
    }

    /// Latest known package expiry timestamp in milliseconds, if any.
    pub fn latest_expire_ms(&self) -> Option<i64> {
        [
            self.expire_time_ms,
            self.music_package_expire_time_ms,
            self.associator_expire_time_ms,
        ]
        .into_iter()
        .flatten()
        .max()
    }
}

/// Non-sensitive account summary persisted in the auth file and shown in UI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    #[serde(default)]
    pub uid: Option<i64>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    /// VIP hint parsed from `vip_info_v2` / `vip_info`.
    #[serde(default)]
    pub vip: Option<VipInfoHint>,
}

impl AccountSummary {
    /// Fill missing fields from another (richer or newer) summary in place.
    pub fn merge_from(&mut self, other: AccountSummary) {
        if other.uid.is_some() {
            self.uid = other.uid;
        }
        if other.nickname.is_some() {
            self.nickname = other.nickname;
        }
        if other.avatar_url.is_some() {
            self.avatar_url = other.avatar_url;
        }
        if other.vip.is_some() {
            self.vip = other.vip;
        }
    }
}

/// Login/session state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AuthState {
    /// No stored session.
    #[default]
    LoggedOut,
    /// Stored session with cached account summary (not yet validated this run
    /// until `RefreshAccount` succeeds).
    LoggedIn(AccountSummary),
    /// Stored session was rejected by the server; summary is kept for display.
    Expired(AccountSummary),
}

impl AuthState {
    pub const fn is_logged_in(&self) -> bool {
        matches!(self, AuthState::LoggedIn(_))
    }

    pub fn account(&self) -> Option<&AccountSummary> {
        match self {
            AuthState::LoggedOut => None,
            AuthState::LoggedIn(account) | AuthState::Expired(account) => Some(account),
        }
    }
}

/// Snapshot of provider enablement plus auth state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSnapshot {
    pub enabled: bool,
    pub state: AuthState,
}

impl AuthSnapshot {
    pub fn logged_out(enabled: bool) -> Self {
        Self {
            enabled,
            state: AuthState::LoggedOut,
        }
    }
}

/// QR login polling states mapped from the 800/801/802/803 codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QrPollState {
    /// 800: QR code expired; start a new login.
    Expired,
    /// 801: waiting for the user to scan.
    WaitingScan,
    /// 802: scanned, waiting for confirmation on the phone.
    WaitingConfirm,
    /// 803: authorized; session was adopted.
    Authorized,
    /// Any other code.
    Unknown(i64),
}

impl QrPollState {
    pub const fn code(self) -> i64 {
        match self {
            QrPollState::Expired => 800,
            QrPollState::WaitingScan => 801,
            QrPollState::WaitingConfirm => 802,
            QrPollState::Authorized => 803,
            QrPollState::Unknown(code) => code,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            QrPollState::Expired => "expired",
            QrPollState::WaitingScan => "waiting_scan",
            QrPollState::WaitingConfirm => "waiting_confirm",
            QrPollState::Authorized => "authorized",
            QrPollState::Unknown(_) => "unknown",
        }
    }
}

/// Boolean QR module matrix (row-major, no quiet zone).
///
/// The UI renders it as half-block characters or ANSI blocks according to the
/// theme. The matrix encodes the QR login URL, so its `Debug` only prints the
/// dimensions.
#[derive(Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub width: usize,
    pub height: usize,
    /// Row-major `width * height` modules; `true` = dark module.
    pub modules: Vec<bool>,
}

impl QrMatrix {
    /// Whether module `(x, y)` is dark; out-of-range coordinates are light.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.modules
            .get(y * self.width + x)
            .copied()
            .unwrap_or(false)
    }
}

impl fmt::Debug for QrMatrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrMatrix")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Result of `LoginQrStart`: key for polling, URL for rendering, and its matrix.
///
/// `key` and `url` are sensitive login material and redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct QrLoginStart {
    pub key: String,
    pub url: String,
    pub matrix: QrMatrix,
}

impl fmt::Debug for QrLoginStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrLoginStart")
            .field("key", &"<redacted>")
            .field("url", &"<redacted>")
            .field("matrix", &self.matrix)
            .finish()
    }
}

/// Result of `LoginQrPoll`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrPollOutcome {
    pub state: QrPollState,
    /// Server message, sanitized (never contains cookies or URLs with queries).
    pub message: Option<String>,
    /// Present when `state == Authorized`: the new logged-in snapshot.
    pub auth: Option<AuthSnapshot>,
}

/// Kind of transfer reported by [`Progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferKind {
    CacheAudio,
    DownloadAudio,
    Cover,
}

/// Stage of a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferStage {
    Resolving,
    Downloading,
    Finalizing,
    Done,
}

/// Throttled transfer progress carried by `Event::Progress`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub track_id: i64,
    pub kind: TransferKind,
    pub stage: TransferStage,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

/// Result of `CacheAudio` / a cache hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedAudio {
    pub track_id: i64,
    pub requested: Quality,
    /// Actual level string from the API (or `"unknown"` when it could not be
    /// determined from a legacy response).
    pub level: String,
    pub actual_quality: Option<Quality>,
    pub file_type: String,
    /// Absolute or configured-root-relative cache path of the audio file.
    pub path: PathBuf,
    pub size: u64,
    pub br: u64,
    /// True when the result came from existing cache without network access.
    pub cache_hit: bool,
    pub downgraded: bool,
    pub trial: bool,
}

/// Result of `DownloadAudio` (saved under `downloads/netease/...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadResult {
    pub track_id: i64,
    pub path: PathBuf,
    pub file_type: String,
    pub requested: Quality,
    pub level: String,
    pub actual_quality: Option<Quality>,
    pub br: u64,
    pub size: u64,
    pub downgraded: bool,
    pub cover_path: Option<PathBuf>,
    pub lyric_path: Option<PathBuf>,
}

/// Result of `FetchCover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverResult {
    pub track_id: i64,
    pub path: PathBuf,
    pub file_type: String,
    pub size: u64,
    pub cache_hit: bool,
}

/// Result of `FetchPlaylistCover`.
///
/// Carries only the local cache location and image metadata; the signed CDN
/// URL is never stored in the result or printed by `Debug`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistCover {
    pub playlist_id: i64,
    pub path: PathBuf,
    pub file_type: String,
    pub size: u64,
    pub cache_hit: bool,
}

/// Report produced by cache cleanup / clearing / downloads clearing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub removed_files: usize,
    pub removed_bytes: u64,
    /// Bytes still present in the swept area after the operation.
    pub remaining_bytes: u64,
    /// Files skipped because they belong to an in-flight operation.
    pub skipped_active_files: usize,
    pub skipped_active_bytes: u64,
}
