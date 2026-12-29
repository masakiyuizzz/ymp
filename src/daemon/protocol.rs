//! Wire protocol for the session daemon (docs/ymp.md sections 3.1-3.2).
//!
//! Transport: Unix domain socket, one JSON object per line (JSON Lines).
//! Every message carries "v": PROTOCOL_VERSION. The first line sent by a
//! client is always the handshake:
//!
//!   {"type":"hello","v":2,"protocol":2,"app_version":"0.0.1","role":"ui"}
//!   {"type":"request","v":2,"id":7,"cmd":"status","json":true}
//!   {"type":"response","v":2,"id":7,"ok":true,"result":{"type":"status",...}}
//!   {"type":"event","v":2,"event":"status",...}
//!
//! "type" distinguishes the wire messages: hello/request from clients,
//! hello_ok/hello_error/response/event from the server. Events are broadcast
//! to every connected client; responses only answer the requesting client
//! (matched by "id").

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{EqualizerPreset, EqualizerSettings, EQ_GAIN_MAX_DB, EQ_GAIN_MIN_DB};
use crate::core::{CoverRef, PlaybackOrder, Preset, Repeat, Track};

/// Protocol version carried by every message ("v" and hello "protocol").
///
/// v2 adds the online provider commands/results/events (`online_*`): the
/// daemon serves them asynchronously while still answering every RPC with
/// exactly one response envelope carrying the same `id`.
pub const PROTOCOL_VERSION: u32 = 2;
/// Human readable protocol name (documentation / diagnostics).
pub const PROTOCOL_NAME: &str = "ymp-session";
/// Version reported in the handshake; from Cargo.toml.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Session name used when --session is not given.
pub const DEFAULT_SESSION_NAME: &str = "default";
/// Hidden flag used to re-exec the same binary as the daemon.
pub const INTERNAL_DAEMON_FLAG: &str = "--daemon-internal";
/// Session selector flag.
pub const SESSION_FLAG: &str = "--session";
/// Upper bound for a single JSON line (protects both sides from bad input).
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Seconds a freshly accepted connection may take to send its hello.
pub const HANDSHAKE_TIMEOUT_SECS: u64 = 5;
/// Default time a client waits for a response.
pub const REQUEST_TIMEOUT_SECS: u64 = 10;
/// Default time the launcher waits for a spawned daemon to accept connections.
pub const READY_TIMEOUT_SECS: u64 = 5;

/// Process exit codes (docs/ymp.md section 3.2).
pub mod exit_code {
    pub const SUCCESS: i32 = 0;
    pub const RUNTIME: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const NO_SESSION: i32 = 3;
    pub const TERMINAL: i32 = 4;
}

pub fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

fn default_true() -> bool {
    true
}

/// Default equalizer preset name used when `EqualizerDto.preset` is omitted.
fn default_eq_preset() -> String {
    EqualizerPreset::Flat.as_str().to_string()
}

/// Default page size for online catalog requests.
pub fn default_online_limit() -> u32 {
    30
}

pub fn handshake_timeout() -> Duration {
    Duration::from_secs(HANDSHAKE_TIMEOUT_SECS)
}

pub fn request_timeout() -> Duration {
    Duration::from_secs(REQUEST_TIMEOUT_SECS)
}

pub fn ready_timeout() -> Duration {
    Duration::from_secs(READY_TIMEOUT_SECS)
}

/// Session names: [A-Za-z0-9._-]{1,64} (docs/ymp.md section 3.1).
pub fn validate_session_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 64
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "invalid session name {name:?}: expected [A-Za-z0-9._-]{{1,64}}"
        ));
    }
    Ok(())
}

/// Which kind of client is connecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientRole {
    Ui,
    Ctl,
}

impl ClientRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ui => "ui",
            Self::Ctl => "ctl",
        }
    }
}

impl fmt::Display for ClientRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Client -> server handshake (always the first line).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    #[serde(default = "default_protocol_version")]
    pub v: u32,
    pub protocol: u32,
    #[serde(default)]
    pub app_version: String,
    pub role: ClientRole,
}

/// Server -> client handshake acceptance, carrying the initial snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    #[serde(default = "default_protocol_version")]
    pub v: u32,
    pub protocol: u32,
    pub app_version: String,
    pub role: ClientRole,
    pub session: String,
    pub pid: u32,
    /// True when session.background = true (UI detach keeps playing).
    pub background: bool,
    pub status: StatusSnapshot,
}

/// Server -> client handshake rejection (for example protocol mismatch).
/// The running session keeps running; only this connection is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloError {
    #[serde(default = "default_protocol_version")]
    pub v: u32,
    /// Protocol version the server speaks.
    pub protocol: u32,
    /// Application version the server runs.
    pub app_version: String,
    pub error: RpcError,
}

/// Strongly typed error codes shared by RPC errors and client errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ProtocolMismatch,
    ProtocolError,
    InvalidArgument,
    InvalidState,
    NotFound,
    AlreadyExists,
    NoSession,
    Backend,
    Internal,
    /// Online provider is disabled (`providers.netease.enabled = false`) or
    /// not lazily started.
    OnlineDisabled,
    /// Online operation needs a valid login (not signed in / session expired /
    /// bad credentials / login rejected / VIP-only login hint).
    OnlineAuth,
    /// Network unreachable or timed out; retrying later may succeed.
    OnlineOffline,
    /// Provider rate limited / risk controlled.
    OnlineRateLimited,
    /// Track or resource is restricted (VIP / copyright / region / empty URL).
    OnlineRestricted,
    /// Encrypted / unsupported media format or an unimplemented feature.
    OnlineUnsupported,
    /// Cache/download/credential storage or local I/O failure.
    OnlineStorage,
    /// Unexpected provider/worker failure (protocol change, worker stopped).
    OnlineInternal,
}

impl ErrorCode {
    /// CLI exit code mapping (docs/ymp.md section 3.2):
    /// 0 success, 1 runtime, 2 usage, 3 no running session.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::InvalidArgument => exit_code::USAGE,
            Self::NoSession => exit_code::NO_SESSION,
            _ => exit_code::RUNTIME,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::ProtocolError => "protocol_error",
            Self::InvalidArgument => "invalid_argument",
            Self::InvalidState => "invalid_state",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::NoSession => "no_session",
            Self::Backend => "backend",
            Self::Internal => "internal",
            Self::OnlineDisabled => "online_disabled",
            Self::OnlineAuth => "online_auth",
            Self::OnlineOffline => "online_offline",
            Self::OnlineRateLimited => "online_rate_limited",
            Self::OnlineRestricted => "online_restricted",
            Self::OnlineUnsupported => "online_unsupported",
            Self::OnlineStorage => "online_storage",
            Self::OnlineInternal => "online_internal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn exit_code(&self) -> i32 {
        self.code.exit_code()
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for RpcError {}

// ---------------------------------------------------------------------------
// Status / snapshots exposed over RPC
// ---------------------------------------------------------------------------

/// Playback state of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackState {
    Stopped,
    Paused,
    Playing,
}

impl PlaybackState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Paused => "paused",
            Self::Playing => "playing",
        }
    }
}

impl fmt::Display for PlaybackState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Track summary used by status, queue list and session lists.
/// Field names match the status --json example in docs/ymp.md section 3.2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
}

impl TrackInfo {
    pub fn from_track(track: &Track, duration_ms: u64) -> Self {
        Self {
            path: track.path.to_string_lossy().into_owned(),
            title: track.display_title(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            duration_ms,
        }
    }
}

/// One track in the browsing-library snapshot (UI browse/group/cover use).
/// Field order is stable JSON: path, title, artist, album_artist, album,
/// disc_no, track_no, year, duration_ms, cover_ref, error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryTrack {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub disc_no: Option<u32>,
    pub track_no: Option<u32>,
    pub year: Option<u32>,
    pub duration_ms: u64,
    pub cover_ref: CoverRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LibraryTrack {
    pub fn from_track(track: &Track) -> Self {
        Self {
            path: track.path.to_string_lossy().into_owned(),
            title: track.display_title(),
            artist: track.artist.clone(),
            album_artist: track.album_artist.clone(),
            album: track.album.clone(),
            disc_no: track.disc_no,
            track_no: track.track_no,
            year: track.year,
            duration_ms: track.duration_ms,
            cover_ref: track.cover_ref.clone(),
            error: track.error.clone(),
        }
    }
}

/// Complete browsing-library snapshot returned by the `library` command.
/// Read-only: asking for it never touches the playback queue or rescans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryView {
    pub session: String,
    pub roots: Vec<String>,
    pub tracks: Vec<LibraryTrack>,
    /// True while a background scan is still running.
    pub scanning: bool,
    /// Number of files flagged with errors by the last completed scan.
    pub errors: usize,
}

/// Lightweight payload of the `library_updated` event. Clients re-fetch the
/// full snapshot with `RpcCommand::Library` after receiving it (keeps the
/// broadcast bounded even for very large libraries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryUpdate {
    pub roots: Vec<String>,
    pub track_count: usize,
    pub errors: usize,
    pub scanning: bool,
}

/// Complete session status. Fields and their order match the status --json
/// example in docs/ymp.md section 3.2, extended with the engine buffering
/// flag used by the UI:
/// session, state, track, position_ms, volume, muted, order, repeat,
/// queue_len, queue_pos, shuffle, ui_clients, pid, buffering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub session: String,
    pub state: PlaybackState,
    pub track: Option<TrackInfo>,
    pub position_ms: u64,
    pub volume: u8,
    pub muted: bool,
    pub order: PlaybackOrder,
    pub repeat: Repeat,
    pub queue_len: usize,
    pub queue_pos: Option<usize>,
    pub shuffle: bool,
    pub ui_clients: usize,
    pub pid: u32,
    /// True while the audio engine reports an underrun / buffering state.
    pub buffering: bool,
}

/// One row of the playback queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub index: usize,
    pub current: bool,
    pub track: TrackInfo,
}

/// Snapshot returned by queue list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    pub session: String,
    pub queue_len: usize,
    pub queue_pos: Option<usize>,
    pub order: PlaybackOrder,
    pub repeat: Repeat,
    pub shuffle: bool,
    pub items: Vec<QueueEntry>,
}

/// One running session as reported by sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub name: String,
    pub pid: u32,
    pub state: PlaybackState,
    pub now: Option<String>,
    pub position_ms: u64,
    pub queue_len: usize,
    pub ui_clients: usize,
}

impl SessionInfo {
    pub fn from_status(name: &str, status: &StatusSnapshot) -> Self {
        Self {
            name: name.to_string(),
            pid: status.pid,
            state: status.state,
            now: status.track.as_ref().map(|t| t.path.clone()),
            position_ms: status.position_ms,
            queue_len: status.queue_len,
            ui_clients: status.ui_clients,
        }
    }
}

/// Summary of one playlist file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistInfo {
    pub name: String,
    pub entries: usize,
}

/// One entry of a playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub exists: bool,
}

/// Playlist show result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistDetail {
    pub name: String,
    pub path: String,
    pub entries: Vec<PlaylistEntry>,
    pub missing: usize,
}

// ---------------------------------------------------------------------------
// Command arguments
// ---------------------------------------------------------------------------

/// Seek target for the seek command (CLI: seek +5 | -5 | mm:ss).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SeekSpec {
    Absolute { ms: u64 },
    Relative { delta_ms: i64 },
}

