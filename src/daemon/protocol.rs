//! Wire protocol for the session daemon (docs/ymp.md sections 3.1-3.2).
//!
//! Transport: Unix domain socket, one JSON object per line (JSON Lines).
//! Every message carries "v": PROTOCOL_VERSION. The first line sent by a
//! client is always the handshake:
//!
//!   {"type":"hello","v":1,"protocol":1,"app_version":"0.0.1","role":"ui"}
//!   {"type":"request","v":1,"id":7,"cmd":"status","json":true}
//!   {"type":"response","v":1,"id":7,"ok":true,"result":{"type":"status",...}}
//!   {"type":"event","v":1,"event":"status",...}
//!
//! "type" distinguishes the wire messages: hello/request from clients,
//! hello_ok/hello_error/response/event from the server. Events are broadcast
//! to every connected client; responses only answer the requesting client
//! (matched by "id").

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::core::{CoverRef, PlaybackOrder, Preset, Repeat, Track};

/// Protocol version carried by every message ("v" and hello "protocol").
pub const PROTOCOL_VERSION: u32 = 1;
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

/// Commands accepted by the session actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcResult {
    Status(StatusSnapshot),
    Queue(QueueSnapshot),
    PlaylistList { playlists: Vec<PlaylistInfo> },
    PlaylistShow(PlaylistDetail),
    Library(LibraryView),
    Sessions { sessions: Vec<SessionInfo> },
    Ack {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    pub fn event_name(&self) -> &'static str {
        match &self.kind {
            SessionEventKind::Status(_) => "status",
            SessionEventKind::Queue(_) => "queue",
            SessionEventKind::Notice(_) => "notice",
            SessionEventKind::Library(_) => "library_updated",
            SessionEventKind::Shutdown { .. } => "shutdown",
            SessionEventKind::Spectrum { .. } => "spectrum",
        }
    }
}

/// Wire message sent by a client to the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
            r#"{"type":"hello","v":1,"protocol":1,"app_version":"0.0.1","role":"ui"}"#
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
            r#"{"type":"request","v":1,"id":7,"cmd":"status","json":true}"#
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
            r#"{"type":"request","v":1,"id":11,"cmd":"library"}"#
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
            r#"{"type":"response","v":1,"id":11,"ok":true,"result":{"type":"library","session":"default","roots":["/Music"],"tracks":[{"path":"/Music/a.flac","title":"A","artist":"X","album_artist":"VA","album":"Alb","disc_no":1,"track_no":2,"year":2024,"duration_ms":1234,"cover_ref":{"kind":"embedded","path":"/Music/a.flac","index":0}}],"scanning":false,"errors":0}}"#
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
            r#"{"type":"event","v":1,"event":"library_updated","roots":["/Music"],"track_count":1,"errors":0,"scanning":false}"#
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
            r#"{"type":"event","v":1,"event":"spectrum","bands":[0.0,0.5,1.0]}"#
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
}