impl SeekSpec {
    pub fn absolute(ms: u64) -> Self {
        Self::Absolute { ms }
    }

    pub fn relative(delta_ms: i64) -> Self {
        Self::Relative { delta_ms }
    }

    /// Parse the CLI grammar: +SECONDS, -SECONDS, mm:ss, h:mm:ss or a bare
    /// unsigned number of seconds.
    pub fn parse(text: &str) -> Result<Self, String> {
        let s = text.trim();
        if s.is_empty() {
            return Err("seek expects +SECONDS, -SECONDS or mm:ss".to_string());
        }
        let bytes = s.as_bytes();
        if bytes[0] == b'+' || bytes[0] == b'-' {
            let num = &s[1..];
            if num.is_empty() || num.contains(':') {
                return Err(format!(
                    "invalid seek target {text:?}: use +SECONDS, -SECONDS or mm:ss"
                ));
            }
            let value: f64 = num
                .parse()
                .map_err(|_| format!("invalid seek target {text:?}: expected a number of seconds"))?;
            if !value.is_finite() || value > 365.0 * 86_400.0 {
                return Err(format!("invalid seek target {text:?}: out of range"));
            }
            let ms = (value * 1000.0).round() as i64;
            let delta_ms = if bytes[0] == b'-' { -ms } else { ms };
            return Ok(Self::Relative { delta_ms });
        }
        if s.contains(':') {
            let parts: Vec<&str> = s.split(':').collect();
            let (hours, minutes, seconds_text) = match parts.as_slice() {
                [m, sec] => (0i64, parse_uint(m, text)? as i64, *sec),
                [h, m, sec] => (
                    parse_uint(h, text)? as i64,
                    parse_uint(m, text)? as i64,
                    *sec,
                ),
                _ => {
                    return Err(format!(
                        "invalid seek target {text:?}: expected mm:ss or h:mm:ss"
                    ))
                }
            };
            if hours < 0 || !(0..60).contains(&minutes) {
                return Err(format!(
                    "invalid seek target {text:?}: minutes must be 0..59"
                ));
            }
            let seconds: f64 = seconds_text
                .parse()
                .map_err(|_| format!("invalid seek target {text:?}: bad seconds"))?;
            if !seconds.is_finite() || !(0.0..60.0).contains(&seconds) {
                return Err(format!(
                    "invalid seek target {text:?}: seconds must be 0..59"
                ));
            }
            let ms = hours as u64 * 3_600_000
                + minutes as u64 * 60_000
                + (seconds * 1000.0).round() as u64;
            return Ok(Self::Absolute { ms });
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            let secs = parse_uint(s, text)?;
            return Ok(Self::Absolute {
                ms: secs.saturating_mul(1000),
            });
        }
        Err(format!(
            "invalid seek target {text:?}: use +SECONDS, -SECONDS or mm:ss"
        ))
    }
}

fn parse_uint(text: &str, whole: &str) -> Result<u64, String> {
    text.parse::<u64>()
        .map_err(|_| format!("invalid seek target {whole:?}: expected a non-negative integer"))
}

/// Volume argument for the volume command (CLI: volume 0-100 | +5 | -5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VolumeSpec {
    Set { value: u8 },
    Adjust { delta: i16 },
}

impl VolumeSpec {
    pub fn set(value: u8) -> Self {
        Self::Set { value }
    }

    pub fn adjust(delta: i16) -> Self {
        Self::Adjust { delta }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let s = text.trim();
        if s.is_empty() {
            return Err("volume expects 0-100, +N or -N".to_string());
        }
        if s.starts_with('+') || s.starts_with('-') {
            let delta: i32 = s
                .parse()
                .map_err(|_| format!("invalid volume {text:?}: expected +N or -N"))?;
            if !(-100..=100).contains(&delta) {
                return Err(format!(
                    "invalid volume {text:?}: delta must be within -100..=100"
                ));
            }
            Ok(Self::Adjust { delta: delta as i16 })
        } else {
            let value: u32 = s
                .parse()
                .map_err(|_| format!("invalid volume {text:?}: expected 0-100, +N or -N"))?;
            if value > 100 {
                return Err(format!(
                    "invalid volume {text:?}: value must be within 0..=100"
                ));
            }
            Ok(Self::Set { value: value as u8 })
        }
    }
}

/// Mute argument: toggle (no argument), on, or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuteSpec {
    #[default]
    Toggle,
    On,
    Off,
}

impl MuteSpec {
    pub fn parse(text: Option<&str>) -> Result<Self, String> {
        match text.map(str::trim) {
            None | Some("") => Ok(Self::Toggle),
            Some("on") => Ok(Self::On),
            Some("off") => Ok(Self::Off),
            Some(other) => Err(format!("invalid mute state {other:?}: allowed on | off")),
        }
    }

    pub fn desired(self, current: bool) -> bool {
        match self {
            Self::Toggle => !current,
            Self::On => true,
            Self::Off => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Online provider wire DTOs (protocol v2)
// ---------------------------------------------------------------------------
//
// These types are the stable JSON contract for the NetEase online provider.
// They intentionally mirror `src/online`'s public model without exposing
// internal handles, worker events or signed media URLs:
// - `OnlineAudioDto` never carries the signed CDN URL (only its metadata);
// - secrets (passwords/captchas/cookies/QR keys/phone numbers) use
//   `SecretString` whose Debug prints `<redacted>` and whose JSON form is a
//   plain string;
// - QR start results redact key/url in Debug.

/// String wrapper that never prints its contents through `Debug`.
/// Serializes transparently as a JSON string; logs must never print it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct SecretString(pub String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Access the secret for handing it to the online worker. Never log.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Quality tiers accepted by the online provider (wire mirror of
/// `online::Quality`). Serialized lowercase: standard | higher | exhigh |
/// lossless | hires | jyeffect | vivid | sky | dolby | jymaster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnlineQuality {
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

impl OnlineQuality {
    pub const ALL: [OnlineQuality; 10] = [
        OnlineQuality::Standard,
        OnlineQuality::Higher,
        OnlineQuality::Exhigh,
        OnlineQuality::Lossless,
        OnlineQuality::Hires,
        OnlineQuality::Jyeffect,
        OnlineQuality::Vivid,
        OnlineQuality::Sky,
        OnlineQuality::Dolby,
        OnlineQuality::Jymaster,
    ];

    pub const BASIC: [OnlineQuality; 5] = [
        OnlineQuality::Standard,
        OnlineQuality::Higher,
        OnlineQuality::Exhigh,
        OnlineQuality::Lossless,
        OnlineQuality::Hires,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            OnlineQuality::Standard => "standard",
            OnlineQuality::Higher => "higher",
            OnlineQuality::Exhigh => "exhigh",
            OnlineQuality::Lossless => "lossless",
            OnlineQuality::Hires => "hires",
            OnlineQuality::Jyeffect => "jyeffect",
            OnlineQuality::Vivid => "vivid",
            OnlineQuality::Sky => "sky",
            OnlineQuality::Dolby => "dolby",
            OnlineQuality::Jymaster => "jymaster",
        }
    }

    pub fn parse_from_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" => Some(OnlineQuality::Standard),
            "higher" => Some(OnlineQuality::Higher),
            "exhigh" => Some(OnlineQuality::Exhigh),
            "lossless" => Some(OnlineQuality::Lossless),
            "hires" => Some(OnlineQuality::Hires),
            "jyeffect" => Some(OnlineQuality::Jyeffect),
            "vivid" => Some(OnlineQuality::Vivid),
            "sky" => Some(OnlineQuality::Sky),
            "dolby" => Some(OnlineQuality::Dolby),
            "jymaster" => Some(OnlineQuality::Jymaster),
            _ => None,
        }
    }
}

impl fmt::Display for OnlineQuality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Search scope for `online_search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineSearchKind {
    Song,
    Album,
    Artist,
    Playlist,
}

/// Ordering for `online_artist_songs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineArtistOrder {
    #[default]
    Hot,
    Time,
}

/// How `online_play` merges the supplied tracks into the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineQueueAction {
    /// Replace the queue with the tracks and select/load `index` (default 0).
    Replace,
    /// Insert right after the current track (or start the first inserted track
    /// when nothing is current and `autoplay` is true).
    Next,
    /// Append to the tail (starts the first appended track only when nothing
    /// is current and `autoplay` is true).
    Append,
}

/// Transfer kind carried by `online_progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineTransferKind {
    CacheAudio,
    DownloadAudio,
    Cover,
}

/// Transfer stage carried by `online_progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineTransferStage {
    Resolving,
    Downloading,
    Finalizing,
    Done,
}

/// QR login polling state (800/801/802/803 mapped).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", content = "code", rename_all = "snake_case")]
pub enum OnlineQrPollState {
    Expired,
    WaitingScan,
    WaitingConfirm,
    Authorized,
    Unknown(i64),
}

/// VIP membership hint (display only; permissions always follow the API).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineVipHint {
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
    #[serde(default)]
    pub active_hint: bool,
}

/// Non-sensitive account summary shown in the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAccountInfo {
    #[serde(default)]
    pub uid: Option<i64>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub vip: Option<OnlineVipHint>,
}

/// Login/session state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OnlineAuthState {
    LoggedOut,
    LoggedIn { account: OnlineAccountInfo },
    Expired { account: OnlineAccountInfo },
}

impl Default for OnlineAuthState {
    fn default() -> Self {
        Self::LoggedOut
    }
}

/// Provider enablement plus auth state.
///
/// Semantics when `enabled == false` but a credential file exists: `state`
/// still reports the stored credentials (`LoggedIn { .. }`) because the auth
/// file is readable locally, while `enabled` is the effective gate — false
/// means no worker/network request is started until the user re-enables
/// online (or explicitly logs in). UI should present this as "signed in,
/// online disabled", not as signed out. In that state
/// `OnlineStatusDto::worker_started` stays false and `requests_sent` stays 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAuthSnapshotDto {
    pub enabled: bool,
    pub state: OnlineAuthState,
}

/// Provider/account/cache status returned by `online_status` and the config
/// write-back commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineStatusDto {
    /// Effective `providers.netease.enabled` flag.
    pub enabled: bool,
    /// True once the lazy online worker thread has actually been started.
    pub worker_started: bool,
    /// Latest known auth snapshot (from the worker or the credential file).
    /// When `enabled == false` but a credential file exists, `auth.state` can
    /// still be `LoggedIn`; see [`OnlineAuthSnapshotDto`]: `enabled` is the
    /// effective gate, so the UI should show "signed in, online disabled".
    pub auth: OnlineAuthSnapshotDto,
    /// Effective requested quality tier.
    pub quality: OnlineQuality,
    /// Whether the next remote track is prefetched during playback.
    pub prefetch_next: bool,
    pub cache_directory: String,
    pub cache_max_mb: u64,
    pub cache_max_age_days: u64,
    pub clean_on_startup: bool,
    pub download_directory: String,
    /// `original` or `aac` (AAC is a P1 placeholder in W4).
    pub download_transcode: String,
    pub add_to_library: bool,
    /// Current size of the provider cache directory in bytes.
    pub cache_usage_bytes: u64,
    /// Number of online worker commands issued by this daemon session.
    /// Stays 0 while the provider is disabled (observable lazy-start hook).
    pub requests_sent: u64,
}

/// Boolean QR module matrix (row-major, no quiet zone).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineQrMatrixDto {
    pub width: usize,
    pub height: usize,
    pub modules: Vec<bool>,
}

/// `online_login_qr_start` result. `key` and `url` are sensitive login
/// material and are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineLoginQrStartDto {
    pub key: String,
    pub url: String,
    pub matrix: OnlineQrMatrixDto,
}

impl fmt::Debug for OnlineLoginQrStartDto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnlineLoginQrStartDto")
            .field("key", &"<redacted>")
            .field("url", &"<redacted>")
            .field("matrix", &self.matrix)
            .finish()
    }
}

/// `online_login_qr_poll` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineLoginQrPollDto {
    pub state: OnlineQrPollState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<OnlineAuthSnapshotDto>,
}

/// Artist reference embedded in tracks/albums.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineArtistDto {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// Album reference embedded in a track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAlbumRefDto {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub cover_url: Option<String>,
}

/// Remote track DTO used by catalog results and `online_play`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineTrackDto {
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<OnlineArtistDto>,
    #[serde(default)]
    pub album: Option<OnlineAlbumRefDto>,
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
    #[serde(default)]
    pub fee: Option<i64>,
    #[serde(default)]
    pub alias: Vec<String>,
    #[serde(default)]
    pub publish_time_ms: Option<i64>,
}

/// Playlist summary DTO.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlinePlaylistDto {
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

/// Playlist detail with inline tracks and complete track id list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlinePlaylistDetailDto {
    pub playlist: OnlinePlaylistDto,
    #[serde(default)]
    pub tracks: Vec<OnlineTrackDto>,
    #[serde(default)]
    pub track_ids: Vec<i64>,
}

/// Album summary DTO.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAlbumSummaryDto {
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

/// Album detail with songs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAlbumDto {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub artists: Vec<OnlineArtistDto>,
    #[serde(default)]
    pub publish_time_ms: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub track_count: u32,
    #[serde(default)]
    pub songs: Vec<OnlineTrackDto>,
}

/// Artist summary DTO (search results).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineArtistSummaryDto {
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
pub struct OnlineArtistDetailDto {
    pub artist: OnlineArtistDto,
    #[serde(default)]
    pub alias: Vec<String>,
    #[serde(default)]
    pub brief_desc: Option<String>,
    #[serde(default)]
    pub album_count: Option<u32>,
    #[serde(default)]
    pub song_count: Option<u64>,
    #[serde(default)]
    pub hot_songs: Vec<OnlineTrackDto>,
}

/// Generic paginated result (wire mirror of `online::Page<T>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlinePage<T> {
    #[serde(default)]
    pub items: Vec<T>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
    #[serde(default)]
    pub has_more: bool,
}

/// `online_search` result; `kind` matches the requested scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OnlineSearchResultDto {
    Songs(OnlinePage<OnlineTrackDto>),
    Albums(OnlinePage<OnlineAlbumSummaryDto>),
    Artists(OnlinePage<OnlineArtistSummaryDto>),
    Playlists(OnlinePage<OnlinePlaylistDto>),
}

/// Resolved audio metadata for `online_resolve_audio`. The signed CDN URL is
/// intentionally not transmitted over RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineAudioDto {
    pub track_id: i64,
    pub file_type: String,
    pub level: String,
    #[serde(default)]
    pub actual_quality: Option<OnlineQuality>,
    pub requested: OnlineQuality,
    pub br: u64,
    pub size: u64,
    pub trial: bool,
    pub downgraded: bool,
    /// `play_v1` or `legacy`.
    pub endpoint: String,
}

/// Result of `online_cache_audio` (downloaded or cache hit).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineCachedAudioDto {
    pub track_id: i64,
    pub requested: OnlineQuality,
    pub level: String,
    #[serde(default)]
    pub actual_quality: Option<OnlineQuality>,
    pub file_type: String,
    /// Local cache file path.
    pub path: String,
    pub size: u64,
    pub br: u64,
    pub cache_hit: bool,
    pub downgraded: bool,
    pub trial: bool,
}

/// Result of `online_download_audio`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineDownloadDto {
    pub track_id: i64,
    pub path: String,
    pub file_type: String,
    pub requested: OnlineQuality,
    pub level: String,
    #[serde(default)]
    pub actual_quality: Option<OnlineQuality>,
    pub br: u64,
    pub size: u64,
    pub downgraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyric_path: Option<String>,
}

/// Raw online lyrics for W2's `parse_online_lyrics`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineLyricsDto {
    pub track_id: i64,
    #[serde(default)]
    pub lrc: Option<String>,
    #[serde(default)]
    pub yrc: Option<String>,
    #[serde(default)]
    pub tlyric: Option<String>,
    #[serde(default)]
    pub ytlrc: Option<String>,
}

/// Result of `online_cover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineCoverDto {
    pub track_id: i64,
    pub path: String,
    pub file_type: String,
    pub size: u64,
    pub cache_hit: bool,
}

/// Result of `online_playlist_cover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlinePlaylistCoverDto {
    pub playlist_id: i64,
    pub path: String,
    pub file_type: String,
    pub size: u64,
    pub cache_hit: bool,
}

/// Result of `online_liked_songs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineLikedSongsDto {
    pub ids: Vec<i64>,
}

/// Result of `online_set_song_like`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineSongLikeDto {
    pub track_id: i64,
    pub liked: bool,
}

/// Cache/download sweep report (`online_cleanup_cache`, `online_clear_cache`,
/// `online_clear_downloads`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineCacheReportDto {
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub remaining_bytes: u64,
    pub skipped_active_files: usize,
    pub skipped_active_bytes: u64,
}

/// Result of `online_play`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineQueueResult {
    pub action: OnlineQueueAction,
    pub added: usize,
    pub queue_len: usize,
    #[serde(default)]
    pub queue_pos: Option<usize>,
    pub started: bool,
    #[serde(default)]
    pub current: Option<TrackInfo>,
}

/// Throttled online transfer progress event (`online_progress`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineProgressEvent {
    /// Worker request id that produced this progress.
    pub request_id: u64,
    /// Originating RPC id when the transfer was triggered by a client RPC.
    #[serde(default)]
    pub rpc_id: Option<u64>,
    pub track_id: i64,
    pub kind: OnlineTransferKind,
    pub stage: OnlineTransferStage,
    pub bytes_done: u64,
    #[serde(default)]
    pub bytes_total: Option<u64>,
    /// True while the transfer is still running and can be cancelled.
    pub cancellable: bool,
}

/// Structured online notice/error event (`online_notice`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineNoticeEvent {
    pub kind: NoticeKind,
    /// Machine-readable provider code (`vip_required`, `copyright_restricted`,
    /// `login_required`, `region_restricted`, `offline`, `timeout`,
    /// `rate_limited`, `unsupported_format`, `not_enabled`, `(empty_url...)`
    /// mapped, `storage`, `playback_error`, `config_write_failed`, ...).
    pub code: String,
    /// Human-readable, sanitized message (never contains credentials or
    /// signed URLs).
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
    pub retryable: bool,
    pub needs_login: bool,
}

/// queue sub-commands (CLI: queue list|add|next|remove|move|clear).
/// Play { index } is the UI jump-to-queue-entry command (queue view Enter).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum QueueAction {
    List,
    Add { paths: Vec<String> },
    Next { paths: Vec<String> },
    Remove { index: usize },
    Move { from: usize, to: usize },
    Clear,
    Play { index: usize },
}

/// playlist sub-commands (CLI: playlist list|show|save|play|remove).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PlaylistAction {
    List,
    Show { name: String },
    Save {
        name: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        from_library: bool,
    },
    Play { name: String },
    Remove { name: String },
}

/// Runtime equalizer snapshot exchanged by `set_equalizer`.
///
/// Mirrors `crate::config::EqualizerSettings`; the preset travels as its
/// config name so the wire payload is self-describing. The daemon validates
/// every value and never writes `config.toml` (the settings UI persists it).
///
/// Not `Eq`: the gains are f32 values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqualizerDto {
    pub enabled: bool,
    /// `"flat" | "pop" | "rock" | "jazz" | "classical" | "bass" | "treble" | "vocal" | "custom"`
    #[serde(default = "default_eq_preset")]
    pub preset: String,
    /// Preamp gain in dB (-12.0..=12.0).
    pub preamp_db: f32,
    /// 10 bands in `EQ_BANDS_HZ` order (31..16000 Hz), dB (-12.0..=12.0).
    pub bands_db: [f32; 10],
}

impl Default for EqualizerDto {
    fn default() -> Self {
        Self::from_settings(&EqualizerSettings::default())
    }
}

impl EqualizerDto {
    /// Build the wire DTO from runtime equalizer settings.
    pub fn from_settings(eq: &EqualizerSettings) -> Self {
        Self {
            enabled: eq.enabled,
            preset: eq.preset.as_str().to_string(),
            preamp_db: eq.preamp_db,
            bands_db: eq.bands_db,
        }
    }

    /// Validate and convert into runtime equalizer settings.
    ///
    /// Rejects unknown preset names, non-finite gains (NaN/Inf) and gains
    /// outside `EQ_GAIN_MIN_DB..=EQ_GAIN_MAX_DB`. A preset that does not
    /// match the bands is accepted as sent (the caller owns the full state).
    pub fn to_settings(&self) -> Result<EqualizerSettings, String> {
        let preset = EqualizerPreset::parse(&self.preset).ok_or_else(|| {
            format!(
                "unknown equalizer preset {:?} (allowed: {})",
                self.preset,
                EqualizerPreset::allowed()
            )
        })?;
        validate_eq_gain("preamp_db", self.preamp_db)?;
        for (band, &gain) in self.bands_db.iter().enumerate() {
            validate_eq_gain(&format!("bands_db[{band}]"), gain)?;
        }
        Ok(EqualizerSettings {
            enabled: self.enabled,
            preset,
            preamp_db: self.preamp_db,
            bands_db: self.bands_db,
        })
    }
}

impl From<&EqualizerSettings> for EqualizerDto {
    fn from(eq: &EqualizerSettings) -> Self {
        Self::from_settings(eq)
    }
}

fn validate_eq_gain(field: &str, value: f32) -> Result<(), String> {
    if !value.is_finite() {
        return Err(format!("{field} must be a finite number"));
    }
    if !(EQ_GAIN_MIN_DB..=EQ_GAIN_MAX_DB).contains(&value) {
        return Err(format!(
            "{field} must be within {EQ_GAIN_MIN_DB}..={EQ_GAIN_MAX_DB} dB"
        ));
    }
    Ok(())
}

/// Commands accepted by the session actor.
///
/// Not `Eq`: `SetEqualizer` carries f32 gains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum RpcCommand {
    Status {
        #[serde(default)]
        json: bool,
    },
    /// play [PATH...]: with paths, replace the queue and (by default) play
    /// the first resolved track; without paths, resume or start the current
    /// queue entry.
    Play {
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default = "default_true")]
        autoplay: bool,
    },
    Pause,
    Toggle,
    Stop,
    Next,
    Prev,
    Seek {
        target: SeekSpec,
    },
    Volume {
        value: VolumeSpec,
    },
    Mute {
        #[serde(default)]
        state: MuteSpec,
    },
    /// Apply an equalizer snapshot at runtime (local fast command; never
    /// writes config.toml — the caller persists through the config writers).
    SetEqualizer {
        equalizer: EqualizerDto,
    },
    Mode {
        preset: Preset,
    },
    Repeat {
        repeat: Repeat,
    },
    Queue {
        #[serde(flatten)]
        action: QueueAction,
    },
    Playlist {
        #[serde(flatten)]
        action: PlaylistAction,
    },
    /// Update the browsing library roots (CLI: ymp PATH... attached to a
    /// running session; does not interrupt playback or the queue).
    SetLibraryRoots {
        paths: Vec<String>,
    },
    /// Fetch the current browsing-library snapshot. Read-only: never
    /// changes playback/queue and never triggers a rescan.
    Library,
    // ---- Online provider (protocol v2) ---------------------------------
    /// Provider/account/cache status. Read-only: never starts the worker or
    /// touches the network.
    OnlineStatus,
    /// Latest known auth snapshot without network access or worker start.
    OnlineAuthState,
    /// Enable/disable online operations; persists `providers.netease.enabled`
    /// (a write-back failure still applies in memory and emits a notice).
    OnlineSetEnabled { enabled: bool },
    /// Change the requested quality tier; persists
    /// `providers.netease.quality` (write-back failure keeps memory state).
    OnlineSetQuality { quality: OnlineQuality },
    /// Update runtime online preferences in the daemon without writing
    /// config.toml (the caller persists through the config writers). Only
    /// `Some` fields are applied; returns the updated `OnlineStatusDto`.
    /// - `prefetch_next`: `playback.prefetch_next` (takes effect immediately)
    /// - `cache_max_mb`: `providers.netease.cache.max_size_mb` (64..=65536)
    /// - `cache_max_age_days`: `providers.netease.cache.max_age_days` (1..=3650)
    /// - `clean_on_startup`: `providers.netease.cache.clean_on_startup`
    /// - `add_to_library`: `providers.netease.download.add_to_library`
    ///
    /// A running online worker receives `SetSettings`; a stopped worker is
    /// never started and no network access happens.
    OnlineSetPrefs {
        #[serde(default)]
        prefetch_next: Option<bool>,
        #[serde(default)]
        cache_max_mb: Option<u32>,
        #[serde(default)]
        cache_max_age_days: Option<u32>,
        #[serde(default)]
        clean_on_startup: Option<bool>,
        #[serde(default)]
        add_to_library: Option<bool>,
    },
    /// Validate the stored session and refresh account/VIP hints (network).
    OnlineRefreshAccount,
    /// Sign out, delete credentials, set enabled=false and stop the lazily
    /// started worker (local-only when no worker is running).
    OnlineLogout,
    /// QR login: request key + URL + renderable matrix.
    OnlineLoginQrStart,
    /// QR login: poll one state (800/801/802/803).
    OnlineLoginQrPoll { key: SecretString },
    /// QR login: forget one pending session (`None` / omitted = forget all).
    OnlineLoginQrCancel {
        #[serde(default)]
        key: Option<SecretString>,
    },
    /// Email + password login.
    OnlineLoginEmail {
        email: String,
        password: SecretString,
    },
    /// Phone login: send the SMS captcha.
    OnlineLoginPhoneSendCode {
        phone: SecretString,
        #[serde(default)]
        country_code: String,
    },
    /// Phone login: submit phone + SMS captcha.
    OnlineLoginPhoneSubmit {
        phone: SecretString,
        captcha: SecretString,
        #[serde(default)]
        country_code: String,
    },
    /// Cookie import login (validated before saving).
    OnlineLoginCookie { cookie: SecretString },
    /// Search songs/albums/artists/playlists.
    OnlineSearch {
        query: String,
        kind: OnlineSearchKind,
        #[serde(default = "default_online_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
    },
    /// Current user's (or `uid`'s) created + subscribed playlists.
    OnlineUserPlaylists {
        #[serde(default)]
        uid: Option<i64>,
        #[serde(default = "default_online_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
    },
    /// Recommended playlists (`personalized`; works anonymous or signed in).
    OnlineRecommendPlaylists {
        #[serde(default = "default_online_limit")]
        limit: u32,
    },
    /// Daily recommended songs (requires login; `refresh` is accepted for
    /// forward compatibility and currently ignored).
    OnlineDailySongs {
        #[serde(default)]
        refresh: bool,
    },
    /// Personal FM tracks (requires login).
    OnlinePersonalFm,
    /// Current user's liked song ids (requires login).
    OnlineLikedSongs,
    /// Like/unlike one song for the current user (requires login).
    OnlineSetSongLike {
        track_id: i64,
        like: bool,
    },
    /// Playlist detail (summary + inline tracks + full track id list).
    OnlinePlaylistDetail { playlist_id: i64 },
    /// One page of playlist tracks.
    OnlinePlaylistTracks {
        playlist_id: i64,
        #[serde(default = "default_online_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
    },
    /// Album detail with songs.
    OnlineAlbum { album_id: i64 },
    /// Artist detail with hot songs.
    OnlineArtist { artist_id: i64 },
    /// Artist songs page.
    OnlineArtistSongs {
        artist_id: i64,
        #[serde(default = "default_online_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
        #[serde(default)]
        order: OnlineArtistOrder,
    },
    /// Artist albums page.
    OnlineArtistAlbums {
        artist_id: i64,
        #[serde(default = "default_online_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
    },
    /// Add remote tracks to the queue and optionally start playback.
    /// With `action = replace` the queue is replaced and `index` (default 0)
    /// is selected; with `next`/`append` the current track is kept and the
    /// inserted tracks start only when nothing was current and `autoplay`.
    OnlinePlay {
        action: OnlineQueueAction,
        tracks: Vec<OnlineTrackDto>,
        #[serde(default)]
        index: Option<usize>,
        #[serde(default = "default_true")]
        autoplay: bool,
    },
    /// Resolve audio metadata. The signed CDN URL is never sent over RPC.
    OnlineResolveAudio {
        track_id: i64,
        #[serde(default)]
        quality: Option<OnlineQuality>,
    },
    /// Resolve + cache the full audio file; returns the local cache path.
    /// A matching cached file is answered locally without starting the worker.
    OnlineCacheAudio {
        track_id: i64,
        #[serde(default)]
        quality: Option<OnlineQuality>,
        #[serde(default)]
        track: Option<OnlineTrackDto>,
    },
    /// Download a non-encrypted stream into `downloads/netease/...`.
    OnlineDownloadAudio {
        track: OnlineTrackDto,
        #[serde(default)]
        quality: Option<OnlineQuality>,
        #[serde(default = "default_true")]
        include_cover: bool,
        #[serde(default = "default_true")]
        include_lyrics: bool,
    },
    /// Fetch raw online lyrics (`lrc/yrc/tlyric/ytlrc`); a cached lyric file
    /// is returned without starting the worker when `refresh` is false.
    OnlineLyrics {
        track_id: i64,
        #[serde(default)]
        refresh: bool,
    },
    /// Fetch/cache the cover image; a cached cover is returned without
    /// starting the worker when `refresh` is false.
    OnlineCover {
        track_id: i64,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        refresh: bool,
    },
    /// Fetch/cache a playlist cover image; a cached cover is returned without
    /// starting the worker when `refresh` is false.
    OnlinePlaylistCover {
        playlist_id: i64,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        refresh: bool,
    },
    /// Evict cache entries by age/size and remove orphan `.part` files.
    OnlineCleanupCache,
    /// Clear `cache/netease` (never touches downloads or active tracks).
    OnlineClearCache,
    /// Clear `downloads/netease`. Requires explicit `confirm = true` from the
    /// calling UI; the RPC executes the sweep without touching the library.
    OnlineClearDownloads {
        #[serde(default)]
        confirm: bool,
    },
    Sessions {
        #[serde(default)]
        json: bool,
    },
    Quit {
        #[serde(default)]
        all: bool,
    },
}

impl RpcCommand {
    /// Convenience constructor for status --json.
    pub fn status() -> Self {
        Self::Status { json: true }
    }

    /// Convenience constructor for play.
    pub fn play(paths: Vec<String>) -> Self {
        Self::Play {
            paths,
            autoplay: true,
        }
    }
}

/// Client -> server request envelope.
///
/// Not `Eq`: commands may carry f32 equalizer gains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRequest {
    #[serde(default = "default_protocol_version")]
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(flatten)]
    pub command: RpcCommand,
}

impl SessionRequest {
    pub fn new(id: Option<u64>, command: RpcCommand) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            command,
        }
    }
}

/// Typed result payload of a successful response.
///
/// Not `Eq`: `Equalizer` mirrors `EqualizerDto` (f32 gains).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcResult {
    Status(StatusSnapshot),
    Queue(QueueSnapshot),
    PlaylistList { playlists: Vec<PlaylistInfo> },
    PlaylistShow(PlaylistDetail),
    Library(LibraryView),
    /// Validated equalizer snapshot echoed back by `set_equalizer`.
    Equalizer(EqualizerDto),
    Sessions { sessions: Vec<SessionInfo> },
    Ack {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    OnlineStatus(OnlineStatusDto),
    OnlineAuth(OnlineAuthSnapshotDto),
    OnlineLoginQrStart(OnlineLoginQrStartDto),
    OnlineLoginQrPoll(OnlineLoginQrPollDto),
    OnlineSearch(OnlineSearchResultDto),
    OnlineUserPlaylists(OnlinePage<OnlinePlaylistDto>),
    OnlineRecommendPlaylists(OnlinePage<OnlinePlaylistDto>),
    OnlineDailySongs(OnlinePage<OnlineTrackDto>),
    OnlinePersonalFm(OnlinePage<OnlineTrackDto>),
    OnlineLikedSongs(OnlineLikedSongsDto),
    OnlineSongLike(OnlineSongLikeDto),
    OnlinePlaylistDetail(OnlinePlaylistDetailDto),
    OnlinePlaylistTracks(OnlinePage<OnlineTrackDto>),
    OnlineAlbum(OnlineAlbumDto),
    OnlineArtist(OnlineArtistDetailDto),
    OnlineArtistSongs(OnlinePage<OnlineTrackDto>),
    OnlineArtistAlbums(OnlinePage<OnlineAlbumSummaryDto>),
    OnlineAudio(OnlineAudioDto),
    OnlineCachedAudio(OnlineCachedAudioDto),
    OnlineDownload(OnlineDownloadDto),
    OnlineLyrics(OnlineLyricsDto),
    OnlineCover(OnlineCoverDto),
    OnlinePlaylistCover(OnlinePlaylistCoverDto),
    OnlineQueue(OnlineQueueResult),
    OnlineCacheReport(OnlineCacheReportDto),
    OnlineDownloadsCleared(OnlineCacheReportDto),
}

impl RpcResult {
    pub fn ack(message: impl Into<String>) -> Self {
        Self::Ack {
            message: Some(message.into()),
        }
    }

    pub fn ack_silent() -> Self {
        Self::Ack { message: None }
    }
}

/// Server -> client response to one request.
///
/// Not `Eq`: results may carry f32 equalizer gains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionResponse {
    #[serde(default = "default_protocol_version")]
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<RpcResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl SessionResponse {
    pub fn ok(id: Option<u64>, result: RpcResult) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Option<u64>, error: RpcError) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

/// Severity / category of a Notice event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Info,
    Warning,
    Error,
    MissingFiles,
}

/// User-facing notice (toast) pushed to clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub kind: NoticeKind,
    pub message: String,
}

impl Notice {
    pub fn new(kind: NoticeKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    Quit,
    Idle,
    Signal,
    BackgroundOff,
    StopRequested,
    Panic,
}

impl ShutdownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Idle => "idle",
            Self::Signal => "signal",
            Self::BackgroundOff => "background_off",
            Self::StopRequested => "stop_requested",
            Self::Panic => "panic",
        }
    }
}

/// Payload variants of a SessionEvent (tagged by "event").
/// Not Eq: the spectrum payload carries f32 band levels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SessionEventKind {
    /// Full status snapshot after any playback/volume/mode/queue change.
    Status(StatusSnapshot),
    /// Full queue snapshot after queue content/order edits.
    Queue(QueueSnapshot),
    /// Notice / toast (missing files, startup recovery, backend errors).
    Notice(Notice),
    /// Browsing-library changes (scan finished or roots changed). Lightweight:
    /// clients refetch the full snapshot with `RpcCommand::Library`.
    #[serde(rename = "library_updated")]
    Library(LibraryUpdate),
    /// The session is shutting down; sent right before connections close.
    Shutdown {
        #[serde(default)]
        reason: Option<ShutdownReason>,
    },
    /// One spectrum frame for the UI. Only sent to role=ui clients while
    /// at least one UI is attached and playback is playing; bands holds
    /// spectrum_bands levels normalised to 0.0..=1.0, low frequency first.
    Spectrum { bands: Vec<f32> },
    /// Throttled online transfer progress (cache/download/cover).
    #[serde(rename = "online_progress")]
    OnlineProgress(OnlineProgressEvent),
    /// Online auth/enablement changed (login, logout, expiry, config write).
    #[serde(rename = "online_auth_changed")]
    OnlineAuthChanged(OnlineAuthSnapshotDto),
    /// Structured online notice/error for playback and background work.
    #[serde(rename = "online_notice")]
    OnlineNotice(OnlineNoticeEvent),
}

/// Event envelope broadcast by the server to every connected client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEvent {
    #[serde(default = "default_protocol_version")]
    pub v: u32,
    #[serde(flatten)]
    pub kind: SessionEventKind,
}

impl SessionEvent {
    pub fn status(status: StatusSnapshot) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::Status(status),
        }
    }

    pub fn queue(queue: QueueSnapshot) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::Queue(queue),
        }
    }

    pub fn notice(notice: Notice) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::Notice(notice),
        }
    }

    pub fn library(update: LibraryUpdate) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::Library(update),
        }
    }

    pub fn shutdown(reason: ShutdownReason) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::Shutdown { reason: Some(reason) },
        }
    }

    /// One spectrum frame (bands normalised to 0.0..=1.0, low first).
    pub fn spectrum(bands: Vec<f32>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::Spectrum { bands },
        }
    }

    /// Online transfer progress.
    pub fn online_progress(progress: OnlineProgressEvent) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::OnlineProgress(progress),
        }
    }

    /// Online auth/enablement change.
    pub fn online_auth_changed(auth: OnlineAuthSnapshotDto) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::OnlineAuthChanged(auth),
        }
    }

    /// Structured online notice.
    pub fn online_notice(notice: OnlineNoticeEvent) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: SessionEventKind::OnlineNotice(notice),
        }
    }

    pub fn event_name(&self) -> &'static str {
        match &self.kind {
            SessionEventKind::Status(_) => "status",
            SessionEventKind::Queue(_) => "queue",
            SessionEventKind::Notice(_) => "notice",
            SessionEventKind::Library(_) => "library_updated",
            SessionEventKind::Shutdown { .. } => "shutdown",
            SessionEventKind::Spectrum { .. } => "spectrum",
            SessionEventKind::OnlineProgress(_) => "online_progress",
            SessionEventKind::OnlineAuthChanged(_) => "online_auth_changed",
            SessionEventKind::OnlineNotice(_) => "online_notice",
        }
    }
}

/// Wire message sent by a client to the server.
///
/// Not `Eq`: requests may carry f32 equalizer gains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello(ClientHello),
    Request(SessionRequest),
}

/// Wire message sent by the server to a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    HelloOk(ServerHello),
    HelloError(HelloError),
    Response(SessionResponse),
    Event(SessionEvent),
}

impl ServerMessage {
    pub fn hello_ok(hello: ServerHello) -> Self {
        Self::HelloOk(hello)
    }

    pub fn hello_error(
        code: ErrorCode,
        message: impl Into<String>,
        server_version: impl Into<String>,
    ) -> Self {
        Self::HelloError(HelloError {
            v: PROTOCOL_VERSION,
            protocol: PROTOCOL_VERSION,
            app_version: server_version.into(),
            error: RpcError::new(code, message),
        })
    }
}

/// Format milliseconds as mm:ss (or h:mm:ss for long tracks).
pub fn format_mm_ss(ms: u64) -> String {
    let total = ms / 1000;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_serializes_with_type_and_version() {
        let hello = ClientMessage::Hello(ClientHello {
            v: PROTOCOL_VERSION,
            protocol: PROTOCOL_VERSION,
            app_version: "0.0.1".into(),
            role: ClientRole::Ui,
        });
        let json = serde_json::to_string(&hello).unwrap();
        assert_eq!(
            json,
            r#"{"type":"hello","v":2,"protocol":2,"app_version":"0.0.1","role":"ui"}"#
        );
        let back: ClientMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, hello);
    }

    #[test]
    fn request_status_and_events_round_trip() {
        let req = ClientMessage::Request(SessionRequest::new(
            Some(7),
            RpcCommand::Status { json: true },
        ));
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            json,
            r#"{"type":"request","v":2,"id":7,"cmd":"status","json":true}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), req);

        let queue_add = ClientMessage::Request(SessionRequest::new(
            Some(8),
            RpcCommand::Queue {
                action: QueueAction::Add {
                    paths: vec!["/a.flac".into()],
                },
            },
        ));
        let json = serde_json::to_string(&queue_add).unwrap();
        assert!(json.contains(r#""cmd":"queue""#), "{json}");
        assert!(json.contains(r#""action":"add""#), "{json}");
        assert_eq!(
            serde_json::from_str::<ClientMessage>(&json).unwrap(),
            queue_add
        );

        let playlist = ClientMessage::Request(SessionRequest::new(
            Some(9),
            RpcCommand::Playlist {
                action: PlaylistAction::Save {
                    name: "mix".into(),
                    force: false,
                    from_library: true,
                },
            },
        ));
        let json = serde_json::to_string(&playlist).unwrap();
        assert!(json.contains(r#""cmd":"playlist""#), "{json}");
        assert!(json.contains(r#""action":"save""#), "{json}");
        assert_eq!(
            serde_json::from_str::<ClientMessage>(&json).unwrap(),
            playlist
        );
    }

    #[test]
    fn request_commands_round_trip() {
        let commands = vec![
            RpcCommand::Status { json: false },
            RpcCommand::Play {
                paths: vec!["/m/a.flac".into()],
                autoplay: true,
            },
            RpcCommand::Pause,
            RpcCommand::Toggle,
            RpcCommand::Stop,
            RpcCommand::Next,
            RpcCommand::Prev,
            RpcCommand::Seek {
                target: SeekSpec::relative(-5000),
            },
            RpcCommand::Seek {
                target: SeekSpec::absolute(61_000),
            },
            RpcCommand::Volume {
                value: VolumeSpec::set(70),
            },
            RpcCommand::Volume {
                value: VolumeSpec::adjust(-5),
            },
            RpcCommand::Mute {
                state: MuteSpec::Toggle,
            },
            RpcCommand::Mute {
                state: MuteSpec::On,
            },
            RpcCommand::SetEqualizer {
                equalizer: EqualizerDto {
                    enabled: true,
                    preset: "rock".into(),
                    preamp_db: -1.5,
                    bands_db: [3.0, 2.5, 1.5, 0.0, -1.0, -1.0, 0.5, 2.0, 3.0, 3.5],
                },
            },
            RpcCommand::SetEqualizer {
                equalizer: EqualizerDto::default(),
            },
            RpcCommand::Mode {
                preset: Preset::Shuffle,
            },
            RpcCommand::Repeat {
                repeat: Repeat::All,
            },
            RpcCommand::Queue {
                action: QueueAction::List,
            },
            RpcCommand::Queue {
                action: QueueAction::Move { from: 0, to: 2 },
            },
            RpcCommand::Queue {
                action: QueueAction::Play { index: 1 },
            },
            RpcCommand::Playlist {
                action: PlaylistAction::List,
            },
            RpcCommand::Playlist {
                action: PlaylistAction::Play { name: "mix".into() },
            },
            RpcCommand::SetLibraryRoots {
                paths: vec!["/Music".into()],
            },
            RpcCommand::Library,
            RpcCommand::Sessions { json: true },
            RpcCommand::Quit { all: false },
        ];
        for cmd in commands {
            let wire = ClientMessage::Request(SessionRequest::new(Some(1), cmd.clone()));
            let json = serde_json::to_string(&wire).unwrap();
            let back: ClientMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(back, wire, "round trip failed for {json}");
        }
    }

    #[test]
    fn equalizer_dto_round_trips_and_defaults_missing_preset() {
        let dto = EqualizerDto {
            enabled: true,
            preset: "vocal".into(),
            preamp_db: -2.5,
            bands_db: [-1.0, -0.5, 0.0, 1.0, 3.0, 3.5, 2.5, 1.0, 0.0, -1.0],
        };
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "enabled": true,
                "preset": "vocal",
                "preamp_db": -2.5,
                "bands_db": [-1.0, -0.5, 0.0, 1.0, 3.0, 3.5, 2.5, 1.0, 0.0, -1.0]
            })
        );
        let back: EqualizerDto = serde_json::from_value(value).unwrap();
        assert_eq!(back, dto);

        // Missing `preset` defaults to "flat"; missing required fields and
        // wrong band counts are errors.
        let defaulted: EqualizerDto = serde_json::from_str(
            r#"{"enabled":false,"preamp_db":0.0,"bands_db":[0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]}"#,
        )
        .unwrap();
        assert_eq!(defaulted, EqualizerDto::default());
        assert_eq!(defaulted.preset, "flat");
        assert!(serde_json::from_str::<EqualizerDto>(r#"{"enabled":false}"#).is_err());
        assert!(serde_json::from_str::<EqualizerDto>(
            r#"{"enabled":false,"preamp_db":0.0,"bands_db":[0.0,0.0]}"#
        )
        .is_err());

        // Result variant round-trips through the response envelope.
        let resp = ServerMessage::Response(SessionResponse::ok(
            Some(11),
            RpcResult::Equalizer(dto.clone()),
        ));
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"equalizer""#), "{json}");
        assert!(json.contains(r#""ok":true"#), "{json}");
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), resp);

        // Command wire shape: cmd tag + nested equalizer object.
        let wire = ClientMessage::Request(SessionRequest::new(
            Some(12),
            RpcCommand::SetEqualizer {
                equalizer: dto.clone(),
            },
        ));
        let json = serde_json::to_string(&wire).unwrap();
        assert!(json.contains(r#""cmd":"set_equalizer""#), "{json}");
        assert!(json.contains(r#""equalizer":{"#), "{json}");
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), wire);
    }

    #[test]
    fn equalizer_dto_validation_and_settings_conversion() {
        use crate::config::{preset_bands, EqualizerSettings, EQ_GAIN_MAX_DB, EQ_GAIN_MIN_DB};

        // Every preset name parses and survives DTO -> settings -> DTO.
        for &preset in EqualizerPreset::ALL {
            let bands = preset_bands(preset)
                .unwrap_or([1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            let settings = EqualizerSettings {
                enabled: true,
                preset,
                preamp_db: -3.0,
                bands_db: bands,
            };
            let dto = EqualizerDto::from_settings(&settings);
            assert_eq!(dto.preset, preset.as_str());
            assert_eq!(dto.to_settings().unwrap(), settings);
            assert_eq!(EqualizerDto::from(&settings), dto);
        }

        // Range bounds are inclusive on both ends.
        let edge = EqualizerDto {
            enabled: true,
            preset: "custom".into(),
            preamp_db: EQ_GAIN_MAX_DB,
            bands_db: [EQ_GAIN_MIN_DB; 10],
        };
        let settings = edge.to_settings().unwrap();
        assert_eq!(settings.preamp_db, EQ_GAIN_MAX_DB);
        assert_eq!(settings.bands_db, [EQ_GAIN_MIN_DB; 10]);
        assert_eq!(settings.preset, EqualizerPreset::Custom);

        // Unknown/blank preset names are rejected.
        for bad in ["", "Flat", "metal", "flat-ish"] {
            let dto = EqualizerDto {
                preset: bad.into(),
                ..EqualizerDto::default()
            };
            let err = dto.to_settings().unwrap_err();
            assert!(err.contains("preset"), "{bad:?}: {err}");
        }

        // Out-of-range / non-finite preamp is rejected.
        for bad in [12.01f32, -12.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let dto = EqualizerDto {
                preamp_db: bad,
                ..EqualizerDto::default()
            };
            let err = dto.to_settings().unwrap_err();
            assert!(err.contains("preamp_db"), "{bad}: {err}");
        }

        // Out-of-range / non-finite band gains are rejected with the index.
        for bad in [12.01f32, -12.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut bands_db = [0.0f32; 10];
            bands_db[7] = bad;
            let dto = EqualizerDto {
                bands_db,
                ..EqualizerDto::default()
            };
            let err = dto.to_settings().unwrap_err();
            assert!(err.contains("bands_db[7]"), "{bad}: {err}");
        }
    }

    #[test]
    fn response_and_event_round_trip() {
        let resp = ServerMessage::Response(SessionResponse::error(
            Some(4),
            RpcError::new(ErrorCode::InvalidArgument, "bad value"),
        ));
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"response""#), "{json}");
        assert!(json.contains(r#""ok":false"#), "{json}");
        assert!(json.contains(r#""code":"invalid_argument""#), "{json}");
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), resp);

        let status = StatusSnapshot {
            session: "default".into(),
            state: PlaybackState::Playing,
            track: None,
            position_ms: 12345,
            volume: 80,
            muted: false,
            order: PlaybackOrder::Seq,
            repeat: Repeat::Off,
            queue_len: 37,
            queue_pos: Some(2),
            shuffle: false,
            ui_clients: 1,
            pid: 12345,
            buffering: false,
        };
        let ev = ServerMessage::Event(SessionEvent::status(status.clone()));
        let json = serde_json::to_string(&ev).unwrap();
        assert!(json.contains(r#""type":"event""#), "{json}");
        assert!(json.contains(r#""event":"status""#), "{json}");
        assert!(json.contains(r#""session":"default""#), "{json}");
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), ev);

        let notice = ServerMessage::Event(SessionEvent::notice(Notice::new(
            NoticeKind::MissingFiles,
            "removed 2 missing files",
        )));
        let json = serde_json::to_string(&notice).unwrap();
        assert!(json.contains(r#""event":"notice""#), "{json}");
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            notice
        );

        let shutdown = ServerMessage::Event(SessionEvent::shutdown(ShutdownReason::Quit));
        let json = serde_json::to_string(&shutdown).unwrap();
        assert!(json.contains(r#""event":"shutdown""#), "{json}");
        assert!(json.contains(r#""reason":"quit""#), "{json}");
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            shutdown
        );
    }

    #[test]
    fn library_command_result_and_event_json_are_stable() {
        let req = ClientMessage::Request(SessionRequest::new(Some(11), RpcCommand::Library));
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            json,
            r#"{"type":"request","v":2,"id":11,"cmd":"library"}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), req);

        let mut track = Track::new("/Music/a.flac");
        track.title = "A".into();
        track.artist = "X".into();
        track.album_artist = "VA".into();
        track.album = "Alb".into();
        track.disc_no = Some(1);
        track.track_no = Some(2);
        track.year = Some(2024);
        track.duration_ms = 1234;
        track.cover_ref = CoverRef::embedded("/Music/a.flac", 0);
        let view = LibraryView {
            session: "default".into(),
            roots: vec!["/Music".into()],
            tracks: vec![LibraryTrack::from_track(&track)],
            scanning: false,
            errors: 0,
        };
        let resp = ServerMessage::Response(SessionResponse::ok(
            Some(11),
            RpcResult::Library(view.clone()),
        ));
        let json = serde_json::to_string(&resp).unwrap();
        assert_eq!(
            json,
            r#"{"type":"response","v":2,"id":11,"ok":true,"result":{"type":"library","session":"default","roots":["/Music"],"tracks":[{"path":"/Music/a.flac","title":"A","artist":"X","album_artist":"VA","album":"Alb","disc_no":1,"track_no":2,"year":2024,"duration_ms":1234,"cover_ref":{"kind":"embedded","path":"/Music/a.flac","index":0}}],"scanning":false,"errors":0}}"#
        );
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), resp);

        let event = ServerMessage::Event(SessionEvent::library(LibraryUpdate {
            roots: vec!["/Music".into()],
            track_count: 1,
            errors: 0,
            scanning: false,
        }));
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            json,
            r#"{"type":"event","v":2,"event":"library_updated","roots":["/Music"],"track_count":1,"errors":0,"scanning":false}"#
        );
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), event);
        if let ServerMessage::Event(ev) = &event {
            assert_eq!(ev.event_name(), "library_updated");
        }
    }

    #[test]
    fn spectrum_event_json_is_tagged_and_round_trips() {
        let event = ServerMessage::Event(SessionEvent::spectrum(vec![0.0, 0.5, 1.0]));
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            json,
            r#"{"type":"event","v":2,"event":"spectrum","bands":[0.0,0.5,1.0]}"#
        );
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), event);
        if let ServerMessage::Event(ev) = &event {
            assert_eq!(ev.event_name(), "spectrum");
        }
    }

    #[test]
    fn status_snapshot_json_matches_spec_example_fields_and_order() {
        let status = StatusSnapshot {
            session: "default".into(),
            state: PlaybackState::Playing,
            track: Some(TrackInfo {
                path: "/Music/a.flac".into(),
                title: "A".into(),
                artist: "X".into(),
                album: "Y".into(),
                duration_ms: 222000,
            }),
            position_ms: 12345,
            volume: 80,
            muted: false,
            order: PlaybackOrder::Seq,
            repeat: Repeat::Off,
            queue_len: 37,
            queue_pos: Some(2),
            shuffle: false,
            ui_clients: 1,
            pid: 12345,
            buffering: false,
        };
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(
            json,
            r#"{"session":"default","state":"playing","track":{"path":"/Music/a.flac","title":"A","artist":"X","album":"Y","duration_ms":222000},"position_ms":12345,"volume":80,"muted":false,"order":"seq","repeat":"off","queue_len":37,"queue_pos":2,"shuffle":false,"ui_clients":1,"pid":12345,"buffering":false}"#
        );
    }

    #[test]
    fn seek_spec_parses_cli_grammar() {
        assert_eq!(SeekSpec::parse("+5").unwrap(), SeekSpec::relative(5000));
        assert_eq!(SeekSpec::parse("-5").unwrap(), SeekSpec::relative(-5000));
        assert_eq!(SeekSpec::parse("+2.5").unwrap(), SeekSpec::relative(2500));
        assert_eq!(SeekSpec::parse("1:30").unwrap(), SeekSpec::absolute(90_000));
        assert_eq!(SeekSpec::parse("01:02.5").unwrap(), SeekSpec::absolute(62_500));
        assert_eq!(SeekSpec::parse("1:02:03").unwrap(), SeekSpec::absolute(3_723_000));
        assert_eq!(SeekSpec::parse("42").unwrap(), SeekSpec::absolute(42_000));
        for bad in ["", "abc", "1:60", "1:2:3:4", "+", "-", "+1:30", "1:-2"] {
            assert!(SeekSpec::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn volume_and_mute_specs_parse() {
        assert_eq!(VolumeSpec::parse("80").unwrap(), VolumeSpec::set(80));
        assert_eq!(VolumeSpec::parse(" 0 ").unwrap(), VolumeSpec::set(0));
        assert_eq!(VolumeSpec::parse("+5").unwrap(), VolumeSpec::adjust(5));
        assert_eq!(VolumeSpec::parse("-5").unwrap(), VolumeSpec::adjust(-5));
        for bad in ["", "101", "-101", "+101", "abc", "5.5"] {
            assert!(VolumeSpec::parse(bad).is_err(), "{bad:?} should be rejected");
        }
        assert_eq!(MuteSpec::parse(None).unwrap(), MuteSpec::Toggle);
        assert_eq!(MuteSpec::parse(Some("on")).unwrap(), MuteSpec::On);
        assert_eq!(MuteSpec::parse(Some("off")).unwrap(), MuteSpec::Off);
        assert!(MuteSpec::parse(Some("maybe")).is_err());
        assert!(MuteSpec::Toggle.desired(true) == false);
        assert!(MuteSpec::On.desired(false) == true);
        assert!(MuteSpec::Off.desired(true) == false);
    }

    #[test]
    fn session_names_validate() {
        assert!(validate_session_name("default").is_ok());
        assert!(validate_session_name("work-2.mix_a").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name(".").is_err());
        assert!(validate_session_name("..").is_err());
        assert!(validate_session_name("a/b").is_err());
        assert!(validate_session_name("has space").is_err());
        assert!(validate_session_name(&"a".repeat(65)).is_err());
        assert!(validate_session_name(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn error_codes_map_to_documented_exit_codes() {
        assert_eq!(ErrorCode::InvalidArgument.exit_code(), exit_code::USAGE);
        assert_eq!(ErrorCode::NoSession.exit_code(), exit_code::NO_SESSION);
        assert_eq!(ErrorCode::NotFound.exit_code(), exit_code::RUNTIME);
        assert_eq!(ErrorCode::ProtocolMismatch.exit_code(), exit_code::RUNTIME);
        assert_eq!(exit_code::SUCCESS, 0);
        assert_eq!(exit_code::RUNTIME, 1);
        assert_eq!(exit_code::USAGE, 2);
        assert_eq!(exit_code::NO_SESSION, 3);
        assert_eq!(exit_code::TERMINAL, 4);
        assert_eq!(format_mm_ss(0), "00:00");
        assert_eq!(format_mm_ss(62_000), "01:02");
        assert_eq!(format_mm_ss(3_723_000), "1:02:03");
    }

    #[test]
    fn protocol_version_is_two() {
        assert_eq!(PROTOCOL_VERSION, 2);
        assert_eq!(default_protocol_version(), 2);
    }

    fn sample_online_track_dto() -> OnlineTrackDto {
        OnlineTrackDto {
            id: 12345,
            title: "Song".into(),
            artists: vec![OnlineArtistDto {
                id: 1,
                name: "Artist".into(),
                avatar_url: None,
            }],
            album: Some(OnlineAlbumRefDto {
                id: 2,
                name: "Album".into(),
                cover_url: None,
            }),
            duration_ms: 222000,
            cover_url: None,
            track_no: Some(1),
            disc_no: Some(1),
            play_count: Some(10),
            fee: Some(0),
            alias: vec!["Alias".into()],
            publish_time_ms: Some(1),
        }
    }

    #[test]
    fn online_commands_round_trip_with_snake_case_tags() {
        let commands = vec![
            RpcCommand::OnlineStatus,
            RpcCommand::OnlineAuthState,
            RpcCommand::OnlineSetEnabled { enabled: true },
            RpcCommand::OnlineSetQuality {
                quality: OnlineQuality::Lossless,
            },
            RpcCommand::OnlineSetPrefs {
                prefetch_next: Some(false),
                cache_max_mb: Some(4096),
                cache_max_age_days: Some(90),
                clean_on_startup: Some(false),
                add_to_library: Some(true),
            },
            RpcCommand::OnlineSetPrefs {
                prefetch_next: None,
                cache_max_mb: None,
                cache_max_age_days: None,
                clean_on_startup: None,
                add_to_library: None,
            },
            RpcCommand::OnlineRefreshAccount,
            RpcCommand::OnlineLogout,
            RpcCommand::OnlineLoginQrStart,
            RpcCommand::OnlineLoginQrPoll {
                key: SecretString::new("qr-key"),
            },
            RpcCommand::OnlineLoginQrCancel { key: None },
            RpcCommand::OnlineLoginQrCancel {
                key: Some(SecretString::new("qr-key")),
            },
            RpcCommand::OnlineLoginEmail {
                email: "user@example.com".into(),
                password: SecretString::new("pw"),
            },
            RpcCommand::OnlineLoginPhoneSendCode {
                phone: SecretString::new("13800000000"),
                country_code: "86".into(),
            },
            RpcCommand::OnlineLoginPhoneSubmit {
                phone: SecretString::new("13800000000"),
                captcha: SecretString::new("1234"),
                country_code: "86".into(),
            },
            RpcCommand::OnlineLoginCookie {
                cookie: SecretString::new("MUSIC_U=secret"),
            },
            RpcCommand::OnlineSearch {
                query: "q".into(),
                kind: OnlineSearchKind::Song,
                limit: 30,
                offset: 0,
            },
            RpcCommand::OnlineUserPlaylists {
                uid: None,
                limit: 30,
                offset: 0,
            },
            RpcCommand::OnlineRecommendPlaylists { limit: 20 },
            RpcCommand::OnlineDailySongs { refresh: false },
            RpcCommand::OnlinePersonalFm,
            RpcCommand::OnlineLikedSongs,
            RpcCommand::OnlineSetSongLike {
                track_id: 12345,
                like: true,
            },
            RpcCommand::OnlineSetSongLike {
                track_id: 12345,
                like: false,
            },
            RpcCommand::OnlinePlaylistDetail { playlist_id: 1 },
            RpcCommand::OnlinePlaylistTracks {
                playlist_id: 1,
                limit: 30,
                offset: 0,
            },
            RpcCommand::OnlineAlbum { album_id: 2 },
            RpcCommand::OnlineArtist { artist_id: 3 },
            RpcCommand::OnlineArtistSongs {
                artist_id: 3,
                limit: 30,
                offset: 0,
                order: OnlineArtistOrder::Time,
            },
            RpcCommand::OnlineArtistAlbums {
                artist_id: 3,
                limit: 30,
                offset: 0,
            },
            RpcCommand::OnlinePlay {
                action: OnlineQueueAction::Replace,
                tracks: vec![sample_online_track_dto()],
                index: Some(0),
                autoplay: true,
            },
            RpcCommand::OnlineResolveAudio {
                track_id: 12345,
                quality: Some(OnlineQuality::Dolby),
            },
            RpcCommand::OnlineCacheAudio {
                track_id: 12345,
                quality: None,
                track: Some(sample_online_track_dto()),
            },
            RpcCommand::OnlineDownloadAudio {
                track: sample_online_track_dto(),
                quality: None,
                include_cover: true,
                include_lyrics: true,
            },
            RpcCommand::OnlineLyrics {
                track_id: 12345,
                refresh: false,
            },
            RpcCommand::OnlineCover {
                track_id: 12345,
                url: None,
                refresh: true,
            },
            RpcCommand::OnlinePlaylistCover {
                playlist_id: 9,
                url: Some("https://p1.music.126.net/p.jpg".into()),
                refresh: false,
            },
            RpcCommand::OnlineCleanupCache,
            RpcCommand::OnlineClearCache,
            RpcCommand::OnlineClearDownloads { confirm: true },
        ];
        for cmd in commands {
            let wire = ClientMessage::Request(SessionRequest::new(Some(1), cmd.clone()));
            let json = serde_json::to_string(&wire).unwrap();
            assert!(json.contains("\"v\":2"), "{json}");
            let back: ClientMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(back, wire, "round trip failed for {json}");
        }
        // Tag names are stable snake_case.
        let wire = ClientMessage::Request(SessionRequest::new(
            Some(3),
            RpcCommand::OnlineSetQuality {
                quality: OnlineQuality::Dolby,
            },
        ));
        let json = serde_json::to_string(&wire).unwrap();
        assert_eq!(
            json,
            r#"{"type":"request","v":2,"id":3,"cmd":"online_set_quality","quality":"dolby"}"#
        );
        // Missing optional/defaulted fields deserialize with defaults.
        let minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":4,"cmd":"online_search","query":"jazz","kind":"song"}"#,
        )
        .unwrap();
        match minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlineSearch { limit, offset, .. } => {
                    assert_eq!(limit, 30);
                    assert_eq!(offset, 0);
                }
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
        let play_minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":5,"cmd":"online_play","action":"append","tracks":[{"id":1,"title":"T"}]}"#,
        )
        .unwrap();
        match play_minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlinePlay {
                    index, autoplay, ..
                } => {
                    assert_eq!(index, None);
                    assert!(autoplay);
                }
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
        let clear_minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":6,"cmd":"online_clear_downloads"}"#,
        )
        .unwrap();
        match clear_minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlineClearDownloads { confirm } => assert!(!confirm),
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
        // online_set_prefs uses the snake_case tag and defaults omitted fields
        // to None (partial updates).
        let prefs_minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":7,"cmd":"online_set_prefs","cache_max_mb":512}"#,
        )
        .unwrap();
        match prefs_minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlineSetPrefs {
                    prefetch_next,
                    cache_max_mb,
                    cache_max_age_days,
                    clean_on_startup,
                    add_to_library,
                } => {
                    assert_eq!(prefetch_next, None);
                    assert_eq!(cache_max_mb, Some(512));
                    assert_eq!(cache_max_age_days, None);
                    assert_eq!(clean_on_startup, None);
                    assert_eq!(add_to_library, None);
                }
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
        let prefs_wire = ClientMessage::Request(SessionRequest::new(
            Some(7),
            RpcCommand::OnlineSetPrefs {
                prefetch_next: Some(false),
                cache_max_mb: None,
                cache_max_age_days: None,
                clean_on_startup: Some(true),
                add_to_library: Some(true),
            },
        ));
        let json = serde_json::to_string(&prefs_wire).unwrap();
        assert!(json.contains(r#""cmd":"online_set_prefs""#), "{json}");
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), prefs_wire);

        // Recommendation / daily / personal FM / playlist cover commands.
        let recommend_minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":8,"cmd":"online_recommend_playlists"}"#,
        )
        .unwrap();
        match recommend_minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlineRecommendPlaylists { limit } => assert_eq!(limit, 30),
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
        let daily_minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":9,"cmd":"online_daily_songs"}"#,
        )
        .unwrap();
        match daily_minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlineDailySongs { refresh } => assert!(!refresh),
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
        let fm_wire = ClientMessage::Request(SessionRequest::new(
            Some(10),
            RpcCommand::OnlinePersonalFm,
        ));
        let json = serde_json::to_string(&fm_wire).unwrap();
        assert!(json.contains(r#""cmd":"online_personal_fm""#), "{json}");
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), fm_wire);
        let liked_wire = ClientMessage::Request(SessionRequest::new(
            Some(12),
            RpcCommand::OnlineLikedSongs,
        ));
        let json = serde_json::to_string(&liked_wire).unwrap();
        assert!(json.contains(r#""cmd":"online_liked_songs""#), "{json}");
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), liked_wire);
        let set_like_wire = ClientMessage::Request(SessionRequest::new(
            Some(13),
            RpcCommand::OnlineSetSongLike {
                track_id: 12345,
                like: false,
            },
        ));
        let json = serde_json::to_string(&set_like_wire).unwrap();
        assert!(json.contains(r#""cmd":"online_set_song_like""#), "{json}");
        assert!(json.contains(r#""track_id":12345"#), "{json}");
        assert!(json.contains(r#""like":false"#), "{json}");
        assert_eq!(serde_json::from_str::<ClientMessage>(&json).unwrap(), set_like_wire);
        let playlist_cover_minimal: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":11,"cmd":"online_playlist_cover","playlist_id":9}"#,
        )
        .unwrap();
        match playlist_cover_minimal {
            ClientMessage::Request(req) => match req.command {
                RpcCommand::OnlinePlaylistCover {
                    playlist_id,
                    url,
                    refresh,
                } => {
                    assert_eq!(playlist_id, 9);
                    assert_eq!(url, None);
                    assert!(!refresh);
                }
                other => panic!("unexpected command {other:?}"),
            },
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn liked_songs_commands_and_results_use_snake_case_wire_names() {
        let liked: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":1,"cmd":"online_liked_songs"}"#,
        )
        .unwrap();
        assert_eq!(
            liked,
            ClientMessage::Request(SessionRequest::new(Some(1), RpcCommand::OnlineLikedSongs))
        );
        let set_like: ClientMessage = serde_json::from_str(
            r#"{"type":"request","v":2,"id":2,"cmd":"online_set_song_like","track_id":77,"like":true}"#,
        )
        .unwrap();
        assert_eq!(
            set_like,
            ClientMessage::Request(SessionRequest::new(
                Some(2),
                RpcCommand::OnlineSetSongLike {
                    track_id: 77,
                    like: true,
                }
            ))
        );
        let result = RpcResult::OnlineLikedSongs(OnlineLikedSongsDto { ids: vec![5, 9] });
        let msg = ServerMessage::Response(SessionResponse::ok(Some(3), result));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"online_liked_songs""#), "{json}");
        assert!(json.contains(r#""ids":[5,9]"#), "{json}");
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg, "{json}");

        let result = RpcResult::OnlineSongLike(OnlineSongLikeDto {
            track_id: 77,
            liked: false,
        });
        let msg = ServerMessage::Response(SessionResponse::ok(Some(4), result));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"online_song_like""#), "{json}");
        assert!(json.contains(r#""track_id":77"#), "{json}");
        assert!(json.contains(r#""liked":false"#), "{json}");
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg, "{json}");
    }

    #[test]
    fn secrets_are_redacted_in_debug_and_serialized_as_strings() {
        assert_eq!(format!("{:?}", SecretString::new("super-secret")), "<redacted>");
        let cmd = RpcCommand::OnlineLoginEmail {
            email: "user@example.com".into(),
            password: SecretString::new("hunter2"),
        };
        let debug = format!("{cmd:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        let json = serde_json::to_string(&cmd).unwrap();
        assert!(json.contains("\"password\":\"hunter2\""), "{json}");
        let back: RpcCommand = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cmd);

        let cookie = RpcCommand::OnlineLoginCookie {
            cookie: SecretString::new("MUSIC_U=abc"),
        };
        assert!(!format!("{cookie:?}").contains("MUSIC_U"), "{cookie:?}");

        let qr = OnlineLoginQrStartDto {
            key: "qr-secret-key".into(),
            url: "https://example.com/qr?secret=1".into(),
            matrix: OnlineQrMatrixDto {
                width: 2,
                height: 1,
                modules: vec![true, false],
            },
        };
        let debug = format!("{qr:?}");
        assert!(!debug.contains("qr-secret-key"), "{debug}");
        assert!(!debug.contains("secret=1"), "{debug}");
        let json = serde_json::to_string(&qr).unwrap();
        assert_eq!(serde_json::from_str::<OnlineLoginQrStartDto>(&json).unwrap(), qr);
        assert!(!json.contains("\"key\":\"<redacted>\""), "{json}");
    }

    #[test]
    fn online_results_and_events_round_trip() {
        let status = RpcResult::OnlineStatus(OnlineStatusDto {
            enabled: false,
            worker_started: false,
            auth: OnlineAuthSnapshotDto {
                enabled: false,
                state: OnlineAuthState::LoggedOut,
            },
            quality: OnlineQuality::Hires,
            prefetch_next: true,
            cache_directory: "/home/x/Music/ymp/cache".into(),
            cache_max_mb: 2048,
            cache_max_age_days: 30,
            clean_on_startup: true,
            download_directory: "/home/x/Music/ymp/downloads".into(),
            download_transcode: "original".into(),
            add_to_library: false,
            cache_usage_bytes: 0,
            requests_sent: 0,
        });
        let msg = ServerMessage::Response(SessionResponse::ok(Some(1), status));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"response""#), "{json}");
        assert!(json.contains(r#""type":"online_status""#), "{json}");
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), msg);

        let page = OnlinePage {
            items: vec![sample_online_track_dto()],
            total: Some(100),
            limit: 30,
            offset: 0,
            has_more: true,
        };
        let page_playlists = OnlinePage {
            items: vec![OnlinePlaylistDto {
                id: 9,
                name: "Mix".into(),
                ..OnlinePlaylistDto::default()
            }],
            total: Some(1),
            limit: 30,
            offset: 0,
            has_more: false,
        };
        let page_albums = OnlinePage {
            items: vec![OnlineAlbumSummaryDto {
                id: 2,
                name: "Album".into(),
                ..OnlineAlbumSummaryDto::default()
            }],
            total: Some(1),
            limit: 30,
            offset: 0,
            has_more: false,
        };
        let search = RpcResult::OnlineSearch(OnlineSearchResultDto::Songs(page.clone()));
        let msg = ServerMessage::Response(SessionResponse::ok(Some(2), search));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"online_search""#), "{json}");
        assert!(json.contains(r#""kind":"songs""#), "{json}");
        assert_eq!(serde_json::from_str::<ServerMessage>(&json).unwrap(), msg);

        let results = vec![
            RpcResult::OnlineAuth(OnlineAuthSnapshotDto {
                enabled: true,
                state: OnlineAuthState::LoggedIn {
                    account: OnlineAccountInfo {
                        uid: Some(7),
                        nickname: Some("N".into()),
                        avatar_url: None,
                        vip: Some(OnlineVipHint {
                            active_hint: true,
                            ..OnlineVipHint::default()
                        }),
                    },
                },
            }),
            RpcResult::OnlineAuth(OnlineAuthSnapshotDto {
                enabled: true,
                state: OnlineAuthState::Expired {
                    account: OnlineAccountInfo::default(),
                },
            }),
            RpcResult::OnlineLoginQrStart(OnlineLoginQrStartDto {
                key: "k".into(),
                url: "https://x/qr".into(),
                matrix: OnlineQrMatrixDto {
                    width: 1,
                    height: 1,
                    modules: vec![true],
                },
            }),
            RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto {
                state: OnlineQrPollState::WaitingConfirm,
                message: None,
                auth: None,
            }),
            RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto {
                state: OnlineQrPollState::Unknown(42),
                message: Some("m".into()),
                auth: None,
            }),
            RpcResult::OnlineUserPlaylists(page_playlists),
            RpcResult::OnlineRecommendPlaylists(OnlinePage {
                items: vec![OnlinePlaylistDto {
                    id: 9,
                    name: "Mix".into(),
                    cover_url: Some("https://p1.music.126.net/mix.jpg".into()),
                    ..OnlinePlaylistDto::default()
                }],
                total: None,
                limit: 30,
                offset: 0,
                has_more: false,
            }),
            RpcResult::OnlineDailySongs(page.clone()),
            RpcResult::OnlinePersonalFm(page.clone()),
            RpcResult::OnlineLikedSongs(OnlineLikedSongsDto {
                ids: vec![3, 42, 12345],
            }),
            RpcResult::OnlineSongLike(OnlineSongLikeDto {
                track_id: 12345,
                liked: true,
            }),
            RpcResult::OnlineSongLike(OnlineSongLikeDto {
                track_id: 12345,
                liked: false,
            }),
            RpcResult::OnlinePlaylistDetail(OnlinePlaylistDetailDto {
                playlist: OnlinePlaylistDto {
                    id: 9,
                    name: "Mix".into(),
                    ..OnlinePlaylistDto::default()
                },
                tracks: vec![sample_online_track_dto()],
                track_ids: vec![12345],
            }),
            RpcResult::OnlinePlaylistTracks(page.clone()),
            RpcResult::OnlineAlbum(OnlineAlbumDto {
                id: 2,
                name: "Album".into(),
                songs: vec![sample_online_track_dto()],
                ..OnlineAlbumDto::default()
            }),
            RpcResult::OnlineArtist(OnlineArtistDetailDto {
                artist: OnlineArtistDto {
                    id: 3,
                    name: "A".into(),
                    avatar_url: None,
                },
                hot_songs: vec![sample_online_track_dto()],
                ..OnlineArtistDetailDto::default()
            }),
            RpcResult::OnlineArtistSongs(page),
            RpcResult::OnlineArtistAlbums(page_albums),
            RpcResult::OnlineAudio(OnlineAudioDto {
                track_id: 12345,
                file_type: "flac".into(),
                level: "hires".into(),
                actual_quality: Some(OnlineQuality::Hires),
                requested: OnlineQuality::Hires,
                br: 999000,
                size: 1234,
                trial: false,
                downgraded: false,
                endpoint: "play_v1".into(),
            }),
            RpcResult::OnlineCachedAudio(OnlineCachedAudioDto {
                track_id: 12345,
                requested: OnlineQuality::Hires,
                level: "hires".into(),
                actual_quality: Some(OnlineQuality::Hires),
                file_type: "flac".into(),
                path: "/cache/netease/audio/12345/hires.flac".into(),
                size: 1234,
                br: 999000,
                cache_hit: true,
                downgraded: false,
                trial: false,
            }),
            RpcResult::OnlineDownload(OnlineDownloadDto {
                track_id: 12345,
                path: "/downloads/a.flac".into(),
                file_type: "flac".into(),
                requested: OnlineQuality::Hires,
                level: "hires".into(),
                actual_quality: Some(OnlineQuality::Hires),
                br: 999000,
                size: 1234,
                downgraded: false,
                cover_path: Some("/downloads/cover.jpg".into()),
                lyric_path: None,
            }),
            RpcResult::OnlineLyrics(OnlineLyricsDto {
                track_id: 12345,
                lrc: Some("[00:00.00]hi".into()),
                yrc: None,
                tlyric: None,
                ytlrc: None,
            }),
            RpcResult::OnlineCover(OnlineCoverDto {
                track_id: 12345,
                path: "/cache/netease/covers/12345.jpg".into(),
                file_type: "jpg".into(),
                size: 99,
                cache_hit: true,
            }),
            RpcResult::OnlinePlaylistCover(OnlinePlaylistCoverDto {
                playlist_id: 9,
                path: "/cache/netease/covers/playlists/9.jpg".into(),
                file_type: "jpg".into(),
                size: 88,
                cache_hit: true,
            }),
            RpcResult::OnlineQueue(OnlineQueueResult {
                action: OnlineQueueAction::Next,
                added: 1,
                queue_len: 2,
                queue_pos: Some(0),
                started: false,
                current: None,
            }),
            RpcResult::OnlineCacheReport(OnlineCacheReportDto {
                removed_files: 1,
                removed_bytes: 10,
                remaining_bytes: 20,
                skipped_active_files: 1,
                skipped_active_bytes: 30,
            }),
            RpcResult::OnlineDownloadsCleared(OnlineCacheReportDto::default()),
        ];
        for (index, result) in results.into_iter().enumerate() {
            let msg = ServerMessage::Response(SessionResponse::ok(Some(index as u64), result));
            let json = serde_json::to_string(&msg).unwrap();
            let back: ServerMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(back, msg, "round trip failed for {json}");
        }

        let progress = SessionEvent::online_progress(OnlineProgressEvent {
            request_id: 4,
            rpc_id: Some(2),
            track_id: 12345,
            kind: OnlineTransferKind::CacheAudio,
            stage: OnlineTransferStage::Downloading,
            bytes_done: 512,
            bytes_total: Some(1024),
            cancellable: true,
        });
        let json = serde_json::to_string(&ServerMessage::Event(progress.clone())).unwrap();
        assert!(json.contains(r#""event":"online_progress""#), "{json}");
        assert!(json.contains(r#""stage":"downloading""#), "{json}");
        assert!(json.contains(r#""kind":"cache_audio""#), "{json}");
        assert_eq!(progress.event_name(), "online_progress");
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ServerMessage::Event(progress));

        let auth_event = SessionEvent::online_auth_changed(OnlineAuthSnapshotDto {
            enabled: true,
            state: OnlineAuthState::LoggedOut,
        });
        let json = serde_json::to_string(&ServerMessage::Event(auth_event.clone())).unwrap();
        assert!(json.contains(r#""event":"online_auth_changed""#), "{json}");
        assert_eq!(auth_event.event_name(), "online_auth_changed");
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            ServerMessage::Event(auth_event)
        );

        let notice_event = SessionEvent::online_notice(OnlineNoticeEvent {
            kind: NoticeKind::Error,
            code: "vip_required".into(),
            message: "VIP membership is required".into(),
            track_id: Some(12345),
            request_id: Some(7),
            retryable: false,
            needs_login: false,
        });
        let json = serde_json::to_string(&ServerMessage::Event(notice_event.clone())).unwrap();
        assert!(json.contains(r#""event":"online_notice""#), "{json}");
        assert!(json.contains(r#""code":"vip_required""#), "{json}");
        assert_eq!(notice_event.event_name(), "online_notice");
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            ServerMessage::Event(notice_event)
        );
    }
}

