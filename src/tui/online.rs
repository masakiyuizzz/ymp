//! Online provider state for the Cloud II TUI (UI-2, design §3.2/§3.6/§3.7/
//! §3.8/§3.10).
//!
//! The UI never blocks on online RPCs. Every online request is appended to
//! OnlineState::outbox with a stable op id and tracked in pending; the App
//! layer forwards outbox entries to a background worker thread and feeds
//! results back through Model::apply_online_result. Daemon broadcast events
//! (online_progress, online_auth_changed, online_notice) are applied via
//! apply_online_progress / apply_online_auth / apply_online_notice.
//!
//! Secrets (QR keys, passwords, captchas, cookies) only live in memory while
//! the login modal is open; nothing here logs or formats them.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::time::{Duration, Instant};

use crate::config::NeteaseQuality;
use crate::core::track_source::netease_song_id;
use crate::daemon::{
    ClientError, ErrorCode, NoticeKind, OnlineAlbumDto, OnlineAlbumSummaryDto, OnlineArtistDetailDto,
    OnlineArtistSummaryDto, OnlineAuthSnapshotDto, OnlineAuthState, OnlineCacheReportDto,
    OnlineCoverDto, OnlineDownloadDto, OnlineLoginQrPollDto, OnlineLyricsDto, OnlineNoticeEvent,
    OnlinePlaylistDetailDto, OnlinePlaylistDto, OnlineProgressEvent, OnlineQuality,
    OnlineQrMatrixDto, OnlineQrPollState, OnlineQueueAction, OnlineSearchKind, OnlineSearchResultDto,
    OnlineStatusDto, OnlineTrackDto, OnlineTransferKind, OnlineTransferStage, RpcCommand, RpcResult,
    SecretString,
};
use crate::i18n::Lang;

use super::model::Model;
use super::overlay::{ConfirmAction, Overlay};
use super::strings::{tr, tr_owned};

/// Page size for paginated online catalog requests.
pub const ONLINE_PAGE_LIMIT: u32 = 30;
/// QR poll cadence (design §3.6: 1.4 s).
pub const QR_POLL_INTERVAL: Duration = Duration::from_millis(1400);
/// SMS verification code cooldown.
pub const SMS_COOLDOWN: Duration = Duration::from_secs(60);

/// Online shelf tabs (design §3.2). Index 3 is the real "我的歌单" tab.
pub const ONLINE_TABS: [&str; 6] = ["推荐歌单", "每日推荐", "私人漫游", "我的歌单", "专辑", "艺术家"];
pub const ONLINE_TAB_EN: [&str; 6] = ["For you", "Daily", "Radio", "My playlists", "Albums", "Artists"];
pub const ONLINE_TAB_RECOMMENDED: usize = 0;
pub const ONLINE_TAB_DAILY: usize = 1;
pub const ONLINE_TAB_RADIO: usize = 2;
pub const ONLINE_TAB_MINE: usize = 3;
pub const ONLINE_TAB_ALBUMS: usize = 4;
pub const ONLINE_TAB_ARTISTS: usize = 5;

/// Maximum number of playlist-cover RPCs kept in flight at once. Requests
/// beyond this window are deferred to later selection moves / result ticks.
pub const PLAYLIST_COVER_MAX_INFLIGHT: usize = 6;
/// Decoded playlist-cover thumbnail edge (pixels, square).
pub const PLAYLIST_THUMB_SIZE: u32 = 24;

/// Localised name of one online shelf tab.
pub fn online_tab_label(lang: Lang, index: usize) -> &'static str {
    match (lang, index.min(ONLINE_TABS.len() - 1)) {
        (Lang::Cn, i) => ONLINE_TABS[i],
        (Lang::En, i) => ONLINE_TAB_EN[i],
    }
}

// ---------------------------------------------------------------------------
// Small value types
// ---------------------------------------------------------------------------

/// Boolean QR module matrix (row-major). Debug never dumps the payload.
#[derive(Clone, PartialEq, Eq)]
pub struct QrGrid {
    pub width: usize,
    pub height: usize,
    pub modules: Vec<bool>,
}

impl QrGrid {
    pub fn from_dto(dto: &OnlineQrMatrixDto) -> Self {
        if dto.width == 0 || dto.height == 0 || dto.modules.len() != dto.width * dto.height {
            return Self { width: 0, height: 0, modules: Vec::new() };
        }
        Self { width: dto.width, height: dto.height, modules: dto.modules.clone() }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.modules.is_empty()
    }

    /// Exact module at `(x, y)`; light (`false`) outside the matrix.
    pub fn module(&self, x: usize, y: usize) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.modules.get(y * self.width + x).copied().unwrap_or(false)
    }

    /// Module at (x, y) after nearest-neighbour sampling into target x target.
    /// Only the legacy scaled renderer uses this; the TUI renders exact modules.
    #[allow(dead_code)]
    fn sample(&self, x: usize, y: usize, target: usize) -> bool {
        if self.is_empty() || target == 0 {
            return false;
        }
        let sx = (x * self.width) / target;
        let sy = (y * self.height) / target;
        self.modules
            .get(sy.min(self.height - 1) * self.width + sx.min(self.width - 1))
            .copied()
            .unwrap_or(false)
    }
}

impl fmt::Debug for QrGrid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "QrGrid({}x{})", self.width, self.height)
    }
}

/// Quiet-zone modules around the code. Prefer 4 (the ISO/IEC 18004
/// specification) when the terminal has room; the compact 80x24 layout falls
/// back to 2 as a deliberate compromise so a 37-module code still fits. Never
/// draw a QR with fewer than 2 quiet modules.
pub const QR_QUIET_PREFERRED: usize = 4;
pub const QR_QUIET_MIN: usize = 2;

/// Fixed QR palette: dark modules on a light tile, independent of the active
/// theme so no theme can invert, tint or dim the code.
pub const QR_DARK_RGB: [u8; 3] = [16, 16, 16];
pub const QR_LIGHT_RGB: [u8; 3] = [246, 246, 246];

/// Style for every QR cell (modules, light modules and quiet zone alike):
/// dark foreground on a light background, mapped for each colour depth.
pub fn qr_cell_style(depth: crate::theme::ColorDepth) -> ratatui::style::Style {
    use crate::theme::ColorDepth;
    use ratatui::style::{Color, Style};
    let (fg, bg) = match depth {
        ColorDepth::Truecolor => (
            Color::Rgb(QR_DARK_RGB[0], QR_DARK_RGB[1], QR_DARK_RGB[2]),
            Color::Rgb(QR_LIGHT_RGB[0], QR_LIGHT_RGB[1], QR_LIGHT_RGB[2]),
        ),
        ColorDepth::Ansi256 => (Color::Indexed(16), Color::Indexed(231)),
        ColorDepth::Ansi16 => (Color::Black, Color::White),
        // NO_COLOR: keep the half-block glyphs but paint no colours.
        ColorDepth::None => return Style::default(),
    };
    Style::default().fg(fg).bg(bg)
}

/// Glyph for two vertically stacked modules (top, bottom), drawn with
/// [`qr_cell_style`]: dark glyph on a light tile, quiet zone included.
pub fn qr_half_block(top_dark: bool, bottom_dark: bool) -> char {
    match (top_dark, bottom_dark) {
        (true, true) => '█',
        (true, false) => '▀',
        (false, true) => '▄',
        (false, false) => ' ',
    }
}

/// Exact half-block size of `grid` with `quiet` modules on every side:
/// `(grid.width + 2*quiet, ceil((grid.height + 2*quiet) / 2))`.
pub fn qr_exact_size(grid: &QrGrid, quiet: usize) -> (usize, usize) {
    if grid.is_empty() {
        return (0, 0);
    }
    let cols = grid.width + quiet * 2;
    let rows = (grid.height + quiet * 2).div_ceil(2);
    (cols, rows)
}

fn qr_module_with_quiet(grid: &QrGrid, x: usize, y: usize, quiet: usize) -> bool {
    if x < quiet || y < quiet {
        return false;
    }
    grid.module(x - quiet, y - quiet)
}

/// Exact 1:1 half-block rows: one column per module, one character row per two
/// vertical modules, `quiet` modules of light quiet zone on every side. Never
/// resamples, scales or clips; rows = [`qr_exact_size`].0/1 exactly.
pub fn qr_render_rows_exact(grid: &QrGrid, quiet: usize) -> Vec<String> {
    if grid.is_empty() {
        return Vec::new();
    }
    let (cols, row_count) = qr_exact_size(grid, quiet);
    let mut rows = Vec::with_capacity(row_count);
    for row in 0..row_count {
        let top_y = row * 2;
        let bottom_y = top_y + 1;
        let mut line = String::with_capacity(cols * 3);
        for x in 0..cols {
            let top = qr_module_with_quiet(grid, x, top_y, quiet);
            let bottom = qr_module_with_quiet(grid, x, bottom_y, quiet);
            line.push(qr_half_block(top, bottom));
        }
        rows.push(line);
    }
    rows
}

/// Legacy scaled renderer (nearest-neighbour resampling): kept only for
/// compatibility with older callers/tests. The TUI uses
/// [`qr_render_rows_exact`] so the module matrix is never distorted.
#[allow(dead_code)]
pub fn qr_render_rows(grid: &QrGrid, target: usize) -> Vec<String> {
    if grid.is_empty() || target == 0 {
        return Vec::new();
    }
    let target = (target.min(64) / 2) * 2;
    let target = target.max(2);
    let total = target + 4; // 2-module quiet zone around the code
    let quiet = (total - target) / 2;
    let mut rows = Vec::with_capacity(total / 2);
    let mut y = 0usize;
    while y < total {
        let mut line = String::with_capacity(total * 3);
        for x in 0..total {
            let inside_x = x >= quiet && x < quiet + target;
            let top = inside_x && y >= quiet && y < quiet + target && grid.sample(x - quiet, y - quiet, target);
            let by = y + 1;
            let bottom = inside_x && by >= quiet && by < quiet + target && grid.sample(x - quiet, by - quiet, target);
            line.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        rows.push(line);
        y += 2;
    }
    rows
}

/// Login method tabs.
pub const LOGIN_TAB_CN: [&str; 4] = ["二维码", "邮箱密码", "短信验证", "Cookie 导入"];
pub const LOGIN_TAB_EN: [&str; 4] = ["QR code", "Email", "SMS", "Cookie"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrPhase {
    Idle,
    Loading,
    WaitingScan,
    WaitingConfirm,
    Expired,
    Error,
    Done,
}

/// Login modal state. Debug redacts every secret field.
#[derive(Clone, PartialEq)]
pub struct LoginState {
    pub tab: usize,
    pub focus: usize,
    pub email: String,
    pub password: String,
    pub country: String,
    pub phone: String,
    pub captcha: String,
    pub cookie: String,
    pub error: Option<String>,
    pub info: Option<String>,
    pub busy: bool,
    pub qr_phase: QrPhase,
    pub qr_grid: Option<QrGrid>,
    /// Sensitive QR key; cleared on refresh/cancel/success.
    pub qr_key: Option<SecretString>,
    pub qr_generation: u64,
    pub qr_poll_due: Option<Instant>,
    pub qr_poll_inflight: bool,
    pub sms_cooldown_until: Option<Instant>,
    pub sms_busy: bool,
    pub sms_last_shown: Option<u64>,
    pub submit_busy: bool,
}

impl fmt::Debug for LoginState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginState")
            .field("tab", &self.tab)
            .field("focus", &self.focus)
            .field("error", &self.error)
            .field("info", &self.info)
            .field("busy", &self.busy)
            .field("qr_phase", &self.qr_phase)
            .field("qr_generation", &self.qr_generation)
            .field("password", &"<redacted>")
            .field("phone", &"<redacted>")
            .field("captcha", &"<redacted>")
            .field("cookie", &"<redacted>")
            .field("qr_key", &self.qr_key)
            .finish()
    }
}

impl Default for LoginState {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginState {
    pub fn new() -> Self {
        Self {
            tab: 0,
            focus: 0,
            email: String::new(),
            password: String::new(),
            country: "86".to_string(),
            phone: String::new(),
            captcha: String::new(),
            cookie: String::new(),
            error: None,
            info: None,
            busy: false,
            qr_phase: QrPhase::Idle,
            qr_grid: None,
            qr_key: None,
            qr_generation: 0,
            qr_poll_due: None,
            qr_poll_inflight: false,
            sms_cooldown_until: None,
            sms_busy: false,
            sms_last_shown: None,
            submit_busy: false,
        }
    }

    pub fn field_count(&self) -> usize {
        match self.tab {
            1 => 2,
            2 => 3,
            _ => 1,
        }
    }

    pub fn field(&self, index: usize) -> &str {
        match (self.tab, index) {
            (1, 0) => &self.email,
            (1, _) => &self.password,
            (2, 0) => &self.country,
            (2, 1) => &self.phone,
            (2, _) => &self.captcha,
            _ => &self.cookie,
        }
    }

    pub fn field_masked(&self, index: usize) -> bool {
        matches!((self.tab, index), (1, 1) | (2, 2) | (3, 0))
    }

    pub fn push_char(&mut self, ch: char) {
        let focus = self.focus.min(self.field_count().saturating_sub(1));
        match (self.tab, focus) {
            (1, 0) => self.email.push(ch),
            (1, _) => self.password.push(ch),
            (2, 0) => {
                if ch.is_ascii_digit() {
                    self.country.push(ch);
                }
            }
            (2, 1) => {
                if ch.is_ascii_digit() || ch == ' ' {
                    self.phone.push(ch);
                }
            }
            (2, _) => {
                if ch.is_ascii_digit() {
                    self.captcha.push(ch);
                }
            }
            _ => self.cookie.push(ch),
        }
    }

    pub fn push_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.push_char(ch);
        }
    }

    pub fn backspace(&mut self) {
        let focus = self.focus.min(self.field_count().saturating_sub(1));
        match (self.tab, focus) {
            (1, 0) => {
                self.email.pop();
            }
            (1, _) => {
                self.password.pop();
            }
            (2, 0) => {
                self.country.pop();
            }
            (2, 1) => {
                self.phone.pop();
            }
            (2, _) => {
                self.captcha.pop();
            }
            _ => {
                self.cookie.pop();
            }
        }
    }

    pub fn clear_field(&mut self) {
        let focus = self.focus.min(self.field_count().saturating_sub(1));
        match (self.tab, focus) {
            (1, 0) => self.email.clear(),
            (1, _) => self.password.clear(),
            (2, 0) => self.country.clear(),
            (2, 1) => self.phone.clear(),
            (2, _) => self.captcha.clear(),
            _ => self.cookie.clear(),
        }
    }

    pub fn cooldown_remaining(&self, now: Instant) -> Option<u64> {
        let until = self.sms_cooldown_until?;
        if now >= until {
            return None;
        }
        let left = until.saturating_duration_since(now);
        Some((left.as_millis() as u64 + 999) / 1000)
    }

    /// Drop every secret after the modal closes or login succeeds.
    pub fn wipe_secrets(&mut self) {
        self.password.clear();
        self.captcha.clear();
        self.cookie.clear();
        self.qr_key = None;
        self.phone.clear();
    }
}

/// One structured online failure shown in inline banners / modals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineFailure {
    pub code: String,
    pub message: String,
    pub needs_login: bool,
    pub not_enabled: bool,
    pub retryable: bool,
}

impl OnlineFailure {
    pub fn generic(lang: Lang, message: &'static str, en: &'static str) -> Self {
        Self {
            code: String::new(),
            message: tr_owned(lang, message.to_string(), en.to_string()),
            needs_login: false,
            not_enabled: false,
            retryable: false,
        }
    }
}

/// Transfer progress for one track (cache/prefetch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferInfo {
    pub kind: OnlineTransferKind,
    pub stage: OnlineTransferStage,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

impl TransferInfo {
    pub fn percent(&self) -> Option<u8> {
        let total = self.bytes_total.filter(|t| *t > 0)?;
        Some(((self.bytes_done.min(total) * 100) / total) as u8)
    }
}

/// Resolved audio metadata observed from RPC results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInfo {
    pub requested: OnlineQuality,
    pub actual: Option<OnlineQuality>,
    pub level: String,
    pub file_type: String,
    pub br: u64,
    pub downgraded: bool,
    pub trial: bool,
}

/// Per-track online status feeding the queue second line, transport chip and
/// stage quality line.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackOnline {
    pub resolved: Option<ResolvedInfo>,
    pub cached: bool,
    pub cache_path: Option<String>,
    pub failure: Option<OnlineFailure>,
    pub progress: Option<TransferInfo>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DownloadPhase {
    Queued,
    Running { bytes_done: u64, total: Option<u64> },
    Done { path: String, downgraded: bool, actual: Option<OnlineQuality> },
    Failed { message: String, retryable: bool, needs_login: bool, code: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadItem {
    pub id: u64,
    pub track: OnlineTrackDto,
    pub phase: DownloadPhase,
}

impl DownloadItem {
    pub fn is_active(&self) -> bool {
        matches!(self.phase, DownloadPhase::Queued | DownloadPhase::Running { .. })
    }

    pub fn percent(&self) -> Option<u8> {
        match &self.phase {
            DownloadPhase::Running { bytes_done, total } => {
                let total = total.filter(|t| *t > 0)?;
                Some(((bytes_done.min(&total) * 100) / total) as u8)
            }
            DownloadPhase::Done { .. } => Some(100),
            _ => None,
        }
    }
}

/// Decoded, downscaled RGB thumbnail of one playlist cover (row-major).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistThumb {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<[u8; 3]>,
}

/// Online home shelf state.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeState {
    pub tab: usize,
    pub playlists: Vec<OnlinePlaylistDto>,
    pub total: Option<u64>,
    pub has_more: bool,
    pub loading: bool,
    pub loaded_once: bool,
    pub error: Option<OnlineFailure>,
    pub generation: u64,
    pub sel: usize,
    pub offset: usize,
    /// Recommended playlists (public; browsable as a guest).
    pub recommended: Vec<OnlinePlaylistDto>,
    pub rec_loading: bool,
    pub rec_loaded: bool,
    pub rec_error: Option<OnlineFailure>,
    pub rec_generation: u64,
}

impl Default for HomeState {
    fn default() -> Self {
        Self {
            tab: ONLINE_TAB_MINE,
            playlists: Vec::new(),
            total: None,
            has_more: false,
            loading: false,
            loaded_once: false,
            error: None,
            generation: 0,
            sel: 0,
            offset: 0,
            recommended: Vec::new(),
            rec_loading: false,
            rec_loaded: false,
            rec_error: None,
            rec_generation: 0,
        }
    }
}

/// Online search page state (typed result lists).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchState {
    pub query: String,
    pub submitted: String,
    pub kind: OnlineSearchKind,
    pub loading: bool,
    pub error: Option<OnlineFailure>,
    pub songs: Vec<OnlineTrackDto>,
    pub albums: Vec<OnlineAlbumSummaryDto>,
    pub artists: Vec<OnlineArtistSummaryDto>,
    pub playlists: Vec<OnlinePlaylistDto>,
    pub total: Option<u64>,
    pub has_more: bool,
    pub offset: u32,
    pub sel: usize,
    pub view_offset: usize,
    pub generation: u64,
    pub submitted_once: bool,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            query: String::new(),
            submitted: String::new(),
            kind: OnlineSearchKind::Song,
            loading: false,
            error: None,
            songs: Vec::new(),
            albums: Vec::new(),
            artists: Vec::new(),
            playlists: Vec::new(),
            total: None,
            has_more: false,
            offset: 0,
            sel: 0,
            view_offset: 0,
            generation: 0,
            submitted_once: false,
        }
    }
}

impl SearchState {
    pub fn len(&self) -> usize {
        match self.kind {
            OnlineSearchKind::Song => self.songs.len(),
            OnlineSearchKind::Album => self.albums.len(),
            OnlineSearchKind::Artist => self.artists.len(),
            OnlineSearchKind::Playlist => self.playlists.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Map the online search scope chip index (0..=3) to the protocol kind.
pub fn search_kind_for_scope(scope: usize) -> OnlineSearchKind {
    match scope {
        1 => OnlineSearchKind::Album,
        2 => OnlineSearchKind::Artist,
        3 => OnlineSearchKind::Playlist,
        _ => OnlineSearchKind::Song,
    }
}

pub fn scope_for_search_kind(kind: OnlineSearchKind) -> usize {
    match kind {
        OnlineSearchKind::Song => 0,
        OnlineSearchKind::Album => 1,
        OnlineSearchKind::Artist => 2,
        OnlineSearchKind::Playlist => 3,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailKind {
    Playlist { id: i64 },
    Album { id: i64 },
    Artist { id: i64 },
    /// Daily recommended songs (requires login).
    Daily,
    /// Personal FM / radio picks (requires login).
    Radio,
}

impl DetailKind {
    pub fn is_artist(&self) -> bool {
        matches!(self, DetailKind::Artist { .. })
    }
}

/// Detail full page state (playlist / album / artist).
#[derive(Debug, Clone, PartialEq)]
pub struct DetailState {
    pub kind: DetailKind,
    pub title: String,
    pub subtitle: String,
    pub cover_url: Option<String>,
    pub description: Option<String>,
    pub meta: String,
    pub loading: bool,
    pub error: Option<OnlineFailure>,
    pub tracks: Vec<OnlineTrackDto>,
    pub track_ids: Vec<i64>,
    pub total: Option<u64>,
    pub has_more: bool,
    pub next_offset: u32,
    pub loading_more: bool,
    pub albums: Vec<OnlineAlbumSummaryDto>,
    pub albums_total: Option<u64>,
    pub albums_has_more: bool,
    pub albums_loaded: bool,
    pub albums_loading: bool,
    pub albums_next_offset: u32,
    /// Artist pages: 0 = hot songs, 1 = albums.
    pub sub_page: usize,
    pub sel: usize,
    pub view_offset: usize,
    pub generation: u64,
}

impl DetailState {
    pub fn new(kind: DetailKind, generation: u64) -> Self {
        Self {
            kind,
            title: String::new(),
            subtitle: String::new(),
            cover_url: None,
            description: None,
            meta: String::new(),
            loading: true,
            error: None,
            tracks: Vec::new(),
            track_ids: Vec::new(),
            total: None,
            has_more: false,
            next_offset: 0,
            loading_more: false,
            albums: Vec::new(),
            albums_total: None,
            albums_has_more: false,
            albums_loaded: false,
            albums_loading: false,
            albums_next_offset: 0,
            sub_page: 0,
            sel: 0,
            view_offset: 0,
            generation,
        }
    }

    pub fn on_albums_page(&self) -> bool {
        self.kind.is_artist() && self.sub_page == 1
    }

    pub fn rows_len(&self) -> usize {
        if self.on_albums_page() {
            self.albums.len()
        } else {
            self.tracks.len()
        }
    }

    pub fn selected_track(&self) -> Option<&OnlineTrackDto> {
        if self.on_albums_page() {
            None
        } else {
            self.tracks.get(self.sel)
        }
    }

    pub fn selected_album(&self) -> Option<&OnlineAlbumSummaryDto> {
        if self.on_albums_page() {
            self.albums.get(self.sel)
        } else {
            None
        }
    }
}

/// Playback error modal payload (design §3.6).
#[derive(Debug, Clone, PartialEq)]
pub struct OnlineErrorModal {
    pub title: String,
    pub track_line: Option<String>,
    pub reason: String,
    pub reminder: String,
    pub needs_login: bool,
    pub retryable: bool,
    pub track_id: Option<i64>,
    pub code: String,
}

/// Outbox request wrapper (id + op + per-op timeout).
pub struct OnlineRequest {
    pub id: u64,
    pub op: OnlineOp,
    pub timeout_secs: u64,
}

/// One asynchronous online operation. Never derives Debug: it may carry
/// secrets while a login request is in flight.
#[derive(Clone)]
pub enum OnlineOp {
    Status,
    SetEnabled { enabled: bool },
    SetQuality { quality: OnlineQuality },
    Logout,
    LoginQrStart { generation: u64 },
    LoginQrPoll { key: SecretString, generation: u64 },
    LoginQrCancel { key: Option<SecretString> },
    SetPrefs {
        prefetch_next: Option<bool>,
        cache_max_mb: Option<u32>,
        cache_max_age_days: Option<u32>,
        clean_on_startup: Option<bool>,
        add_to_library: Option<bool>,
    },
    LoginEmail { email: String, password: SecretString, generation: u64 },
    LoginPhoneSend { phone: SecretString, country: String, generation: u64 },
    LoginPhoneSubmit { phone: SecretString, captcha: SecretString, country: String, generation: u64 },
    LoginCookie { cookie: SecretString, generation: u64 },
    Search { query: String, kind: OnlineSearchKind, offset: u32, generation: u64 },
    UserPlaylists { offset: u32, generation: u64 },
    PlaylistDetail { id: i64, generation: u64 },
    PlaylistTracks { id: i64, offset: u32, generation: u64 },
    Album { id: i64, generation: u64 },
    Artist { id: i64, generation: u64 },
    ArtistSongs { id: i64, offset: u32, generation: u64 },
    ArtistAlbums { id: i64, offset: u32, generation: u64 },
    RecommendedPlaylists { generation: u64 },
    DailySongs { refresh: bool, generation: u64 },
    PersonalFm { generation: u64 },
    LikedSongs,
    SetSongLike { track_id: i64, like: bool },
    PlaylistCover { playlist_id: i64, url: Option<String>, refresh: bool },
    Play { action: OnlineQueueAction, tracks: Vec<OnlineTrackDto>, index: Option<usize>, autoplay: bool },
    ResolveAudio { track_id: i64 },
    Lyrics { track_id: i64, refresh: bool },
    Cover { track_id: i64, url: Option<String>, refresh: bool },
    Download { item_id: u64, track: OnlineTrackDto },
    ClearCache,
    ClearDownloads,
}

impl OnlineOp {
    pub fn command(&self) -> RpcCommand {
        match self.clone() {
            OnlineOp::Status => RpcCommand::OnlineStatus,
            OnlineOp::SetEnabled { enabled } => RpcCommand::OnlineSetEnabled { enabled },
            OnlineOp::SetQuality { quality } => RpcCommand::OnlineSetQuality { quality },
            OnlineOp::Logout => RpcCommand::OnlineLogout,
            OnlineOp::LoginQrStart { .. } => RpcCommand::OnlineLoginQrStart,
            OnlineOp::LoginQrPoll { key, .. } => RpcCommand::OnlineLoginQrPoll { key },
            OnlineOp::LoginQrCancel { key } => RpcCommand::OnlineLoginQrCancel { key },
            OnlineOp::SetPrefs { prefetch_next, cache_max_mb, cache_max_age_days, clean_on_startup, add_to_library } => {
                RpcCommand::OnlineSetPrefs { prefetch_next, cache_max_mb, cache_max_age_days, clean_on_startup, add_to_library }
            }
            OnlineOp::LoginEmail { email, password, .. } => RpcCommand::OnlineLoginEmail { email, password },
            OnlineOp::LoginPhoneSend { phone, country, .. } => RpcCommand::OnlineLoginPhoneSendCode { phone, country_code: country },
            OnlineOp::LoginPhoneSubmit { phone, captcha, country, .. } => RpcCommand::OnlineLoginPhoneSubmit { phone, captcha, country_code: country },
            OnlineOp::LoginCookie { cookie, .. } => RpcCommand::OnlineLoginCookie { cookie },
            OnlineOp::Search { query, kind, offset, .. } => RpcCommand::OnlineSearch { query, kind, limit: ONLINE_PAGE_LIMIT, offset },
            OnlineOp::UserPlaylists { offset, .. } => RpcCommand::OnlineUserPlaylists { uid: None, limit: ONLINE_PAGE_LIMIT, offset },
            OnlineOp::PlaylistDetail { id, .. } => RpcCommand::OnlinePlaylistDetail { playlist_id: id },
            OnlineOp::PlaylistTracks { id, offset, .. } => RpcCommand::OnlinePlaylistTracks { playlist_id: id, limit: ONLINE_PAGE_LIMIT, offset },
            OnlineOp::Album { id, .. } => RpcCommand::OnlineAlbum { album_id: id },
            OnlineOp::Artist { id, .. } => RpcCommand::OnlineArtist { artist_id: id },
            OnlineOp::ArtistSongs { id, offset, .. } => RpcCommand::OnlineArtistSongs { artist_id: id, limit: ONLINE_PAGE_LIMIT, offset, order: crate::daemon::OnlineArtistOrder::Hot },
            OnlineOp::ArtistAlbums { id, offset, .. } => RpcCommand::OnlineArtistAlbums { artist_id: id, limit: ONLINE_PAGE_LIMIT, offset },
            OnlineOp::RecommendedPlaylists { .. } => RpcCommand::OnlineRecommendPlaylists { limit: ONLINE_PAGE_LIMIT },
            OnlineOp::DailySongs { refresh, .. } => RpcCommand::OnlineDailySongs { refresh },
            OnlineOp::PersonalFm { .. } => RpcCommand::OnlinePersonalFm,
            OnlineOp::LikedSongs => RpcCommand::OnlineLikedSongs,
            OnlineOp::SetSongLike { track_id, like } => RpcCommand::OnlineSetSongLike { track_id, like },
            OnlineOp::PlaylistCover { playlist_id, url, refresh } => RpcCommand::OnlinePlaylistCover { playlist_id, url, refresh },
            OnlineOp::Play { action, tracks, index, autoplay } => RpcCommand::OnlinePlay { action, tracks, index, autoplay },
            OnlineOp::ResolveAudio { track_id } => RpcCommand::OnlineResolveAudio { track_id, quality: None },
            OnlineOp::Lyrics { track_id, refresh } => RpcCommand::OnlineLyrics { track_id, refresh },
            OnlineOp::Cover { track_id, url, refresh } => RpcCommand::OnlineCover { track_id, url, refresh },
            OnlineOp::Download { track, .. } => RpcCommand::OnlineDownloadAudio { track, quality: None, include_cover: true, include_lyrics: true },
            OnlineOp::ClearCache => RpcCommand::OnlineClearCache,
            OnlineOp::ClearDownloads => RpcCommand::OnlineClearDownloads { confirm: true },
        }
    }

    /// Per-request response timeout used by the background worker.
    /// Aligned with the daemon's own budgets (L-2): transfers / cache sweeps
    /// get the long 300 s window, local state changes and logout 60 s, and
    /// catalogue / login requests 30 s — never the old short 12 s.
    pub fn timeout_secs(&self) -> u64 {
        match self {
            OnlineOp::Download { .. } | OnlineOp::ClearCache | OnlineOp::ClearDownloads => 300,
            OnlineOp::Status
            | OnlineOp::SetEnabled { .. }
            | OnlineOp::SetQuality { .. }
            | OnlineOp::SetPrefs { .. }
            | OnlineOp::Logout
            | OnlineOp::Play { .. }
            | OnlineOp::LoginQrCancel { .. }
            | OnlineOp::RecommendedPlaylists { .. }
            | OnlineOp::DailySongs { .. }
            | OnlineOp::PersonalFm { .. }
            | OnlineOp::LikedSongs
            | OnlineOp::SetSongLike { .. }
            | OnlineOp::PlaylistCover { .. } => 60,
            OnlineOp::Search { .. }
            | OnlineOp::UserPlaylists { .. }
            | OnlineOp::PlaylistDetail { .. }
            | OnlineOp::PlaylistTracks { .. }
            | OnlineOp::Album { .. }
            | OnlineOp::Artist { .. }
            | OnlineOp::ArtistSongs { .. }
            | OnlineOp::ArtistAlbums { .. }
            | OnlineOp::ResolveAudio { .. }
            | OnlineOp::Lyrics { .. }
            | OnlineOp::Cover { .. }
            | OnlineOp::LoginQrStart { .. }
            | OnlineOp::LoginQrPoll { .. }
            | OnlineOp::LoginEmail { .. }
            | OnlineOp::LoginPhoneSend { .. }
            | OnlineOp::LoginPhoneSubmit { .. }
            | OnlineOp::LoginCookie { .. } => 30,
        }
    }
}

/// Complete online UI state hanging off Model (Debug implemented manually
/// to avoid dumping queued operations that may carry login secrets).
pub struct OnlineState {
    /// True once online_status returned at least once.
    pub loaded: bool,
    pub status_loading: bool,
    pub status_error: Option<OnlineFailure>,
    pub enabled: bool,
    pub auth: OnlineAuthState,
    pub quality: OnlineQuality,
    pub worker_started: bool,
    pub cache_usage_bytes: u64,
    pub cache_max_mb: u64,
    pub cache_max_age_days: u64,
    pub clean_on_startup: bool,
    pub cache_directory: String,
    pub download_directory: String,
    pub download_transcode: String,
    pub add_to_library: bool,
    pub prefetch_next: bool,
    /// Unconfirmed preference changes written from settings (M-3). They win
    /// over daemon snapshots in `absorb_online_status` until the matching
    /// `OnlineSetPrefs` response confirms (or rejects) them.
    pub pending_prefetch_next: Option<bool>,
    pub pending_cache_max_mb: Option<u32>,
    pub pending_cache_max_age_days: Option<u32>,
    pub pending_clean_on_startup: Option<bool>,
    pub pending_add_to_library: Option<bool>,
    pub requests_sent: u64,
    /// Special quality tiers observed from real API responses (dynamic chips).
    pub observed_qualities: BTreeSet<OnlineQuality>,
    pub home: HomeState,
    pub search: SearchState,
    pub detail: Option<DetailState>,
    pub downloads: Vec<DownloadItem>,
    pub downloads_sel: usize,
    next_download_id: u64,
    pub track_online: HashMap<i64, TrackOnline>,
    pub cover_paths: HashMap<i64, String>,
    /// Cached local file path of each playlist cover (PlaylistCover result).
    pub playlist_cover_paths: HashMap<i64, String>,
    /// Decoded 24x24 RGB thumbnails of playlist covers.
    pub playlist_thumbs: HashMap<i64, PlaylistThumb>,
    /// Playlist ids with a PlaylistCover RPC in flight.
    pub playlist_cover_loading: HashSet<i64>,
    /// Playlist ids whose cover failed to download or decode (no auto retry).
    pub playlist_cover_failed: HashSet<i64>,
    pub lyrics_raw: HashMap<i64, OnlineLyricsDto>,
    pub lyrics_failed: HashSet<i64>,
    lyrics_loading: HashSet<i64>,
    cover_loading: HashSet<i64>,
    resolve_loading: HashSet<i64>,
    /// Remote tracks seen in catalog results (detail lookup from the queue).
    pub known_tracks: HashMap<i64, OnlineTrackDto>,
    /// Remote song id of the current status track (None for local tracks).
    pub current_remote: Option<i64>,
    /// Liked song ids for the signed-in account (`online_liked_songs`).
    pub liked_ids: HashSet<i64>,
    /// A `LikedSongs` request is in flight.
    pub liked_loading: bool,
    /// The liked-id snapshot has been loaded (or failed once); cleared on
    /// logout/expiry/account switch so the next session refetches.
    pub liked_loaded: bool,
    /// Desired liked state per track while a `SetSongLike` RPC is in flight.
    pub like_pending: HashMap<i64, bool>,
    /// Completed like mutations that overlapped an in-flight `LikedSongs`
    /// snapshot; re-applied when that snapshot arrives (and then cleared).
    liked_pending_overrides: HashMap<i64, bool>,
    pub outbox: Vec<OnlineRequest>,
    pending: HashMap<u64, OnlineOp>,
    next_op: u64,
    next_generation: u64,
}

impl fmt::Debug for OnlineState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnlineState")
            .field("loaded", &self.loaded)
            .field("enabled", &self.enabled)
            .field("auth", &self.auth)
            .field("home", &self.home)
            .field("search", &self.search)
            .field("downloads", &self.downloads.len())
            .field("playlist_thumbs", &self.playlist_thumbs.len())
            .field("outbox", &self.outbox.len())
            .finish()
    }
}

impl Default for OnlineState {
    fn default() -> Self {
        Self {
            loaded: false,
            status_loading: false,
            status_error: None,
            enabled: false,
            auth: OnlineAuthState::LoggedOut,
            quality: OnlineQuality::Hires,
            worker_started: false,
            cache_usage_bytes: 0,
            cache_max_mb: 2048,
            cache_max_age_days: 30,
            clean_on_startup: true,
            cache_directory: String::new(),
            download_directory: String::new(),
            download_transcode: "original".to_string(),
            add_to_library: false,
            prefetch_next: true,
            pending_prefetch_next: None,
            pending_cache_max_mb: None,
            pending_cache_max_age_days: None,
            pending_clean_on_startup: None,
            pending_add_to_library: None,
            requests_sent: 0,
            observed_qualities: BTreeSet::new(),
            home: HomeState::default(),
            search: SearchState::default(),
            detail: None,
            downloads: Vec::new(),
            downloads_sel: 0,
            next_download_id: 1,
            track_online: HashMap::new(),
            cover_paths: HashMap::new(),
            playlist_cover_paths: HashMap::new(),
            playlist_thumbs: HashMap::new(),
            playlist_cover_loading: HashSet::new(),
            playlist_cover_failed: HashSet::new(),
            lyrics_raw: HashMap::new(),
            lyrics_failed: HashSet::new(),
            lyrics_loading: HashSet::new(),
            cover_loading: HashSet::new(),
            resolve_loading: HashSet::new(),
            known_tracks: HashMap::new(),
            current_remote: None,
            liked_ids: HashSet::new(),
            liked_loading: false,
            liked_loaded: false,
            like_pending: HashMap::new(),
            liked_pending_overrides: HashMap::new(),
            outbox: Vec::new(),
            pending: HashMap::new(),
            next_op: 1,
            next_generation: 1,
        }
    }
}

impl OnlineState {
    pub fn enqueue(&mut self, op: OnlineOp) -> u64 {
        let id = self.next_op;
        self.next_op = self.next_op.wrapping_add(1).max(1);
        let timeout_secs = op.timeout_secs();
        self.pending.insert(id, op.clone());
        self.outbox.push(OnlineRequest { id, op, timeout_secs });
        id
    }

    pub fn new_generation(&mut self) -> u64 {
        let g = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        g
    }

    /// Clear pending preference guards whose requested value was confirmed or
    /// rejected by an OnlineSetPrefs response. A newer edit for the same field
    /// keeps its guard so a stale response cannot overwrite it.
    fn clear_pending_prefs(
        &mut self,
        prefetch_next: Option<bool>,
        cache_max_mb: Option<u32>,
        cache_max_age_days: Option<u32>,
        clean_on_startup: Option<bool>,
        add_to_library: Option<bool>,
    ) {
        if prefetch_next.is_some() && self.pending_prefetch_next == prefetch_next {
            self.pending_prefetch_next = None;
        }
        if cache_max_mb.is_some() && self.pending_cache_max_mb == cache_max_mb {
            self.pending_cache_max_mb = None;
        }
        if cache_max_age_days.is_some() && self.pending_cache_max_age_days == cache_max_age_days {
            self.pending_cache_max_age_days = None;
        }
        if clean_on_startup.is_some() && self.pending_clean_on_startup == clean_on_startup {
            self.pending_clean_on_startup = None;
        }
        if add_to_library.is_some() && self.pending_add_to_library == add_to_library {
            self.pending_add_to_library = None;
        }
    }

    pub fn logged_in(&self) -> bool {
        matches!(self.auth, OnlineAuthState::LoggedIn { .. })
    }

    pub fn expired(&self) -> bool {
        matches!(self.auth, OnlineAuthState::Expired { .. })
    }

    pub fn nickname(&self) -> Option<&str> {
        match &self.auth {
            OnlineAuthState::LoggedIn { account } | OnlineAuthState::Expired { account } => {
                account.nickname.as_deref().filter(|n| !n.trim().is_empty())
            }
            OnlineAuthState::LoggedOut => None,
        }
    }

    pub fn quality_options(&self, current: NeteaseQuality) -> Vec<OnlineQuality> {
        let mut out: Vec<OnlineQuality> = OnlineQuality::BASIC.to_vec();
        for q in &self.observed_qualities {
            if !out.contains(q) {
                out.push(*q);
            }
        }
        if let Some(cur) = OnlineQuality::parse_from_str(current.as_str()) {
            if !out.contains(&cur) {
                out.push(cur);
            }
        }
        out
    }

    pub fn observe_quality(&mut self, q: Option<OnlineQuality>) {
        if let Some(q) = q {
            if !OnlineQuality::BASIC.contains(&q) {
                self.observed_qualities.insert(q);
            }
        }
    }

    pub fn track_entry(&self, track_id: i64) -> Option<&TrackOnline> {
        self.track_online.get(&track_id)
    }

    fn track_entry_mut(&mut self, track_id: i64) -> &mut TrackOnline {
        self.track_online.entry(track_id).or_default()
    }

    pub fn active_download_count(&self) -> usize {
        self.downloads.iter().filter(|d| d.is_active()).count()
    }

    pub fn failed_download_count(&self) -> usize {
        self.downloads.iter().filter(|d| matches!(d.phase, DownloadPhase::Failed { .. })).count()
    }

    pub fn done_download_count(&self) -> usize {
        self.downloads.iter().filter(|d| matches!(d.phase, DownloadPhase::Done { .. })).count()
    }

    /// Home list row count for the current online shelf tab.
    pub fn home_row_count(&self) -> usize {
        match self.home.tab {
            ONLINE_TAB_RECOMMENDED => self.home.recommended.len(),
            ONLINE_TAB_DAILY | ONLINE_TAB_RADIO => 1,
            ONLINE_TAB_MINE => self.home.playlists.len(),
            _ => 0,
        }
    }

    /// Whether `id` is liked in the UI: an in-flight toggle's desired state
    /// wins over the last loaded `liked_ids` snapshot (optimistic display).
    pub fn song_liked(&self, id: i64) -> bool {
        match self.like_pending.get(&id) {
            Some(&desired) => desired,
            None => self.liked_ids.contains(&id),
        }
    }

    /// Whether a `SetSongLike` RPC for `id` is currently in flight.
    pub fn song_like_pending(&self, id: i64) -> bool {
        self.like_pending.contains_key(&id)
    }

    /// Drop cached liked-song state (logout / expiry / account switch / cache
    /// clear) so the next `online_ensure_liked_state` refetches for the new
    /// session.
    pub fn clear_liked_state(&mut self) {
        self.liked_ids.clear();
        self.liked_loading = false;
        self.liked_loaded = false;
        self.like_pending.clear();
        self.liked_pending_overrides.clear();
    }

    /// Drop every cached playlist cover path/thumbnail and retry marker.
    pub fn clear_playlist_covers(&mut self) {
        self.playlist_cover_paths.clear();
        self.playlist_thumbs.clear();
        self.playlist_cover_loading.clear();
        self.playlist_cover_failed.clear();
    }
}

/// Append or replace the NetEase cover query parameter (`param=512y512`).
/// Other query parameters and any fragment stay untouched. A higher resolution
/// thumbnail is requested because the stage renders playlist covers with Kitty
/// tile layers.
pub fn thumbnail_cover_url(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    let (before_frag, frag) = match url.find('#') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    };
    let (base, query) = match before_frag.find('?') {
        Some(i) => (&before_frag[..i], Some(&before_frag[i + 1..])),
        None => (before_frag, None),
    };
    let mut out = String::with_capacity(url.len() + 12);
    out.push_str(base);
    match query {
        None => out.push_str("?param=512y512"),
        Some(q) if q.is_empty() => out.push_str("?param=512y512"),
        Some(q) => {
            let parts: Vec<String> = q
                .split('&')
                .map(|part| {
                    if part == "param" || part.starts_with("param=") {
                        "param=512y512".to_string()
                    } else {
                        part.to_string()
                    }
                })
                .collect();
            let has_param = q.split('&').any(|part| part == "param" || part.starts_with("param="));
            out.push('?');
            out.push_str(&parts.join("&"));
            if !has_param {
                out.push_str("&param=512y512");
            }
        }
    }
    out.push_str(frag);
    out
}

/// Decode a cached playlist cover file into a small RGB thumbnail.
fn decode_playlist_thumb(path: &str) -> Option<PlaylistThumb> {
    let bytes = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let resized = img
        .resize_exact(
            PLAYLIST_THUMB_SIZE,
            PLAYLIST_THUMB_SIZE,
            image::imageops::FilterType::Triangle,
        )
        .to_rgb8();
    let (width, height) = resized.dimensions();
    let pixels: Vec<[u8; 3]> = resized.pixels().map(|p| [p[0], p[1], p[2]]).collect();
    if pixels.len() != (width as usize) * (height as usize) || width == 0 || height == 0 {
        return None;
    }
    Some(PlaylistThumb { width, height, pixels })
}

// ---------------------------------------------------------------------------
// Remote path / error helpers
// ---------------------------------------------------------------------------

/// NetEase song id of a remote path, if the path is one.
pub fn remote_song_id(path: &str) -> Option<i64> {
    netease_song_id(std::path::Path::new(path))
}

/// Source tag for the queue two-line row: 云 for remote tracks.
pub fn source_tag(lang: Lang, path: &str) -> &'static str {
    if remote_song_id(path).is_some() {
        tr(lang, "云", "C")
    } else {
        tr(lang, "本", "L")
    }
}

pub fn track_label(track: &OnlineTrackDto) -> String {
    if track.artists.is_empty() {
        track.album.as_ref().map(|a| a.name.clone()).unwrap_or_default()
    } else {
        track.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(" / ")
    }
}

/// Localised mapping of a client error into a user-facing failure.
pub fn failure_from_error(err: &ClientError, lang: Lang) -> OnlineFailure {
    let code = err.code().to_string();
    if let ClientError::Rpc(rpc) = err {
        let raw = format!("{} {}", rpc.message.to_ascii_lowercase(), code);
        let (cn, en, needs_login, not_enabled, retryable): (&'static str, &'static str, bool, bool, bool) = match rpc.code {
            ErrorCode::OnlineDisabled => (
                "在线音乐未启用 · 在设置 › 在线中启用",
                "Online music is off · enable it in Settings › Online",
                false, true, false,
            ),
            ErrorCode::OnlineAuth => {
                let expired = raw.contains("expired");
                if expired {
                    ("登录已过期 · 请重新登录", "Session expired · sign in again", true, false, false)
                } else if raw.contains("invalid account") || raw.contains("wrong account") {
                    ("账号或密码错误", "Wrong account or password", false, false, false)
                } else if raw.contains("cookie") {
                    ("Cookie 无效或已过期 · 请重新获取", "Invalid or expired cookie · get a fresh one", false, false, false)
                } else if raw.contains("captcha") || raw.contains("login rejected") {
                    ("登录未通过 · 请检查填写内容", "Sign-in was rejected · check the details", false, false, false)
                } else {
                    ("需要登录网易云音乐", "Sign in to NetEase Music", true, false, false)
                }
            }
            ErrorCode::OnlineOffline => (
                "网络不可用 · 请检查网络后重试",
                "Network unavailable · check your connection",
                false, false, true,
            ),
            ErrorCode::OnlineRateLimited => (
                "操作过于频繁 · 请稍后再试",
                "Too many requests · try again later",
                false, false, true,
            ),
            ErrorCode::OnlineRestricted => {
                let (cn, en) = if raw.contains("vip") {
                    ("需要网易云会员（VIP）", "VIP membership required")
                } else if raw.contains("copyright") {
                    ("版权受限 · 暂无可用音源", "Copyright restricted · no playable source")
                } else if raw.contains("region") {
                    ("当前地区不可播放", "Not available in this region")
                } else {
                    ("暂无可用音源", "No playable source")
                };
                (cn, en, false, false, false)
            }
            ErrorCode::OnlineUnsupported => {
                if raw.contains("aac") || raw.contains("transcode") {
                    ("AAC 256k 转码暂未支持 · 请用原始格式", "AAC 256k transcoding is not supported yet · use original", false, false, false)
                } else {
                    ("该内容暂不支持", "This content is not supported", false, false, false)
                }
            }
            ErrorCode::OnlineStorage => (
                "本地存储写入失败 · 检查磁盘与权限",
                "Local storage write failed · check disk and permissions",
                false, false, false,
            ),
            ErrorCode::OnlineInternal => (
                "在线服务暂时不可用 · 请稍后重试",
                "Online service unavailable · try again later",
                false, false, true,
            ),
            ErrorCode::InvalidArgument => (
                "填写内容有误 · 请检查后重试",
                "Invalid input · check and try again",
                false, false, false,
            ),
            ErrorCode::NotFound => ("没有找到该内容", "Not found", false, false, false),
            ErrorCode::InvalidState => (
                "操作进行中 · 请稍后再试",
                "Operation in progress · try again",
                false, false, true,
            ),
            _ => ("操作失败 · 请稍后重试", "Something went wrong · try again", false, false, false),
        };
        return OnlineFailure {
            code,
            message: tr_owned(lang, cn.to_string(), en.to_string()),
            needs_login,
            not_enabled,
            retryable,
        };
    }
    match err {
        ClientError::Timeout(_) => OnlineFailure {
            code,
            message: tr_owned(lang, "网络超时 · 请检查网络后重试".into(), "Request timed out · check your connection".into()),
            needs_login: false,
            not_enabled: false,
            retryable: true,
        },
        _ => OnlineFailure {
            code,
            message: tr_owned(lang, "无法连接到播放服务".into(), "Cannot reach the playback service".into()),
            needs_login: false,
            not_enabled: false,
            retryable: true,
        },
    }
}

/// Localised login failure text (credentials never echoed).
pub fn login_error_message(err: &ClientError, lang: Lang, tab: usize) -> String {
    if let ClientError::Rpc(rpc) = err {
        if rpc.code == ErrorCode::OnlineAuth {
            let raw = rpc.message.to_ascii_lowercase();
            let (cn, en): (&'static str, &'static str) = if raw.contains("invalid account") || raw.contains("wrong account") {
                ("账号或密码错误", "Wrong account or password")
            } else if raw.contains("cookie") {
                ("Cookie 无效或已过期 · 请重新获取", "Invalid or expired cookie · get a fresh one")
            } else if raw.contains("expired") {
                ("登录已过期 · 请重新登录", "Session expired · sign in again")
            } else if raw.contains("too many") || raw.contains("frequent") || raw.contains("rate") {
                ("操作过于频繁 · 请稍后再试", "Too many attempts · try again later")
            } else if tab == 2 {
                ("验证码或手机号有误 · 请检查后重试", "Wrong code or phone number · check and retry")
            } else {
                ("登录未通过 · 请检查填写内容", "Sign-in was rejected · check the details")
            };
            return tr_owned(lang, cn.to_string(), en.to_string());
        }
        if rpc.code == ErrorCode::OnlineRateLimited {
            return tr_owned(lang, "操作过于频繁 · 请稍后再试".into(), "Too many attempts · try again later".into());
        }
    }
    failure_from_error(err, lang).message
}

fn timestamp_year(ms: i64) -> Option<i64> {
    if ms <= 0 {
        return None;
    }
    Some(1970 + ms / 31_556_952_000)
}

/// Map an online_notice event into the centred error modal content.
pub fn error_modal_from_notice(ev: &OnlineNoticeEvent, lang: Lang, track_line: Option<String>) -> OnlineErrorModal {
    let code = ev.code.as_str();
    let (title_cn, title_en, reason_cn, reason_en) = match code {
        "vip_required" => (
            "需要会员 · 无法播放", "VIP required · cannot play",
            "这首歌需要网易云会员（VIP）才能播放。", "This track requires a NetEase VIP membership.",
        ),
        "copyright_restricted" => (
            "版权限制 · 无法播放", "Copyright restricted · cannot play",
            "在你的地区暂无版权（code 404 · 版权受限）。", "Unavailable in your region (code 404 · copyright restricted).",
        ),
        "region_restricted" => (
            "地区限制 · 无法播放", "Region restricted · cannot play",
            "当前地区无法播放这首歌。", "This track is not available in your region.",
        ),
        "login_required" | "login_expired" | "not_authenticated" => (
            "需要登录 · 无法播放", "Sign in required · cannot play",
            "登录状态已失效，请重新登录后再试。", "Your session is missing or expired; sign in again.",
        ),
        "offline" | "timeout" => (
            "网络不可用 · 无法播放", "Network unavailable · cannot play",
            "网络不可用或超时，稍后重试可能恢复。", "The network is unavailable or timed out; retry later.",
        ),
        "unsupported_format" | "not_implemented" => (
            "格式不支持 · 无法播放", "Unsupported format · cannot play",
            "当前音频格式暂不支持播放。", "This audio format is not supported.",
        ),
        "not_enabled" => (
            "在线音乐未启用", "Online music is off",
            "在线音乐未启用 · 在设置 › 在线中启用。", "Online music is off · enable it in Settings › Online.",
        ),
        "storage" | "io" => (
            "存储不可用 · 无法播放", "Storage unavailable · cannot play",
            "本地磁盘写入失败 · 检查磁盘空间与权限。", "Local disk write failed · check space and permissions.",
        ),
        "playback_error" => (
            "播放出错 · 无法播放", "Playback error · cannot play",
            "音频播放失败，队列项已保留。", "Audio playback failed; the queue entry is kept.",
        ),
        "rate_limited" => (
            "操作过于频繁 · 请稍后再试", "Too many requests",
            "在线服务请求过于频繁，稍后重试可能恢复。", "The online service is rate limiting requests.",
        ),
        "empty_url" | "unavailable" => (
            "暂无音源 · 无法播放", "No source · cannot play",
            "没有拿到可播放的音源。", "No playable stream was returned.",
        ),
        _ => (
            "在线播放出错", "Online playback error",
            "暂时无法播放这首歌，队列项已保留。", "This track cannot play right now; the queue entry is kept.",
        ),
    };
    let reminder = tr_owned(
        lang,
        "远程错误不会自动跳歌：队列项保留，可重试或手动切到下一首。".to_string(),
        "Remote errors never skip tracks: the queue entry stays; retry or move on manually.".to_string(),
    );
    OnlineErrorModal {
        title: tr_owned(lang, title_cn.into(), title_en.into()),
        track_line,
        reason: tr_owned(lang, reason_cn.into(), reason_en.into()),
        reminder,
        needs_login: ev.needs_login || matches!(code, "login_required" | "login_expired" | "not_authenticated"),
        retryable: ev.retryable,
        track_id: ev.track_id,
        code: ev.code.clone(),
    }
}

/// Whether an online_notice code should raise the centred error modal.
pub fn notice_opens_modal(ev: &OnlineNoticeEvent) -> bool {
    if ev.kind != NoticeKind::Error {
        return false;
    }
    ev.track_id.is_some()
        || matches!(
            ev.code.as_str(),
            "vip_required"
                | "copyright_restricted"
                | "region_restricted"
                | "login_required"
                | "login_expired"
                | "not_authenticated"
                | "offline"
                | "timeout"
                | "rate_limited"
                | "unsupported_format"
                | "not_implemented"
                | "not_enabled"
                | "empty_url"
                | "unavailable"
                | "playback_error"
                | "storage"
                | "io"
        )
}

/// Extract the requested / actual quality tiers from the daemon's sanitized
/// English quality fallback messages, e.g.
/// "requested lossless quality ... downgraded to cached exhigh quality" or
/// "requested lossless quality ...; service provided exhigh quality (downgraded)".
pub fn notice_quality_tiers(message: &str) -> (Option<String>, Option<String>) {
    let clean = |token: &str| -> String {
        token
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .to_ascii_lowercase()
    };
    let tokens: Vec<&str> = message.split_whitespace().collect();
    let mut requested: Option<String> = None;
    let mut actual: Option<String> = None;
    for (index, token) in tokens.iter().enumerate() {
        let key = token.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if key.eq_ignore_ascii_case("requested") {
            if let Some(next) = tokens.get(index + 1) {
                let value = clean(next);
                if !value.is_empty() {
                    requested = Some(value);
                }
            }
        } else if key.eq_ignore_ascii_case("cached") || key.eq_ignore_ascii_case("provided") {
            if let Some(next) = tokens.get(index + 1) {
                let value = clean(next);
                if !value.is_empty() {
                    actual = Some(value);
                }
            }
        }
    }
    (requested, actual)
}

/// Short localised toast text for an online_notice that does not open the modal.
/// Quality fallback / downgrade and config write failures are localised here
/// (the daemon's plain English text is never shown in the Chinese UI).
pub fn notice_toast_text(ev: &OnlineNoticeEvent, lang: Lang) -> String {
    match ev.code.as_str() {
        "config_write_failed" => tr_owned(
            lang,
            "在线设置未能写入配置 · 内存设置仍生效".into(),
            "Could not save online settings · kept in memory".into(),
        ),
        "quality_fallback" => {
            let (requested, actual) = notice_quality_tiers(&ev.message);
            match (requested, actual) {
                (Some(requested), Some(actual)) => tr_owned(
                    lang,
                    format!("音质不可用 · 请求 {requested} · 已回退缓存 {actual}"),
                    format!("Quality unavailable · requested {requested} · playing cached {actual}"),
                ),
                (None, Some(actual)) => tr_owned(
                    lang,
                    format!("音质不可用 · 已回退缓存 {actual}"),
                    format!("Quality unavailable · playing cached {actual}"),
                ),
                _ => tr_owned(
                    lang,
                    "音质不可用 · 已回退缓存音质".into(),
                    "Quality unavailable · playing cached quality".into(),
                ),
            }
        }
        "quality_downgraded" => {
            let (requested, actual) = notice_quality_tiers(&ev.message);
            match (requested, actual) {
                (Some(requested), Some(actual)) => tr_owned(
                    lang,
                    format!("音质已降级 · 请求 {requested} · 实际 {actual}"),
                    format!("Quality downgraded · requested {requested} · actual {actual}"),
                ),
                (None, Some(actual)) => tr_owned(
                    lang,
                    format!("音质已降级 · 实际 {actual}"),
                    format!("Quality downgraded · actual {actual}"),
                ),
                _ => tr_owned(
                    lang,
                    "音质已降级 · 服务返回了较低档位".into(),
                    "Quality downgraded · service returned a lower tier".into(),
                ),
            }
        }
        "storage" | "io" => tr_owned(lang, "本地存储写入失败 · 检查磁盘与权限".into(), "Local storage write failed · check disk and permissions".into()),
        "not_enabled" => tr_owned(lang, "在线音乐未启用 · 在设置 › 在线中启用".into(), "Online music is off · enable it in Settings › Online".into()),
        "login_expired" | "not_authenticated" | "login_required" => tr_owned(lang, "登录已失效 · 请重新登录".into(), "Session expired · sign in again".into()),
        "offline" | "timeout" => tr_owned(lang, "网络不可用 · 请稍后重试".into(), "Network unavailable · try again later".into()),
        "rate_limited" => tr_owned(lang, "操作过于频繁 · 请稍后再试".into(), "Too many requests · try again later".into()),
        _ => ev.message.clone(),
    }
}

/// Plain `Notice` events that merely mirror a structured `online_notice`
/// already handled by the UI (M-6). Matching by stable prefixes keeps the two
/// channels from raising duplicate toasts without relying on timing.
pub fn plain_notice_is_duplicate(message: &str) -> bool {
    message.starts_with("online playback unavailable")
        || message.starts_with("online playback failed:")
        || (message.starts_with("requested ") && message.contains(" quality"))
        || message.starts_with("could not write online settings to config.toml")
}

/// Confirmation body for "download all" (M-4): the second line follows the
/// current `providers.netease.download.add_to_library` switch.
pub fn download_confirm_body(model: &Model, title: &str, count: usize) -> Vec<String> {
    let lang = model.lang;
    let add_to_library = model.cfg.providers.netease.download.add_to_library;
    let second = if add_to_library {
        tr_owned(
            lang,
            "VIP、加密或不支持项会跳过并说明原因 · 下载完成后加入本地曲库".into(),
            "VIP, encrypted or unsupported tracks are skipped with a reason · added to the local library after download".into(),
        )
    } else {
        tr_owned(
            lang,
            "VIP、加密或不支持项会跳过并说明原因 · 不自动加入曲库".into(),
            "VIP, encrypted or unsupported tracks are skipped with a reason · not added to the library".into(),
        )
    };
    vec![
        tr_owned(
            lang,
            format!("下载《{title}》中的 {count} 首到 ~/Music/ymp/downloads/。"),
            format!("Download {count} tracks from \"{title}\" to ~/Music/ymp/downloads/."),
        ),
        second,
    ]
}

// ---------------------------------------------------------------------------
// Model-level online transitions
// ---------------------------------------------------------------------------

/// Whether two auth states represent the same signed-in account. Liked-song
/// state survives matching status refreshes and is cleared on any transition
/// to/from signed-out, expiry or a different account.
fn same_liked_account(a: &OnlineAuthState, b: &OnlineAuthState) -> bool {
    match (a, b) {
        (OnlineAuthState::LoggedOut, OnlineAuthState::LoggedOut) => true,
        (
            OnlineAuthState::LoggedIn { account: a },
            OnlineAuthState::LoggedIn { account: b },
        ) => a.uid == b.uid,
        _ => false,
    }
}

impl Model {
    // ---- bootstrap -------------------------------------------------------

    /// Read-only status fetch; never starts the online worker or network.
    /// Caller decides when the user has shown intent (source switch, settings,
    /// downloads sheet, login). Deduplicated while loading/loaded.
    pub fn online_ensure_status(&mut self) {
        if self.online.loaded || self.online.status_loading {
            return;
        }
        self.online.status_loading = true;
        self.online.enqueue(OnlineOp::Status);
    }

    /// Force a read-only status refresh (used when opening the downloads
    /// sheet / cache settings so usage and login state are current).
    pub fn online_refresh_status(&mut self) {
        if self.online.status_loading {
            return;
        }
        self.online.status_loading = true;
        self.online.enqueue(OnlineOp::Status);
    }

    /// Called when the user switches to the online source or opens an online
    /// surface. Lazy: does nothing on local-only startup.
    pub fn online_bootstrap(&mut self, now: Instant) {
        self.online_ensure_status();
        if self.online.loaded {
            self.online_maybe_load_home(now);
        }
    }

    fn online_maybe_load_home(&mut self, now: Instant) {
        if !self.online.loaded || !self.online.enabled {
            return;
        }
        match self.online.home.tab {
            ONLINE_TAB_RECOMMENDED => {
                if !self.online.home.rec_loaded && !self.online.home.rec_loading {
                    self.online_refresh_recommended(now);
                }
            }
            ONLINE_TAB_MINE => {
                if self.online.logged_in() && !self.online.home.loaded_once && !self.online.home.loading {
                    self.online_refresh_home(false, now);
                }
            }
            _ => {}
        }
    }

    /// Request the home playlist page (false = reload first page, true = next).
    pub fn online_refresh_home(&mut self, more: bool, _now: Instant) {
        if !self.online.logged_in() {
            return;
        }
        if more && (self.online.home.loading || !self.online.home.has_more) {
            return;
        }
        let gen = if more {
            self.online.home.generation
        } else {
            let g = self.online.new_generation();
            self.online.home.generation = g;
            self.online.home.error = None;
            self.online.home.loaded_once = false;
            self.online.playlist_cover_failed.clear();
            g
        };
        let offset = if more { self.online.home.playlists.len() as u32 } else { 0 };
        self.online.home.loading = true;
        self.online.enqueue(OnlineOp::UserPlaylists { offset, generation: gen });
        self.mark_dirty();
    }

    /// Enter a detail page: creates the state, starts the RPC. The caller
    /// pushes/replaces Overlay::OnlineDetail. Daily/Radio need a signed-in
    /// account; callers open the login modal instead when signed out.
    pub fn online_open_detail(&mut self, kind: DetailKind, _now: Instant) {
        let lang = self.lang;
        if matches!(kind, DetailKind::Daily | DetailKind::Radio) && !self.online.logged_in() {
            return;
        }
        let gen = self.online.new_generation();
        let mut state = DetailState::new(kind.clone(), gen);
        match &kind {
            DetailKind::Daily => {
                state.title = tr_owned(lang, "每日推荐".into(), "Daily picks".into());
                state.subtitle = tr_owned(lang, "每日 6:00 更新".into(), "Updated daily at 6:00".into());
                state.meta = tr_owned(lang, "加载中…".into(), "Loading…".into());
                state.has_more = false;
            }
            DetailKind::Radio => {
                state.title = tr_owned(lang, "私人漫游".into(), "Personal radio".into());
                state.subtitle = tr_owned(lang, "持续推荐 · 越听越准".into(), "Endless recommendations".into());
                state.meta = tr_owned(lang, "加载中…".into(), "Loading…".into());
                state.has_more = false;
            }
            _ => {}
        }
        self.online.detail = Some(state);
        match kind {
            DetailKind::Playlist { id } => {
                self.online.enqueue(OnlineOp::PlaylistDetail { id, generation: gen });
            }
            DetailKind::Album { id } => {
                self.online.enqueue(OnlineOp::Album { id, generation: gen });
            }
            DetailKind::Artist { id } => {
                self.online.enqueue(OnlineOp::Artist { id, generation: gen });
            }
            DetailKind::Daily => {
                self.online.enqueue(OnlineOp::DailySongs { refresh: false, generation: gen });
            }
            DetailKind::Radio => {
                self.online.enqueue(OnlineOp::PersonalFm { generation: gen });
            }
        }
        self.mark_dirty();
    }

    pub fn online_close_detail(&mut self) {
        if self.online.detail.take().is_some() {
            let _ = self.online.new_generation();
            self.mark_dirty();
        }
    }

    // ---- login modal actions --------------------------------------------

    fn login_view(&mut self) -> Option<&mut LoginState> {
        match self.overlays.top_mut() {
            Some(Overlay::Login(login)) => Some(login),
            _ => None,
        }
    }

    /// Start/refresh the QR login (r / choosing the QR tab).
    pub fn login_start_qr(&mut self, _now: Instant) {
        let (generation, old_key) = match self.login_view() {
            Some(login) => {
                login.qr_generation = login.qr_generation.wrapping_add(1);
                let old = login.qr_key.take();
                login.qr_phase = QrPhase::Loading;
                login.qr_grid = None;
                login.qr_poll_due = None;
                login.qr_poll_inflight = false;
                login.error = None;
                login.info = None;
                (login.qr_generation, old)
            }
            None => return,
        };
        if old_key.is_some() {
            self.online.enqueue(OnlineOp::LoginQrCancel { key: old_key });
        }
        self.online.enqueue(OnlineOp::LoginQrStart { generation });
        self.mark_dirty();
    }

    pub fn login_select_tab(&mut self, tab: usize, now: Instant) {
        let tab = tab.min(3);
        let current = match self.login_view() {
            Some(login) => login.tab,
            None => return,
        };
        if current == tab {
            if tab == 0 {
                let start = match self.login_view() {
                    Some(login) => matches!(login.qr_phase, QrPhase::Idle | QrPhase::Error | QrPhase::Expired),
                    None => false,
                };
                if start {
                    self.login_start_qr(now);
                }
            }
            return;
        }
        let mut cancel_key = None;
        let start_qr = if let Some(login) = self.login_view() {
            if current == 0 && tab != 0 {
                // Leaving the QR tab stops polling and forgets the pending session.
                cancel_key = login.qr_key.take();
                login.qr_generation = login.qr_generation.wrapping_add(1);
                login.qr_phase = QrPhase::Idle;
                login.qr_grid = None;
                login.qr_poll_due = None;
                login.qr_poll_inflight = false;
            }
            login.tab = tab;
            login.focus = 0;
            login.error = None;
            login.info = None;
            tab == 0
        } else {
            false
        };
        if let Some(key) = cancel_key {
            self.online.enqueue(OnlineOp::LoginQrCancel { key: Some(key) });
        }
        if start_qr {
            self.login_start_qr(now);
        }
        self.mark_dirty();
    }

    pub fn login_cycle_tab(&mut self, dir: i32, now: Instant) {
        let tab = match self.login_view() {
            Some(login) => login.tab,
            None => return,
        };
        let next = (tab as i32 + dir).rem_euclid(4) as usize;
        self.login_select_tab(next, now);
    }

    pub fn login_focus_move(&mut self, delta: i32) {
        if let Some(login) = self.login_view() {
            let count = login.field_count().max(1) as i32;
            login.focus = (login.focus as i32 + delta).rem_euclid(count) as usize;
            login.error = None;
        }
        self.mark_dirty();
    }

    pub fn login_submit(&mut self, _now: Instant) {
        let tab = match self.login_view() {
            Some(login) => login.tab,
            None => return,
        };
        match tab {
            1 => self.login_submit_email(),
            2 => self.login_submit_sms(),
            3 => self.login_submit_cookie(),
            _ => {}
        }
    }

    pub fn login_submit_email(&mut self) {
        let lang = self.lang;
        let Some(login) = self.login_view() else { return };
        let email = login.email.trim().to_string();
        let password = login.password.clone();
        if email.is_empty() {
            login.error = Some(tr_owned(lang, "请输入邮箱或账号".into(), "Enter your email or account".into()));
            login.focus = 0;
            self.mark_dirty();
            return;
        }
        if !email.contains('@') && !email.chars().all(|c| c.is_ascii_digit()) {
            login.error = Some(tr_owned(lang, "邮箱格式有误 · 请检查后重试".into(), "Check the email address".into()));
            login.focus = 0;
            self.mark_dirty();
            return;
        }
        if password.is_empty() {
            login.error = Some(tr_owned(lang, "请输入密码".into(), "Enter your password".into()));
            login.focus = 1;
            self.mark_dirty();
            return;
        }
        if login.submit_busy {
            login.error = Some(tr_owned(lang, "正在提交…".into(), "Submitting…".into()));
            self.mark_dirty();
            return;
        }
        login.qr_generation = login.qr_generation.wrapping_add(1);
        let gen = login.qr_generation;
        login.submit_busy = true;
        login.busy = true;
        login.error = None;
        login.info = None;
        self.online.enqueue(OnlineOp::LoginEmail { email, password: SecretString::new(password), generation: gen });
        self.mark_dirty();
    }

    pub fn login_send_sms(&mut self, now: Instant) {
        let lang = self.lang;
        let Some(login) = self.login_view() else { return };
        if login.sms_busy {
            return;
        }
        if let Some(left) = login.cooldown_remaining(now) {
            login.error = Some(tr_owned(lang, format!("验证码已发送 · {left}s 后可重发"), format!("Code sent · resend in {left}s")));
            self.mark_dirty();
            return;
        }
        let phone: String = login.phone.chars().filter(|c| !c.is_whitespace()).collect();
        let country = if login.country.trim().is_empty() { "86".to_string() } else { login.country.trim().to_string() };
        if phone.is_empty() {
            login.error = Some(tr_owned(lang, "请输入手机号".into(), "Enter your phone number".into()));
            login.focus = 1;
            self.mark_dirty();
            return;
        }
        if phone.len() < 6 || !phone.chars().all(|c| c.is_ascii_digit()) {
            login.error = Some(tr_owned(lang, "手机号格式有误 · 请检查后重试".into(), "Check the phone number".into()));
            login.focus = 1;
            self.mark_dirty();
            return;
        }
        login.sms_busy = true;
        login.busy = true;
        login.error = None;
        login.info = Some(tr_owned(lang, "正在发送验证码…".into(), "Sending code…".into()));
        login.qr_generation = login.qr_generation.wrapping_add(1);
        let gen = login.qr_generation;
        self.online.enqueue(OnlineOp::LoginPhoneSend { phone: SecretString::new(phone), country, generation: gen });
        self.mark_dirty();
    }

    pub fn login_submit_sms(&mut self) {
        let lang = self.lang;
        let Some(login) = self.login_view() else { return };
        let phone: String = login.phone.chars().filter(|c| !c.is_whitespace()).collect();
        let captcha = login.captcha.trim().to_string();
        let country = if login.country.trim().is_empty() { "86".to_string() } else { login.country.trim().to_string() };
        if phone.is_empty() {
            login.error = Some(tr_owned(lang, "请输入手机号".into(), "Enter your phone number".into()));
            login.focus = 1;
            self.mark_dirty();
            return;
        }
        if phone.len() < 6 || !phone.chars().all(|c| c.is_ascii_digit()) {
            login.error = Some(tr_owned(lang, "手机号格式有误 · 请检查后重试".into(), "Check the phone number".into()));
            login.focus = 1;
            self.mark_dirty();
            return;
        }
        if captcha.is_empty() {
            login.error = Some(tr_owned(lang, "请输入验证码".into(), "Enter the verification code".into()));
            login.focus = 2;
            self.mark_dirty();
            return;
        }
        if login.submit_busy {
            login.error = Some(tr_owned(lang, "正在提交…".into(), "Submitting…".into()));
            self.mark_dirty();
            return;
        }
        login.qr_generation = login.qr_generation.wrapping_add(1);
        let gen = login.qr_generation;
        login.submit_busy = true;
        login.busy = true;
        login.error = None;
        login.info = None;
        self.online.enqueue(OnlineOp::LoginPhoneSubmit {
            phone: SecretString::new(phone),
            captcha: SecretString::new(captcha),
            country,
            generation: gen,
        });
        self.mark_dirty();
    }

    pub fn login_submit_cookie(&mut self) {
        let lang = self.lang;
        let Some(login) = self.login_view() else { return };
        let cookie: String = login.cookie.chars().filter(|c| !c.is_whitespace()).collect();
        if cookie.is_empty() {
            login.error = Some(tr_owned(lang, "请粘贴 Cookie".into(), "Paste the cookie".into()));
            self.mark_dirty();
            return;
        }
        if cookie.len() < 8 || !cookie.contains('=') {
            login.error = Some(tr_owned(lang, "Cookie 格式有误 · 请检查后重试".into(), "Check the cookie format".into()));
            self.mark_dirty();
            return;
        }
        if login.submit_busy {
            login.error = Some(tr_owned(lang, "正在提交…".into(), "Submitting…".into()));
            self.mark_dirty();
            return;
        }
        login.qr_generation = login.qr_generation.wrapping_add(1);
        let gen = login.qr_generation;
        login.submit_busy = true;
        login.busy = true;
        login.error = None;
        login.info = None;
        self.online.enqueue(OnlineOp::LoginCookie { cookie: SecretString::new(cookie), generation: gen });
        self.mark_dirty();
    }

    // ---- online actions (enqueue only) ----------------------------------

    pub fn online_play_tracks(&mut self, action: OnlineQueueAction, tracks: Vec<OnlineTrackDto>, index: Option<usize>, now: Instant) {
        let lang = self.lang;
        let tracks: Vec<OnlineTrackDto> = tracks.into_iter().filter(|t| t.id > 0).collect();
        if tracks.is_empty() {
            self.push_toast(NoticeKind::Info, tr_owned(lang, "没有可播放的曲目".into(), "Nothing to play".into()), now);
            return;
        }
        for t in &tracks {
            self.online.known_tracks.insert(t.id, t.clone());
        }
        let index = index.map(|i| i.min(tracks.len().saturating_sub(1)));
        let action_label = match action {
            OnlineQueueAction::Replace => tr(lang, "开始播放", "Playing"),
            OnlineQueueAction::Next => tr(lang, "已设为下一首", "Queued next"),
            OnlineQueueAction::Append => tr(lang, "已加入队尾", "Added to queue"),
        };
        let message = match action {
            OnlineQueueAction::Replace => action_label.to_string(),
            _ => format!("{action_label} · {}", tracks.len()),
        };
        self.push_toast(NoticeKind::Info, message, now);
        self.online.enqueue(OnlineOp::Play { action, tracks, index, autoplay: true });
        self.mark_dirty();
    }

    /// Queue a single track next (e) or at the tail (a).
    pub fn online_queue_track(&mut self, track: &OnlineTrackDto, next: bool, now: Instant) {
        let action = if next { OnlineQueueAction::Next } else { OnlineQueueAction::Append };
        self.online_play_tracks(action, vec![track.clone()], None, now);
    }

    /// Start downloading a batch of tracks (confirmed by the UI first).
    pub fn online_start_downloads(&mut self, tracks: Vec<OnlineTrackDto>, now: Instant) {
        let lang = self.lang;
        let mut added = 0usize;
        let mut skipped = 0usize;
        for track in tracks {
            if track.id <= 0 {
                continue;
            }
            let existing = self.online.downloads.iter().position(|d| d.track.id == track.id);
            if let Some(idx) = existing {
                let retry = matches!(self.online.downloads[idx].phase, DownloadPhase::Failed { retryable: true, .. });
                if !retry {
                    skipped += 1;
                    continue;
                }
                let item_id = self.online.downloads[idx].id;
                self.online.downloads[idx].phase = DownloadPhase::Queued;
                self.online.known_tracks.insert(track.id, track.clone());
                self.online.enqueue(OnlineOp::Download { item_id, track });
                added += 1;
                continue;
            }
            let item_id = self.online.next_download_id;
            self.online.next_download_id = self.online.next_download_id.wrapping_add(1).max(1);
            self.online.known_tracks.insert(track.id, track.clone());
            self.online.downloads.push(DownloadItem { id: item_id, track: track.clone(), phase: DownloadPhase::Queued });
            self.online.enqueue(OnlineOp::Download { item_id, track });
            added += 1;
        }
        if added > 0 {
            self.push_toast(
                NoticeKind::Info,
                tr_owned(lang, format!("已加入下载队列 · {added} 首"), format!("Queued for download · {added}")),
                now,
            );
        } else if skipped > 0 {
            self.push_toast(
                NoticeKind::Info,
                tr_owned(lang, "所选曲目已在下载队列或已下载".into(), "Already queued or downloaded".into()),
                now,
            );
        }
    }

    pub fn online_retry_failed_downloads(&mut self, now: Instant) {
        let lang = self.lang;
        let mut jobs: Vec<(u64, OnlineTrackDto)> = Vec::new();
        for item in self.online.downloads.iter_mut() {
            if matches!(item.phase, DownloadPhase::Failed { retryable: true, .. }) {
                item.phase = DownloadPhase::Queued;
                jobs.push((item.id, item.track.clone()));
            }
        }
        if jobs.is_empty() {
            self.push_toast(NoticeKind::Info, tr_owned(lang, "没有可重试的下载".into(), "Nothing to retry".into()), now);
        } else {
            let n = jobs.len();
            for (item_id, track) in jobs {
                self.online.enqueue(OnlineOp::Download { item_id, track });
            }
            self.push_toast(NoticeKind::Info, tr_owned(lang, format!("正在重试 {n} 项下载"), format!("Retrying {n} downloads")), now);
        }
        self.mark_dirty();
    }

    pub fn online_retry_download_item(&mut self, index: usize, now: Instant) {
        let lang = self.lang;
        let mut needs_login = false;
        let mut job: Option<(u64, OnlineTrackDto)> = None;
        if let Some(item) = self.online.downloads.get_mut(index) {
            if let DownloadPhase::Failed { retryable, needs_login: nl, .. } = &item.phase {
                if *retryable {
                    item.phase = DownloadPhase::Queued;
                    job = Some((item.id, item.track.clone()));
                } else if *nl {
                    needs_login = true;
                }
            }
        }
        if let Some((item_id, track)) = job {
            self.online.enqueue(OnlineOp::Download { item_id, track });
            self.mark_dirty();
        } else if needs_login {
            let mut login = LoginState::new();
            login.qr_generation = self.online.new_generation();
            self.open_overlay(Overlay::Login(login), now);
            self.mark_dirty();
        } else {
            self.push_toast(NoticeKind::Info, tr_owned(lang, "该项无法重试".into(), "This item cannot be retried".into()), now);
        }
    }

    pub fn online_clean_cache(&mut self, now: Instant) {
        let lang = self.lang;
        self.online.enqueue(OnlineOp::ClearCache);
        self.push_toast(NoticeKind::Info, tr_owned(lang, "正在清理在线缓存…".into(), "Cleaning online cache…".into()), now);
    }

    pub fn online_clean_downloads(&mut self, now: Instant) {
        let lang = self.lang;
        self.online.enqueue(OnlineOp::ClearDownloads);
        self.push_toast(NoticeKind::Info, tr_owned(lang, "正在清理下载…".into(), "Cleaning downloads…".into()), now);
    }

    pub fn online_set_enabled(&mut self, enabled: bool, now: Instant) {
        let lang = self.lang;
        self.cfg.providers.netease.enabled = enabled;
        self.online.enqueue(OnlineOp::SetEnabled { enabled });
        self.push_toast(
            NoticeKind::Info,
            if enabled {
                tr_owned(lang, "网易云音乐已启用".into(), "NetEase Music enabled".into())
            } else {
                tr_owned(lang, "网易云音乐已停用".into(), "NetEase Music disabled".into())
            },
            now,
        );
        self.mark_dirty();
    }

    pub fn online_set_quality(&mut self, quality: OnlineQuality, now: Instant) {
        let lang = self.lang;
        if let Some(q) = NeteaseQuality::parse(quality.as_str()) {
            self.cfg.providers.netease.quality = q;
        }
        self.online.enqueue(OnlineOp::SetQuality { quality });
        self.push_toast(NoticeKind::Info, format!("{} · {}", tr(lang, "音质", "Quality"), quality.as_str()), now);
        self.mark_dirty();
    }

    /// Fetch the signed-in user's liked-song ids once for the current online
    /// session. Safe to call every frame: deduplicated by `liked_loading` and
    /// `liked_loaded`, and requires login plus a remote current track.
    pub fn online_ensure_liked_state(&mut self) {
        if !self.online.logged_in()
            || self.online.current_remote.is_none()
            || self.online.liked_loaded
            || self.online.liked_loading
        {
            return;
        }
        self.online.liked_loading = true;
        self.online.enqueue(OnlineOp::LikedSongs);
        self.mark_dirty();
    }

    /// Reset the liked snapshot so the next `online_ensure_liked_state` (for
    /// example after stage `R`) triggers a fresh `online_liked_songs` request.
    pub fn online_retry_liked_state(&mut self) {
        self.online.liked_loaded = false;
        self.online.liked_loading = false;
        self.mark_dirty();
    }

    /// Toggle the like state of the current remote track.
    ///
    /// Optimistic: the desired state is stored in `like_pending` immediately
    /// (`song_liked` reflects it) and confirmed/rolled back by the
    /// `SetSongLike` result. Duplicate toggles are ignored while in flight.
    pub fn online_toggle_current_like(&mut self, now: Instant) {
        let lang = self.lang;
        let Some(id) = self.online.current_remote else {
            self.push_toast(
                NoticeKind::Info,
                tr_owned(
                    lang,
                    "仅网易云曲目支持收藏".into(),
                    "Liking works for NetEase tracks".into(),
                ),
                now,
            );
            return;
        };
        if !self.online.logged_in() {
            self.push_toast(
                NoticeKind::Warning,
                tr_owned(
                    lang,
                    "请先登录网易云".into(),
                    "Sign in to NetEase first".into(),
                ),
                now,
            );
            return;
        }
        if self.online.like_pending.contains_key(&id) {
            return;
        }
        let desired = !self.online.song_liked(id);
        self.online.like_pending.insert(id, desired);
        self.online.enqueue(OnlineOp::SetSongLike {
            track_id: id,
            like: desired,
        });
        self.mark_dirty();
    }

    /// Push runtime preference changes (settings › online / cache / playback)
    /// to the daemon through `online_set_prefs` (M-3). Only the changed field
    /// is `Some`; the local TUI value is kept optimistically until the returned
    /// status confirms it, so `absorb_online_status` never rolls it back.
    pub fn online_set_prefs(
        &mut self,
        prefetch_next: Option<bool>,
        cache_max_mb: Option<u32>,
        cache_max_age_days: Option<u32>,
        clean_on_startup: Option<bool>,
        add_to_library: Option<bool>,
    ) {
        if let Some(v) = prefetch_next {
            self.online.prefetch_next = v;
            self.online.pending_prefetch_next = Some(v);
        }
        if let Some(v) = cache_max_mb {
            self.online.cache_max_mb = v as u64;
            self.online.pending_cache_max_mb = Some(v);
        }
        if let Some(v) = cache_max_age_days {
            self.online.cache_max_age_days = v as u64;
            self.online.pending_cache_max_age_days = Some(v);
        }
        if let Some(v) = clean_on_startup {
            self.online.clean_on_startup = v;
            self.online.pending_clean_on_startup = Some(v);
        }
        if let Some(v) = add_to_library {
            self.online.add_to_library = v;
            self.online.pending_add_to_library = Some(v);
        }
        self.online.enqueue(OnlineOp::SetPrefs {
            prefetch_next,
            cache_max_mb,
            cache_max_age_days,
            clean_on_startup,
            add_to_library,
        });
        self.mark_dirty();
    }

    pub fn online_logout(&mut self, now: Instant) {
        let lang = self.lang;
        self.online.enqueue(OnlineOp::Logout);
        self.push_toast(NoticeKind::Info, tr_owned(lang, "正在退出登录…".into(), "Signing out…".into()), now);
        self.mark_dirty();
    }

    /// Request lyrics for a remote track (deduplicated; refresh forces a
    /// re-fetch). Results populate model.lyrics when still current.
    pub fn online_request_lyrics(&mut self, track_id: i64, refresh: bool) {
        if !refresh
            && (self.online.lyrics_raw.contains_key(&track_id)
                || self.online.lyrics_loading.contains(&track_id)
                || self.online.lyrics_failed.contains(&track_id))
        {
            return;
        }
        if refresh {
            self.online.lyrics_raw.remove(&track_id);
            self.online.lyrics_failed.remove(&track_id);
        }
        self.online.lyrics_loading.insert(track_id);
        self.online.enqueue(OnlineOp::Lyrics { track_id, refresh });
    }

    /// Request the cached cover path for a remote track (deduplicated).
    pub fn online_request_cover(&mut self, track_id: i64, url: Option<String>, refresh: bool) {
        if !refresh && (self.online.cover_paths.contains_key(&track_id) || self.online.cover_loading.contains(&track_id)) {
            return;
        }
        if refresh {
            self.online.cover_paths.remove(&track_id);
        }
        self.online.cover_loading.insert(track_id);
        self.online.enqueue(OnlineOp::Cover { track_id, url, refresh });
    }

    fn online_request_resolve(&mut self, track_id: i64) {
        if self.online.resolve_loading.contains(&track_id)
            || self.online.track_entry(track_id).map(|t| t.resolved.is_some()).unwrap_or(false)
        {
            return;
        }
        self.online.resolve_loading.insert(track_id);
        self.online.enqueue(OnlineOp::ResolveAudio { track_id });
    }

    fn current_remote_id(&self) -> Option<i64> {
        self.status
            .as_ref()
            .and_then(|s| s.track.as_ref())
            .and_then(|t| remote_song_id(&t.path))
    }

    /// Hook called when the current playback track changes. For remote tracks
    /// it lazily asks for lyrics, cover and resolved audio metadata.
    pub fn online_on_track_changed(&mut self, _now: Instant) {
        let remote = self.current_remote_id();
        let prev = self.online.current_remote;
        self.online.current_remote = remote;
        let Some(id) = remote else {
            if prev.is_some() {
                self.reload_lyrics();
            }
            return;
        };
        if prev == Some(id) {
            return;
        }
        if let Some(raw) = self.online.lyrics_raw.get(&id).cloned() {
            self.apply_online_lyrics(id, &raw);
        } else if self.online.lyrics_failed.contains(&id) {
            self.lyrics = crate::core::lyrics::Lyrics::empty(self.cfg.lyrics.offset_ms);
            self.lyrics_path = Some(format!("online:{id}"));
        } else {
            self.lyrics = crate::core::lyrics::Lyrics::empty(self.cfg.lyrics.offset_ms);
            self.lyrics_path = Some(format!("online:{id}"));
            self.online_request_lyrics(id, false);
        }
        let cover_url = self.online.known_tracks.get(&id).and_then(|t| t.cover_url.clone());
        self.online_request_cover(id, cover_url, false);
        self.online_request_resolve(id);
        self.dirty = true;
    }

    fn apply_online_lyrics(&mut self, track_id: i64, raw: &OnlineLyricsDto) {
        let parsed = crate::core::lyrics::parse_online_lyrics(
            raw.lrc.as_deref(),
            raw.yrc.as_deref(),
            raw.tlyric.as_deref(),
            raw.ytlrc.as_deref(),
        );
        self.lyrics = parsed.with_user_offset(self.cfg.lyrics.offset_ms);
        self.lyrics_path = Some(format!("online:{track_id}"));
        self.dirty = true;
    }

    // ---- status / auth ---------------------------------------------------

    fn absorb_online_status(&mut self, s: OnlineStatusDto) {
        self.online.loaded = true;
        self.online.status_loading = false;
        self.online.status_error = None;
        self.online.enabled = s.enabled;
        let prev_auth = self.online.auth.clone();
        let next_auth = s.auth.state.clone();
        if !same_liked_account(&prev_auth, &next_auth) {
            self.online.clear_liked_state();
        }
        self.online.auth = next_auth;
        self.online.quality = s.quality;
        self.online.worker_started = s.worker_started;
        // Local preference edits that have not been confirmed by an
        // OnlineSetPrefs response win over an older daemon snapshot (M-3):
        // a Status requested before the edit must never roll the TUI back.
        let prefetch_next = self.online.pending_prefetch_next.unwrap_or(s.prefetch_next);
        let cache_max_mb = self
            .online
            .pending_cache_max_mb
            .map(|v| v as u64)
            .unwrap_or(s.cache_max_mb);
        let cache_max_age_days = self
            .online
            .pending_cache_max_age_days
            .map(|v| v as u64)
            .unwrap_or(s.cache_max_age_days);
        let clean_on_startup = self.online.pending_clean_on_startup.unwrap_or(s.clean_on_startup);
        let add_to_library = self.online.pending_add_to_library.unwrap_or(s.add_to_library);
        self.online.prefetch_next = prefetch_next;
        self.online.cache_directory = s.cache_directory.clone();
        self.online.cache_max_mb = cache_max_mb;
        self.online.cache_max_age_days = cache_max_age_days;
        self.online.clean_on_startup = clean_on_startup;
        self.online.download_directory = s.download_directory.clone();
        self.online.download_transcode = s.download_transcode.clone();
        self.online.add_to_library = add_to_library;
        self.online.cache_usage_bytes = s.cache_usage_bytes;
        self.online.requests_sent = s.requests_sent;
        self.cfg.providers.netease.enabled = s.enabled;
        if let Some(q) = NeteaseQuality::parse(s.quality.as_str()) {
            self.cfg.providers.netease.quality = q;
        }
        self.cfg.providers.netease.cache.max_size_mb = cache_max_mb.min(u32::MAX as u64) as u32;
        self.cfg.providers.netease.cache.max_age_days = cache_max_age_days.min(u32::MAX as u64) as u32;
        self.cfg.providers.netease.cache.clean_on_startup = clean_on_startup;
        if !s.cache_directory.is_empty() {
            self.cfg.providers.netease.cache.directory = s.cache_directory;
        }
        if !s.download_directory.is_empty() {
            self.cfg.providers.netease.download.directory = s.download_directory;
        }
        if let Some(t) = crate::config::DownloadTranscode::parse(&s.download_transcode) {
            self.cfg.providers.netease.download.transcode = t;
        }
        self.cfg.providers.netease.download.add_to_library = add_to_library;
        self.cfg.playback.prefetch_next = prefetch_next;
        self.dirty = true;
    }

    /// Apply an auth snapshot from the daemon (event or login result).
    pub fn apply_online_auth(&mut self, snapshot: OnlineAuthSnapshotDto, now: Instant) {
        let lang = self.lang;
        let was_logged_in = self.online.logged_in();
        let was_auth = self.online.auth.clone();
        let changed = was_auth != snapshot.state || self.online.enabled != snapshot.enabled;
        let same_account = same_liked_account(&was_auth, &snapshot.state);
        self.online.enabled = snapshot.enabled;
        self.cfg.providers.netease.enabled = snapshot.enabled;
        let signed_in = matches!(snapshot.state, OnlineAuthState::LoggedIn { .. });
        self.online.auth = snapshot.state.clone();
        if !same_account || !signed_in {
            // Logout / expiry always drop liked state, even when the previous
            // snapshot was already LoggedOut; login and account switches clear
            // so the new session refetches.
            self.online.clear_liked_state();
        }

        match &snapshot.state {
            OnlineAuthState::LoggedIn { account } => {
                if matches!(self.overlays.top(), Some(Overlay::Login(_))) {
                    let key = if let Some(Overlay::Login(login)) = self.overlays.top_mut() {
                        let key = login.qr_key.take();
                        login.wipe_secrets();
                        key
                    } else {
                        None
                    };
                    if key.is_some() {
                        self.online.enqueue(OnlineOp::LoginQrCancel { key });
                    }
                    let _ = self.close_overlay(now);
                }
                let name = account.nickname.clone().filter(|n| !n.trim().is_empty());
                if !was_logged_in {
                    let message = match name {
                        Some(name) => tr_owned(lang, format!("已登录 · {name}"), format!("Signed in · {name}")),
                        None => tr_owned(lang, "已登录网易云音乐".into(), "Signed in to NetEase Music".into()),
                    };
                    self.push_toast(NoticeKind::Info, message, now);
                    self.online.home.error = None;
                    self.online.home.loaded_once = false;
                    self.online.home.loading = false;
                    self.online.home.sel = 0;
                    self.online.home.offset = 0;
                    let gen = self.online.new_generation();
                    self.online.home.generation = gen;
                    self.online.home.playlists.clear();
                    self.online.home.has_more = false;
                    // Daily / radio pages are account-bound: drop them on sign-in.
                    let stale_daily = matches!(&self.online.detail, Some(d) if matches!(d.kind, DetailKind::Daily | DetailKind::Radio));
                    if stale_daily {
                        self.online.detail = None;
                        let _ = self.online.new_generation();
                        while matches!(self.overlays.top(), Some(Overlay::OnlineDetail)) {
                            let _ = self.close_overlay(now);
                        }
                    }
                    if self.online.home.tab == ONLINE_TAB_MINE {
                        self.online_refresh_home(false, now);
                    } else if self.online.home.tab == ONLINE_TAB_RECOMMENDED && self.online.enabled {
                        self.online_refresh_recommended(now);
                    }
                    if self.online.search.submitted_once && !self.online.search.submitted.is_empty() {
                        self.online_search_submit(now);
                    }
                }
            }
            OnlineAuthState::Expired { .. } => {
                if matches!(self.overlays.top(), Some(Overlay::Login(_))) {
                    let key = if let Some(Overlay::Login(login)) = self.overlays.top_mut() {
                        let key = login.qr_key.take();
                        login.wipe_secrets();
                        key
                    } else {
                        None
                    };
                    if key.is_some() {
                        self.online.enqueue(OnlineOp::LoginQrCancel { key });
                    }
                    let _ = self.close_overlay(now);
                }
                if self.online.home.loading {
                    self.online.home.loading = false;
                    let gen = self.online.new_generation();
                    self.online.home.generation = gen;
                }
                self.online.playlist_cover_loading.clear();
                if changed {
                    self.push_toast(NoticeKind::Warning, tr_owned(lang, "登录已过期 · 请重新登录".into(), "Session expired · sign in again".into()), now);
                }
            }
            OnlineAuthState::LoggedOut => {
                let gen = self.online.new_generation();
                self.online.home.generation = gen;
                self.online.home.playlists.clear();
                self.online.home.loaded_once = false;
                self.online.home.loading = false;
                self.online.home.has_more = false;
                self.online.home.total = None;
                self.online.home.sel = 0;
                self.online.home.offset = 0;
                self.online.home.error = None;
                self.online.home.recommended.clear();
                self.online.home.rec_loading = false;
                self.online.home.rec_loaded = false;
                self.online.home.rec_error = None;
                let rgen = self.online.new_generation();
                self.online.home.rec_generation = rgen;
                self.online.clear_playlist_covers();
                let sgen = self.online.new_generation();
                self.online.search.generation = sgen;
                self.online.search.loading = false;
                self.online.search.songs.clear();
                self.online.search.albums.clear();
                self.online.search.artists.clear();
                self.online.search.playlists.clear();
                self.online.search.has_more = false;
                self.online.search.error = None;
                self.online.search.submitted_once = false;
                self.online.search.submitted.clear();
                self.online.search.sel = 0;
                self.online.detail = None;
                while matches!(self.overlays.top(), Some(Overlay::OnlineDetail)) {
                    let _ = self.close_overlay(now);
                }
                if was_logged_in || matches!(was_auth, OnlineAuthState::Expired { .. }) {
                    self.push_toast(NoticeKind::Info, tr_owned(lang, "已退出登录".into(), "Signed out".into()), now);
                }
            }
        }
        self.dirty = true;
    }

    // ---- daemon events ---------------------------------------------------

    pub fn apply_online_progress(&mut self, ev: OnlineProgressEvent, _now: Instant) {
        match ev.kind {
            OnlineTransferKind::CacheAudio => {
                let done = ev.stage == OnlineTransferStage::Done;
                let entry = self.online.track_entry_mut(ev.track_id);
                if done {
                    entry.progress = None;
                    entry.cached = true;
                    entry.failure = None;
                } else {
                    entry.progress = Some(TransferInfo {
                        kind: ev.kind,
                        stage: ev.stage,
                        bytes_done: ev.bytes_done,
                        bytes_total: ev.bytes_total,
                    });
                    if ev.stage == OnlineTransferStage::Resolving {
                        entry.failure = None;
                    }
                }
            }
            OnlineTransferKind::DownloadAudio => {
                if let Some(item) = self.online.downloads.iter_mut().find(|d| d.track.id == ev.track_id && d.is_active()) {
                    let prev_total = match &item.phase {
                        DownloadPhase::Running { total, .. } => *total,
                        _ => None,
                    };
                    item.phase = DownloadPhase::Running { bytes_done: ev.bytes_done, total: ev.bytes_total.or(prev_total) };
                }
            }
            OnlineTransferKind::Cover => {}
        }
        self.dirty = true;
    }

    pub fn apply_online_notice(&mut self, ev: OnlineNoticeEvent, now: Instant) {
        let lang = self.lang;
        if ev.kind == NoticeKind::Error {
            if let Some(tid) = ev.track_id {
                let failure = OnlineFailure {
                    code: ev.code.clone(),
                    message: notice_toast_text(&ev, lang),
                    needs_login: ev.needs_login,
                    not_enabled: ev.code == "not_enabled",
                    retryable: ev.retryable,
                };
                let entry = self.online.track_entry_mut(tid);
                entry.failure = Some(failure);
                entry.progress = None;
            }
            if notice_opens_modal(&ev) {
                let track_id = ev.track_id;
                let track_line = track_id.map(|tid| {
                    let (title, artist) = self
                        .queue
                        .items
                        .iter()
                        .find(|e| remote_song_id(&e.track.path) == Some(tid))
                        .map(|e| (e.track.title.clone(), e.track.artist.clone()))
                        .or_else(|| {
                            self.status
                                .as_ref()
                                .and_then(|s| s.track.as_ref())
                                .filter(|t| remote_song_id(&t.path) == Some(tid))
                                .map(|t| (t.title.clone(), t.artist.clone()))
                        })
                        .unwrap_or_else(|| (format!("#{tid}"), String::new()));
                    if artist.is_empty() {
                        tr_owned(lang, format!("《{title}》（网易云 id {tid}）"), format!("\"{title}\" (NetEase id {tid})"))
                    } else {
                        tr_owned(
                            lang,
                            format!("《{title}》— {artist}（网易云 id {tid}）"),
                            format!("\"{title}\" — {artist} (NetEase id {tid})"),
                        )
                    }
                });
                let modal = error_modal_from_notice(&ev, lang, track_line);
                let duplicate = matches!(self.overlays.top(), Some(Overlay::OnlineError(m)) if *m == modal);
                if !duplicate {
                    self.push_overlay(Overlay::OnlineError(modal), now);
                }
            } else {
                let text = notice_toast_text(&ev, lang);
                if ev.code == "storage" || ev.code == "io" || ev.code == "config_write_failed" {
                    self.set_banner(text.clone(), now);
                }
                self.push_toast(ev.kind, text, now);
            }
        } else {
            let text = notice_toast_text(&ev, lang);
            self.push_toast(ev.kind, text, now);
        }
        self.dirty = true;
    }

    // ---- search actions --------------------------------------------------

    pub fn online_search_clear(&mut self) {
        let gen = self.online.new_generation();
        let s = &mut self.online.search;
        s.generation = gen;
        s.query.clear();
        s.submitted.clear();
        s.submitted_once = false;
        s.loading = false;
        s.error = None;
        s.songs.clear();
        s.albums.clear();
        s.artists.clear();
        s.playlists.clear();
        s.total = None;
        s.has_more = false;
        s.offset = 0;
        s.sel = 0;
        s.view_offset = 0;
        self.dirty = true;
    }

    /// Submit the online search query (or reload on scope/query change).
    pub fn online_search_submit(&mut self, _now: Instant) {
        let query = self.online.search.query.trim().to_string();
        let kind = self.online.search.kind;
        let lang = self.lang;
        if query.is_empty() {
            let gen = self.online.new_generation();
            let s = &mut self.online.search;
            s.generation = gen;
            s.submitted.clear();
            s.submitted_once = false;
            s.loading = false;
            s.error = None;
            s.songs.clear();
            s.albums.clear();
            s.artists.clear();
            s.playlists.clear();
            s.total = None;
            s.has_more = false;
            s.offset = 0;
            s.sel = 0;
            s.view_offset = 0;
            self.dirty = true;
            return;
        }
        if self.online.loaded && !self.online.enabled {
            let gen = self.online.new_generation();
            let s = &mut self.online.search;
            s.generation = gen;
            s.loading = false;
            s.submitted = query;
            s.submitted_once = true;
            s.error = Some(OnlineFailure::generic(lang, "在线音乐未启用 · 在设置 › 在线中启用", "Online music is off · enable it in Settings › Online"));
            s.songs.clear();
            s.albums.clear();
            s.artists.clear();
            s.playlists.clear();
            s.has_more = false;
            self.dirty = true;
            return;
        }
        let gen = self.online.new_generation();
        {
            let s = &mut self.online.search;
            s.generation = gen;
            s.query = query.clone();
            s.submitted = query.clone();
            s.submitted_once = true;
            s.loading = true;
            s.error = None;
            s.songs.clear();
            s.albums.clear();
            s.artists.clear();
            s.playlists.clear();
            s.total = None;
            s.has_more = false;
            s.offset = 0;
            s.sel = 0;
            s.view_offset = 0;
        }
        self.online.enqueue(OnlineOp::Search { query, kind, offset: 0, generation: gen });
        self.dirty = true;
    }

    pub fn online_search_load_more(&mut self) {
        let s = &self.online.search;
        if s.loading || !s.has_more || s.submitted.is_empty() {
            return;
        }
        let query = s.submitted.clone();
        let kind = s.kind;
        let offset = s.offset;
        let gen = s.generation;
        let s = &mut self.online.search;
        s.loading = true;
        s.error = None;
        self.online.enqueue(OnlineOp::Search { query, kind, offset, generation: gen });
        self.dirty = true;
    }

    /// Change online search scope and rerun the query if one was submitted.
    pub fn online_search_set_kind(&mut self, kind: OnlineSearchKind, now: Instant) {
        let already = self.online.search.kind == kind;
        self.online.search.kind = kind;
        self.online.search.sel = 0;
        self.online.search.view_offset = 0;
        if !already || self.online.search.submitted_once {
            self.online_search_submit(now);
        } else {
            self.dirty = true;
        }
    }

    // ---- detail actions --------------------------------------------------

    pub fn online_detail_load_more(&mut self) {
        let Some(detail) = self.online.detail.as_ref() else { return };
        let (kind, gen) = (detail.kind.clone(), detail.generation);
        if detail.on_albums_page() {
            if detail.albums_loading || !detail.albums_has_more {
                return;
            }
            let offset = detail.albums_next_offset;
            if let Some(d) = self.online.detail.as_mut() {
                d.albums_loading = true;
            }
            if let DetailKind::Artist { id } = kind {
                self.online.enqueue(OnlineOp::ArtistAlbums { id, offset, generation: gen });
            }
        } else {
            if detail.loading_more || !detail.has_more || detail.loading {
                return;
            }
            let offset = detail.next_offset;
            if let Some(d) = self.online.detail.as_mut() {
                d.loading_more = true;
            }
            match kind {
                DetailKind::Playlist { id } => {
                    self.online.enqueue(OnlineOp::PlaylistTracks { id, offset, generation: gen });
                }
                DetailKind::Artist { id } => {
                    self.online.enqueue(OnlineOp::ArtistSongs { id, offset, generation: gen });
                }
                DetailKind::Album { .. } | DetailKind::Daily | DetailKind::Radio => {}
            }
        }
        self.dirty = true;
    }

    pub fn online_detail_reload(&mut self, now: Instant) {
        let kind = match self.online.detail.as_ref() {
            Some(d) => d.kind.clone(),
            None => return,
        };
        self.online_open_detail(kind, now);
    }

    pub fn online_detail_toggle_sub_page(&mut self) {
        let Some(detail) = self.online.detail.as_mut() else { return };
        if !detail.kind.is_artist() {
            return;
        }
        detail.sub_page = if detail.sub_page == 0 { 1 } else { 0 };
        detail.sel = 0;
        detail.view_offset = 0;
        self.dirty = true;
    }

    // ---- apply results ---------------------------------------------------

    /// Apply the result of one outbox request. Unknown / stale ids are ignored.
    pub fn apply_online_result(&mut self, id: u64, result: Result<RpcResult, ClientError>, now: Instant) {
        let Some(op) = self.online.pending.remove(&id) else {
            return;
        };
        let lang = self.lang;
        match op {
            OnlineOp::Status => {
                self.online.status_loading = false;
                match result {
                    Ok(RpcResult::OnlineStatus(s)) => {
                        let logged_in = matches!(s.auth.state, OnlineAuthState::LoggedIn { .. });
                        self.absorb_online_status(s);
                        // Recommendations load for guests too; MINE only when signed in.
                        self.online_maybe_load_home(now);
                        if logged_in
                            && self.online.search.submitted_once
                            && !self.online.search.submitted.is_empty()
                            && self.online.search.error.is_some()
                        {
                            self.online_search_submit(now);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        self.online.loaded = true;
                        self.online.status_error = Some(failure_from_error(&e, lang));
                    }
                }
                self.dirty = true;
            }
            OnlineOp::SetEnabled { enabled } => match result {
                Ok(RpcResult::OnlineStatus(s)) => {
                    let logged_in = matches!(s.auth.state, OnlineAuthState::LoggedIn { .. });
                    self.absorb_online_status(s);
                    if enabled {
                        if logged_in && self.online.home.tab == ONLINE_TAB_MINE {
                            self.online_refresh_home(false, now);
                        } else {
                            self.online_maybe_load_home(now);
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    let msg = failure_from_error(&e, lang).message;
                    self.push_toast(NoticeKind::Error, msg.clone(), now);
                    self.set_banner(msg, now);
                    self.cfg.providers.netease.enabled = !enabled;
                    self.online.enabled = !enabled;
                }
            },
            OnlineOp::SetQuality { .. } => match result {
                Ok(RpcResult::OnlineStatus(s)) => self.absorb_online_status(s),
                Ok(_) => {}
                Err(e) => {
                    let msg = failure_from_error(&e, lang).message;
                    self.push_toast(NoticeKind::Error, msg, now);
                }
            },
            OnlineOp::SetPrefs { prefetch_next, cache_max_mb, cache_max_age_days, clean_on_startup, add_to_library } => {
                match result {
                    Ok(RpcResult::OnlineStatus(s)) => {
                        self.online.clear_pending_prefs(
                            prefetch_next,
                            cache_max_mb,
                            cache_max_age_days,
                            clean_on_startup,
                            add_to_library,
                        );
                        self.absorb_online_status(s);
                        self.push_toast(
                            NoticeKind::Info,
                            tr_owned(lang, "在线设置已生效".into(), "Online settings applied".into()),
                            now,
                        );
                    }
                    Ok(_) => {
                        self.online.clear_pending_prefs(
                            prefetch_next,
                            cache_max_mb,
                            cache_max_age_days,
                            clean_on_startup,
                            add_to_library,
                        );
                    }
                    Err(e) => {
                        self.online.clear_pending_prefs(
                            prefetch_next,
                            cache_max_mb,
                            cache_max_age_days,
                            clean_on_startup,
                            add_to_library,
                        );
                        let msg = failure_from_error(&e, lang).message;
                        self.push_toast(NoticeKind::Error, msg, now);
                    }
                }
                self.dirty = true;
            },
            OnlineOp::Logout => match result {
                Ok(RpcResult::OnlineAuth(auth)) => self.apply_online_auth(auth, now),
                Ok(_) => {}
                Err(e) => {
                    let msg = failure_from_error(&e, lang).message;
                    self.push_toast(NoticeKind::Error, msg, now);
                }
            },
            OnlineOp::LoginQrStart { generation } => {
                match result {
                    Ok(RpcResult::OnlineLoginQrStart(dto)) => {
                        if let Some(login) = self.login_view() {
                            if login.tab == 0 && login.qr_generation == generation {
                                login.qr_key = Some(SecretString::new(dto.key.clone()));
                                login.qr_grid = Some(QrGrid::from_dto(&dto.matrix));
                                login.qr_phase = QrPhase::WaitingScan;
                                login.qr_poll_due = Some(now + QR_POLL_INTERVAL);
                                login.qr_poll_inflight = false;
                                login.error = None;
                                login.info = None;
                            }
                        }
                        let _ = &dto.url;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(login) = self.login_view() {
                            if login.tab == 0 && login.qr_generation == generation {
                                login.qr_phase = QrPhase::Error;
                                login.qr_poll_due = None;
                                login.error = Some(failure_from_error(&e, lang).message);
                            }
                        }
                    }
                }
                self.dirty = true;
            }
            OnlineOp::LoginQrPoll { generation, .. } => {
                match result {
                    Ok(RpcResult::OnlineLoginQrPoll(poll)) => self.apply_qr_poll(generation, poll, now),
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(login) = self.login_view() {
                            if login.tab == 0 && login.qr_generation == generation && !matches!(login.qr_phase, QrPhase::Done) {
                                login.qr_poll_inflight = false;
                                login.error = Some(failure_from_error(&e, lang).message);
                                login.qr_poll_due = Some(now + Duration::from_secs(3));
                            }
                        }
                    }
                }
                self.dirty = true;
            }
            OnlineOp::LoginQrCancel { .. } => {}
            OnlineOp::LoginEmail { generation, .. }
            | OnlineOp::LoginPhoneSubmit { generation, .. }
            | OnlineOp::LoginCookie { generation, .. } => {
                match result {
                    Ok(RpcResult::OnlineAuth(auth)) => {
                        // A stale success from a previous modal / submit must not
                        // close or overwrite the current login modal (L-3).
                        let current = match self.login_view() {
                            Some(login) if login.qr_generation == generation => {
                                login.submit_busy = false;
                                login.busy = false;
                                true
                            }
                            _ => false,
                        };
                        if current {
                            self.apply_online_auth(auth, now);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(login) = self.login_view() {
                            if login.qr_generation == generation {
                                login.submit_busy = false;
                                login.busy = false;
                                login.error = Some(login_error_message(&e, lang, login.tab));
                            }
                        }
                    }
                }
                self.dirty = true;
            }
            OnlineOp::LoginPhoneSend { generation, .. } => {
                match result {
                    Ok(RpcResult::Ack { .. }) => {
                        if let Some(login) = self.login_view() {
                            if login.qr_generation == generation {
                                login.sms_busy = false;
                                login.busy = false;
                                login.sms_cooldown_until = Some(now + SMS_COOLDOWN);
                                login.sms_last_shown = None;
                                login.error = None;
                                login.info = Some(tr_owned(lang, "验证码已发送 · 查收短信".into(), "Code sent · check your messages".into()));
                                login.focus = 2;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(login) = self.login_view() {
                            if login.qr_generation == generation {
                                login.sms_busy = false;
                                login.busy = false;
                                login.error = Some(login_error_message(&e, lang, 2));
                                login.info = None;
                            }
                        }
                    }
                }
                self.dirty = true;
            }
            OnlineOp::Search { kind, offset, generation, .. } => {
                self.apply_search_result(kind, offset, generation, result, now);
            }
            OnlineOp::UserPlaylists { offset, generation } => {
                self.apply_user_playlists_result(offset, generation, result, now);
            }
            OnlineOp::PlaylistDetail { id, generation } => {
                self.apply_playlist_detail_result(id, generation, result);
            }
            OnlineOp::PlaylistTracks { id, offset, generation } => {
                self.apply_playlist_tracks_result(id, offset, generation, result);
            }
            OnlineOp::Album { id, generation } => {
                self.apply_album_result(id, generation, result);
            }
            OnlineOp::Artist { id, generation } => {
                self.apply_artist_result(id, generation, result, now);
            }
            OnlineOp::ArtistSongs { id, offset, generation } => {
                self.apply_artist_songs_result(id, offset, generation, result);
            }
            OnlineOp::ArtistAlbums { id, offset, generation } => {
                self.apply_artist_albums_result(id, offset, generation, result);
            }
            OnlineOp::RecommendedPlaylists { generation } => {
                self.apply_recommended_playlists_result(generation, result);
            }
            OnlineOp::DailySongs { generation, .. } => {
                self.apply_daily_or_radio_result(DetailKind::Daily, generation, result);
            }
            OnlineOp::PersonalFm { generation } => {
                self.apply_daily_or_radio_result(DetailKind::Radio, generation, result);
            }
            OnlineOp::LikedSongs => {
                self.online.liked_loading = false;
                self.online.liked_loaded = true;
                match result {
                    Ok(RpcResult::OnlineLikedSongs(dto)) => {
                        let mut ids: HashSet<i64> = dto.ids.into_iter().collect();
                        // Re-apply like mutations that completed while this
                        // snapshot was in flight, plus still-pending intents,
                        // so an older snapshot never clobbers newer state.
                        for (track_id, liked) in self.online.liked_pending_overrides.drain() {
                            if liked {
                                ids.insert(track_id);
                            } else {
                                ids.remove(&track_id);
                            }
                        }
                        for (&track_id, &liked) in &self.online.like_pending {
                            if liked {
                                ids.insert(track_id);
                            } else {
                                ids.remove(&track_id);
                            }
                        }
                        self.online.liked_ids = ids;
                    }
                    Ok(_) => {
                        self.online.liked_pending_overrides.clear();
                    }
                    Err(_) => {
                        // Silent: keep the empty/old set; stage R or a later
                        // ensure can retry without a toast on every track.
                        self.online.liked_pending_overrides.clear();
                    }
                }
                self.dirty = true;
            }
            OnlineOp::SetSongLike { track_id, .. } => {
                self.online.like_pending.remove(&track_id);
                match result {
                    Ok(RpcResult::OnlineSongLike(dto)) => {
                        let liked = dto.liked;
                        if liked {
                            self.online.liked_ids.insert(track_id);
                        } else {
                            self.online.liked_ids.remove(&track_id);
                        }
                        if self.online.liked_loading {
                            self.online.liked_pending_overrides.insert(track_id, liked);
                        } else {
                            self.online.liked_loaded = true;
                        }
                        self.push_toast(
                            NoticeKind::Info,
                            if liked {
                                tr_owned(lang, "已收藏".into(), "Added to liked".into())
                            } else {
                                tr_owned(lang, "已取消收藏".into(), "Removed from liked".into())
                            },
                            now,
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let msg = failure_from_error(&e, lang).message;
                        self.push_toast(
                            NoticeKind::Warning,
                            tr_owned(
                                lang,
                                format!("收藏操作失败：{msg}"),
                                format!("Could not update like: {msg}"),
                            ),
                            now,
                        );
                    }
                }
                self.dirty = true;
            }
            OnlineOp::PlaylistCover { playlist_id, .. } => {
                self.apply_playlist_cover_result(playlist_id, result);
            }
            OnlineOp::Play { action, .. } => {
                match result {
                    Ok(RpcResult::OnlineQueue(_)) => {
                        let _ = action;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let msg = failure_from_error(&e, lang).message;
                        self.push_toast(NoticeKind::Error, msg.clone(), now);
                        if matches!(e, ClientError::Rpc(_)) {
                            self.set_banner(msg, now);
                        }
                    }
                }
                self.dirty = true;
            }
            OnlineOp::ResolveAudio { track_id } => {
                self.online.resolve_loading.remove(&track_id);
                if let Ok(RpcResult::OnlineAudio(audio)) = result {
                    self.online.observe_quality(audio.actual_quality);
                    self.online.observe_quality(Some(audio.requested));
                    let entry = self.online.track_entry_mut(track_id);
                    entry.resolved = Some(ResolvedInfo {
                        requested: audio.requested,
                        actual: audio.actual_quality,
                        level: audio.level,
                        file_type: audio.file_type,
                        br: audio.br,
                        downgraded: audio.downgraded,
                        trial: audio.trial,
                    });
                }
                self.dirty = true;
            }
            OnlineOp::Lyrics { track_id, refresh } => {
                self.online.lyrics_loading.remove(&track_id);
                match result {
                    Ok(RpcResult::OnlineLyrics(dto)) => {
                        self.online.lyrics_failed.remove(&track_id);
                        self.online.lyrics_raw.insert(track_id, dto.clone());
                        if self.online.current_remote == Some(track_id) || self.current_remote_id() == Some(track_id) {
                            let _ = refresh;
                            self.apply_online_lyrics(track_id, &dto);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        self.online.lyrics_failed.insert(track_id);
                        if self.current_remote_id() == Some(track_id) {
                            self.lyrics = crate::core::lyrics::Lyrics::empty(self.cfg.lyrics.offset_ms);
                            self.lyrics_path = Some(format!("online:{track_id}"));
                        }
                    }
                }
                self.dirty = true;
            }
            OnlineOp::Cover { track_id, .. } => {
                self.online.cover_loading.remove(&track_id);
                if let Ok(RpcResult::OnlineCover(cover)) = result {
                    self.apply_cover_result(track_id, cover);
                }
                self.dirty = true;
            }
            OnlineOp::Download { item_id, .. } => {
                match result {
                    Ok(RpcResult::OnlineDownload(dto)) => self.apply_download_result(item_id, dto, now),
                    Ok(_) => {}
                    Err(e) => {
                        let failure = failure_from_error(&e, lang);
                        self.mark_download_failed(item_id, failure, now);
                    }
                }
                self.dirty = true;
            }
            OnlineOp::ClearCache => {
                match result {
                    Ok(RpcResult::OnlineCacheReport(report)) => {
                        self.online.clear_liked_state();
                        self.apply_cache_report(report, true, now);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let msg = failure_from_error(&e, lang).message;
                        self.push_toast(NoticeKind::Error, msg, now);
                    }
                }
                self.dirty = true;
            }
            OnlineOp::ClearDownloads => {
                match result {
                    Ok(RpcResult::OnlineDownloadsCleared(report)) => {
                        self.online.downloads.retain(|d| !matches!(d.phase, DownloadPhase::Done { .. }));
                        if self.online.downloads_sel >= self.online.downloads.len() {
                            self.online.downloads_sel = self.online.downloads.len().saturating_sub(1);
                        }
                        self.apply_cache_report(report, false, now);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let msg = failure_from_error(&e, lang).message;
                        self.push_toast(NoticeKind::Error, msg, now);
                    }
                }
                self.dirty = true;
            }
        }
    }

    fn apply_qr_poll(&mut self, generation: u64, poll: OnlineLoginQrPollDto, now: Instant) {
        let lang = self.lang;
        let mut authorized_auth: Option<OnlineAuthSnapshotDto> = None;
        let mut authorized = false;
        let mut cancel_key: Option<SecretString> = None;
        if let Some(login) = self.login_view() {
            if login.tab != 0 || login.qr_generation != generation || matches!(login.qr_phase, QrPhase::Done) {
                return;
            }
            login.qr_poll_inflight = false;
            match poll.state {
                OnlineQrPollState::Expired => {
                    // Expired session: forget the pending key on the daemon too (L-4).
                    cancel_key = login.qr_key.take();
                    login.qr_phase = QrPhase::Expired;
                    login.qr_poll_due = None;
                    login.error = None;
                }
                OnlineQrPollState::WaitingScan => {
                    login.qr_phase = QrPhase::WaitingScan;
                    login.qr_poll_due = Some(now + QR_POLL_INTERVAL);
                    login.error = None;
                }
                OnlineQrPollState::WaitingConfirm => {
                    login.qr_phase = QrPhase::WaitingConfirm;
                    login.qr_poll_due = Some(now + QR_POLL_INTERVAL);
                    login.error = None;
                }
                OnlineQrPollState::Authorized => {
                    login.qr_phase = QrPhase::Done;
                    login.qr_poll_due = None;
                    login.qr_key = None;
                    authorized = true;
                    authorized_auth = poll.auth.clone();
                }
                OnlineQrPollState::Unknown(code) => {
                    cancel_key = login.qr_key.take();
                    login.qr_phase = QrPhase::Error;
                    login.qr_poll_due = None;
                    login.error = Some(if code == 402 || code == 403 {
                        tr_owned(lang, "操作过于频繁 · 请稍后刷新二维码".into(), "Too many scans · refresh the code later".into())
                    } else {
                        tr_owned(lang, format!("扫码状态异常（{code}）· r 刷新"), format!("Unexpected scan state ({code}) · r to refresh"))
                    });
                }
            }
        } else {
            return;
        }
        if let Some(key) = cancel_key {
            self.online.enqueue(OnlineOp::LoginQrCancel { key: Some(key) });
        }
        if authorized {
            if let Some(auth) = authorized_auth {
                self.apply_online_auth(auth, now);
            } else {
                self.online.loaded = false;
                self.online_ensure_status();
                if let Some(Overlay::Login(login)) = self.overlays.top_mut() {
                    login.wipe_secrets();
                }
                let _ = self.close_overlay(now);
                self.push_toast(NoticeKind::Info, tr_owned(lang, "已登录网易云音乐".into(), "Signed in to NetEase Music".into()), now);
            }
        }
        self.dirty = true;
    }

    fn apply_search_result(&mut self, kind: OnlineSearchKind, offset: u32, generation: u64, result: Result<RpcResult, ClientError>, _now: Instant) {
        let lang = self.lang;
        if generation != self.online.search.generation {
            return;
        }
        let first = offset == 0;
        let mut error: Option<OnlineFailure> = None;
        match result {
            Ok(RpcResult::OnlineSearch(dto)) => match dto {
                OnlineSearchResultDto::Songs(page) if kind == OnlineSearchKind::Song => {
                    for t in &page.items {
                        self.online.known_tracks.insert(t.id, t.clone());
                    }
                    let s = &mut self.online.search;
                    if first {
                        s.songs.clear();
                    }
                    for t in page.items {
                        if !s.songs.iter().any(|x| x.id == t.id) {
                            s.songs.push(t);
                        }
                    }
                    s.total = page.total;
                    s.has_more = page.has_more;
                    s.offset = s.songs.len() as u32;
                }
                OnlineSearchResultDto::Albums(page) if kind == OnlineSearchKind::Album => {
                    let s = &mut self.online.search;
                    if first {
                        s.albums.clear();
                    }
                    for a in page.items {
                        if !s.albums.iter().any(|x| x.id == a.id) {
                            s.albums.push(a);
                        }
                    }
                    s.total = page.total;
                    s.has_more = page.has_more;
                    s.offset = s.albums.len() as u32;
                }
                OnlineSearchResultDto::Artists(page) if kind == OnlineSearchKind::Artist => {
                    let s = &mut self.online.search;
                    if first {
                        s.artists.clear();
                    }
                    for a in page.items {
                        if !s.artists.iter().any(|x| x.id == a.id) {
                            s.artists.push(a);
                        }
                    }
                    s.total = page.total;
                    s.has_more = page.has_more;
                    s.offset = s.artists.len() as u32;
                }
                OnlineSearchResultDto::Playlists(page) if kind == OnlineSearchKind::Playlist => {
                    let s = &mut self.online.search;
                    if first {
                        s.playlists.clear();
                    }
                    for p in page.items {
                        if !s.playlists.iter().any(|x| x.id == p.id) {
                            s.playlists.push(p);
                        }
                    }
                    s.total = page.total;
                    s.has_more = page.has_more;
                    s.offset = s.playlists.len() as u32;
                }
                _ => {}
            },
            Ok(_) => {}
            Err(e) => {
                error = Some(failure_from_error(&e, lang));
            }
        }
        let s = &mut self.online.search;
        s.loading = false;
        s.error = error;
        let len = s.len();
        if s.sel >= len {
            s.sel = len.saturating_sub(1);
        }
        self.dirty = true;
    }

    fn apply_user_playlists_result(&mut self, offset: u32, generation: u64, result: Result<RpcResult, ClientError>, _now: Instant) {
        let lang = self.lang;
        if generation != self.online.home.generation {
            return;
        }
        let first = offset == 0;
        let mut cover_ids: Vec<i64> = Vec::new();
        match result {
            Ok(RpcResult::OnlineUserPlaylists(page)) => {
                let page_ids: Vec<i64> = page.items.iter().map(|p| p.id).collect();
                let h = &mut self.online.home;
                if first {
                    h.playlists.clear();
                }
                for item in page.items {
                    if !h.playlists.iter().any(|p| p.id == item.id) {
                        h.playlists.push(item);
                    }
                }
                h.total = page.total;
                h.has_more = page.has_more;
                h.loaded_once = true;
                h.loading = false;
                h.error = None;
                let len = h.playlists.len();
                if h.sel >= len {
                    h.sel = len.saturating_sub(1);
                }
                cover_ids = if first {
                    h.playlists.iter().take(12).map(|p| p.id).collect()
                } else {
                    page_ids.into_iter().take(12).collect()
                };
            }
            Ok(_) => {
                self.online.home.loading = false;
            }
            Err(e) => {
                let h = &mut self.online.home;
                h.loading = false;
                h.loaded_once = true;
                h.error = Some(failure_from_error(&e, lang));
                if first {
                    h.playlists.clear();
                    h.has_more = false;
                }
            }
        }
        if !cover_ids.is_empty() {
            let _ = self.online_request_playlist_covers(&cover_ids);
        }
        self.dirty = true;
    }

    fn detail_matches(&self, kind: &DetailKind, generation: u64) -> bool {
        matches!(&self.online.detail, Some(d) if d.generation == generation && &d.kind == kind)
    }

    fn apply_playlist_detail_result(&mut self, id: i64, generation: u64, result: Result<RpcResult, ClientError>) {
        let lang = self.lang;
        if !self.detail_matches(&DetailKind::Playlist { id }, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlinePlaylistDetail(dto)) => {
                for t in &dto.tracks {
                    self.online.known_tracks.insert(t.id, t.clone());
                }
                let detail = self.online.detail.as_mut().expect("checked");
                detail.loading = false;
                detail.error = None;
                fill_playlist_detail(detail, dto);
            }
            Ok(_) => {}
            Err(e) => {
                let failure = failure_from_error(&e, lang);
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.loading = false;
                    detail.error = Some(failure);
                }
            }
        }
        self.dirty = true;
    }

    fn apply_playlist_tracks_result(&mut self, id: i64, offset: u32, generation: u64, result: Result<RpcResult, ClientError>) {
        let lang = self.lang;
        if !self.detail_matches(&DetailKind::Playlist { id }, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlinePlaylistTracks(page)) => {
                for t in &page.items {
                    self.online.known_tracks.insert(t.id, t.clone());
                }
                let detail = self.online.detail.as_mut().expect("checked");
                detail.loading_more = false;
                if offset == 0 {
                    detail.tracks.clear();
                }
                for t in page.items {
                    if !detail.tracks.iter().any(|x| x.id == t.id) {
                        detail.tracks.push(t);
                    }
                }
                detail.total = page.total.or(detail.total);
                detail.has_more = page.has_more;
                detail.next_offset = detail.tracks.len() as u32;
                detail.error = None;
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.loading_more = false;
                    detail.error = Some(failure_from_error(&e, lang));
                }
            }
        }
        self.dirty = true;
    }

    fn apply_album_result(&mut self, id: i64, generation: u64, result: Result<RpcResult, ClientError>) {
        let lang = self.lang;
        if !self.detail_matches(&DetailKind::Album { id }, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlineAlbum(dto)) => {
                for t in &dto.songs {
                    self.online.known_tracks.insert(t.id, t.clone());
                }
                let detail = self.online.detail.as_mut().expect("checked");
                detail.loading = false;
                detail.error = None;
                fill_album_detail(detail, dto);
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.loading = false;
                    detail.error = Some(failure_from_error(&e, lang));
                }
            }
        }
        self.dirty = true;
    }

    fn apply_artist_result(&mut self, id: i64, generation: u64, result: Result<RpcResult, ClientError>, _now: Instant) {
        let lang = self.lang;
        if !self.detail_matches(&DetailKind::Artist { id }, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlineArtist(dto)) => {
                for t in &dto.hot_songs {
                    self.online.known_tracks.insert(t.id, t.clone());
                }
                let detail = self.online.detail.as_mut().expect("checked");
                detail.loading = false;
                detail.error = None;
                fill_artist_detail(detail, dto);
                detail.albums_loading = true;
                self.online.enqueue(OnlineOp::ArtistAlbums { id, offset: 0, generation });
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.loading = false;
                    detail.error = Some(failure_from_error(&e, lang));
                }
            }
        }
        self.dirty = true;
    }

    fn apply_artist_songs_result(&mut self, id: i64, offset: u32, generation: u64, result: Result<RpcResult, ClientError>) {
        let lang = self.lang;
        if !self.detail_matches(&DetailKind::Artist { id }, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlineArtistSongs(page)) => {
                for t in &page.items {
                    self.online.known_tracks.insert(t.id, t.clone());
                }
                let detail = self.online.detail.as_mut().expect("checked");
                detail.loading_more = false;
                if offset == 0 {
                    detail.tracks.clear();
                }
                for t in page.items {
                    if !detail.tracks.iter().any(|x| x.id == t.id) {
                        detail.tracks.push(t);
                    }
                }
                detail.total = page.total.or(detail.total);
                detail.has_more = page.has_more;
                detail.next_offset = detail.tracks.len() as u32;
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.loading_more = false;
                    detail.error = Some(failure_from_error(&e, lang));
                }
            }
        }
        self.dirty = true;
    }

    fn apply_artist_albums_result(&mut self, id: i64, offset: u32, generation: u64, result: Result<RpcResult, ClientError>) {
        let lang = self.lang;
        if !self.detail_matches(&DetailKind::Artist { id }, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlineArtistAlbums(page)) => {
                let detail = self.online.detail.as_mut().expect("checked");
                detail.albums_loading = false;
                detail.albums_loaded = true;
                if offset == 0 {
                    detail.albums.clear();
                }
                for a in page.items {
                    if !detail.albums.iter().any(|x| x.id == a.id) {
                        detail.albums.push(a);
                    }
                }
                detail.albums_total = page.total;
                detail.albums_has_more = page.has_more;
                detail.albums_next_offset = detail.albums.len() as u32;
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.albums_loading = false;
                    detail.albums_loaded = true;
                    if offset == 0 {
                        detail.error = Some(failure_from_error(&e, lang));
                    }
                }
            }
        }
        self.dirty = true;
    }

    fn apply_recommended_playlists_result(&mut self, generation: u64, result: Result<RpcResult, ClientError>) {
        let lang = self.lang;
        if generation != self.online.home.rec_generation {
            return;
        }
        let mut cover_ids: Vec<i64> = Vec::new();
        match result {
            Ok(RpcResult::OnlineRecommendPlaylists(page)) => {
                let h = &mut self.online.home;
                h.recommended.clear();
                for item in page.items {
                    if item.id <= 0 || item.name.trim().is_empty() {
                        continue;
                    }
                    if h.recommended.iter().any(|p| p.id == item.id) {
                        continue;
                    }
                    h.recommended.push(item);
                }
                h.rec_loading = false;
                h.rec_loaded = true;
                h.rec_error = None;
                let len = h.recommended.len();
                if h.sel >= len {
                    h.sel = len.saturating_sub(1);
                }
                cover_ids = h.recommended.iter().take(12).map(|p| p.id).collect();
            }
            Ok(_) => {
                self.online.home.rec_loading = false;
            }
            Err(e) => {
                let h = &mut self.online.home;
                h.rec_loading = false;
                h.rec_loaded = true;
                h.rec_error = Some(failure_from_error(&e, lang));
                let len = h.recommended.len();
                if h.sel >= len {
                    h.sel = len.saturating_sub(1);
                }
            }
        }
        if !cover_ids.is_empty() {
            let _ = self.online_request_playlist_covers(&cover_ids);
        }
        self.dirty = true;
    }

    fn apply_daily_or_radio_result(
        &mut self,
        kind: DetailKind,
        generation: u64,
        result: Result<RpcResult, ClientError>,
    ) {
        let lang = self.lang;
        if !self.detail_matches(&kind, generation) {
            return;
        }
        match result {
            Ok(RpcResult::OnlineDailySongs(page)) if matches!(kind, DetailKind::Daily) => {
                self.fill_daily_or_radio_detail(page.items);
            }
            Ok(RpcResult::OnlinePersonalFm(page)) if matches!(kind, DetailKind::Radio) => {
                self.fill_daily_or_radio_detail(page.items);
            }
            Ok(_) => {}
            Err(e) => {
                if let Some(detail) = self.online.detail.as_mut() {
                    detail.loading = false;
                    detail.error = Some(failure_from_error(&e, lang));
                }
            }
        }
        self.dirty = true;
    }

    fn fill_daily_or_radio_detail(&mut self, items: Vec<OnlineTrackDto>) {
        let lang = self.lang;
        for t in &items {
            self.online.known_tracks.insert(t.id, t.clone());
        }
        let n = items.len() as u64;
        let meta = tr_owned(lang, format!("{n} 首"), format!("{n} tracks"));
        if let Some(detail) = self.online.detail.as_mut() {
            detail.loading = false;
            detail.loading_more = false;
            detail.error = None;
            detail.tracks = items;
            detail.track_ids = detail.tracks.iter().map(|t| t.id).collect();
            detail.total = Some(n);
            detail.has_more = false;
            detail.next_offset = detail.tracks.len() as u32;
            detail.meta = meta;
            detail.sel = detail.sel.min(detail.tracks.len().saturating_sub(1));
        }
    }

    fn apply_playlist_cover_result(&mut self, playlist_id: i64, result: Result<RpcResult, ClientError>) {
        self.online.playlist_cover_loading.remove(&playlist_id);
        let mut ok = false;
        match result {
            Ok(RpcResult::OnlinePlaylistCover(dto)) => {
                ok = true;
                if dto.path.trim().is_empty() {
                    self.online.playlist_cover_failed.insert(playlist_id);
                } else {
                    self.online.playlist_cover_paths.insert(playlist_id, dto.path.clone());
                    match decode_playlist_thumb(&dto.path) {
                        Some(thumb) => {
                            self.online.playlist_cover_failed.remove(&playlist_id);
                            self.online.playlist_thumbs.insert(playlist_id, thumb);
                        }
                        None => {
                            self.online.playlist_cover_failed.insert(playlist_id);
                        }
                    }
                }
            }
            Ok(_) => {
                self.online.playlist_cover_failed.insert(playlist_id);
            }
            Err(_e) => {
                // Silent fallback to the clef icon; never a modal/toast.
                self.online.playlist_cover_failed.insert(playlist_id);
            }
        }
        if ok {
            // Fill the next missing cover now that one slot freed up.
            let _ = self.online_request_home_covers();
        }
        self.dirty = true;
    }

    fn apply_cover_result(&mut self, track_id: i64, cover: OnlineCoverDto) {
        if cover.path.is_empty() {
            return;
        }
        self.online.cover_paths.insert(track_id, cover.path);
        self.online.cover_loading.remove(&track_id);
    }

    fn apply_download_result(&mut self, item_id: u64, dto: OnlineDownloadDto, now: Instant) {
        let lang = self.lang;
        self.online.observe_quality(dto.actual_quality);
        self.online.observe_quality(Some(dto.requested));
        let title = self.online.downloads.iter().find(|d| d.id == item_id).map(|d| d.track.title.clone()).unwrap_or_default();
        let _ = title;
        if let Some(item) = self.online.downloads.iter_mut().find(|d| d.id == item_id) {
            item.phase = DownloadPhase::Done {
                path: dto.path.clone(),
                downgraded: dto.downgraded,
                actual: dto.actual_quality,
            };
        }
        {
            let entry = self.online.track_entry_mut(dto.track_id);
            entry.cached = true;
            entry.cache_path = Some(dto.path.clone());
            entry.failure = None;
            if entry.resolved.is_none() {
                entry.resolved = Some(ResolvedInfo {
                    requested: dto.requested,
                    actual: dto.actual_quality,
                    level: dto.level.clone(),
                    file_type: dto.file_type.clone(),
                    br: dto.br,
                    downgraded: dto.downgraded,
                    trial: false,
                });
            }
        }
        if self.online.active_download_count() == 0 {
            let done = self.online.done_download_count();
            let failed = self.online.failed_download_count();
            if failed == 0 {
                self.push_toast(
                    NoticeKind::Info,
                    tr_owned(lang, format!("下载完成 · {done} 首"), format!("Downloads complete · {done}")),
                    now,
                );
            } else {
                self.push_toast(
                    NoticeKind::Warning,
                    tr_owned(lang, format!("下载结束 · 完成 {done} · 失败 {failed}"), format!("Downloads ended · {done} done · {failed} failed")),
                    now,
                );
            }
        }
        self.dirty = true;
    }

    fn mark_download_failed(&mut self, item_id: u64, failure: OnlineFailure, now: Instant) {
        let lang = self.lang;
        let title = self.online.downloads.iter().find(|d| d.id == item_id).map(|d| d.track.title.clone()).unwrap_or_default();
        if let Some(item) = self.online.downloads.iter_mut().find(|d| d.id == item_id) {
            item.phase = DownloadPhase::Failed {
                message: failure.message.clone(),
                retryable: failure.retryable,
                needs_login: failure.needs_login,
                code: failure.code.clone(),
            };
        }
        let short: String = title.chars().take(12).collect();
        self.push_toast(NoticeKind::Error, tr_owned(lang, format!("下载失败 · {short}"), format!("Download failed · {short}")), now);
        self.dirty = true;
    }

    fn apply_cache_report(&mut self, report: OnlineCacheReportDto, cache: bool, now: Instant) {
        let lang = self.lang;
        if cache {
            self.online.cache_usage_bytes = report.remaining_bytes;
            // Cached playlist-cover files were swept too: drop stale thumbs.
            self.online.clear_playlist_covers();
        }
        let mb = report.removed_bytes as f64 / (1024.0 * 1024.0);
        let size = if mb >= 1.0 { format!("{mb:.1} MB") } else { format!("{} KB", report.removed_bytes / 1024) };
        let message = if cache {
            tr_owned(lang, format!("已清理在线缓存 · 释放 {size}"), format!("Online cache cleaned · {size} freed"))
        } else {
            tr_owned(lang, format!("已清理下载 · 释放 {size}"), format!("Downloads cleaned · {size} freed"))
        };
        self.push_toast(NoticeKind::Info, message, now);
        if report.skipped_active_files > 0 {
            let note = tr_owned(
                lang,
                format!("已跳过 {} 个正在使用的缓存文件", report.skipped_active_files),
                format!("Skipped {} files in use", report.skipped_active_files),
            );
            self.push_toast(NoticeKind::Info, note, now);
        }
        if cache {
            let _ = self.online_request_home_covers();
        }
        self.dirty = true;
    }

    // ---- periodic online tick (QR polls, cooldowns) ----------------------

    /// Drive online timers. Returns true when state requiring a redraw changed.
    pub fn online_tick(&mut self, now: Instant) -> bool {
        let mut dirty = false;
        let mut poll_job: Option<(SecretString, u64)> = None;
        if let Some(Overlay::Login(login)) = self.overlays.top_mut() {
            if login.tab == 0
                && matches!(login.qr_phase, QrPhase::WaitingScan | QrPhase::WaitingConfirm)
                && !login.qr_poll_inflight
            {
                if let Some(due) = login.qr_poll_due {
                    if now >= due {
                        if let Some(key) = login.qr_key.clone() {
                            login.qr_poll_inflight = true;
                            login.qr_poll_due = None;
                            poll_job = Some((key, login.qr_generation));
                        }
                    }
                }
            }
            if let Some(until) = login.sms_cooldown_until {
                if now >= until {
                    login.sms_cooldown_until = None;
                    login.sms_last_shown = None;
                    dirty = true;
                } else {
                    let remaining = (until.saturating_duration_since(now).as_millis() as u64 + 999) / 1000;
                    if login.sms_last_shown != Some(remaining) {
                        login.sms_last_shown = Some(remaining);
                        dirty = true;
                    }
                }
            }
        }
        if let Some((key, generation)) = poll_job {
            self.online.enqueue(OnlineOp::LoginQrPoll { key, generation });
            dirty = true;
        }
        if dirty {
            self.mark_dirty();
        }
        dirty
    }

    /// Whether the App loop should keep a short poll interval.
    pub fn online_wants_fast_tick(&self) -> bool {
        if !self.online.outbox.is_empty() {
            return true;
        }
        if let Some(Overlay::Login(login)) = self.overlays.top() {
            if login.tab == 0 && matches!(login.qr_phase, QrPhase::WaitingScan | QrPhase::WaitingConfirm) {
                return true;
            }
            if login.sms_cooldown_until.is_some() {
                return true;
            }
        }
        false
    }

    /// Build the confirm action for "下载全部" on the current detail.
    pub fn online_detail_download_all_action(&self) -> Option<ConfirmAction> {
        let detail = self.online.detail.as_ref()?;
        let tracks: Vec<OnlineTrackDto> = detail.tracks.clone();
        if tracks.is_empty() {
            return None;
        }
        Some(ConfirmAction::DownloadAll { title: detail.title.clone(), tracks })
    }

    /// The "我的歌单" card / tab opens the real playlist shelf.
    pub fn online_home_show_mine(&mut self, now: Instant) {
        self.online.home.tab = ONLINE_TAB_MINE;
        self.online.home.sel = 0;
        self.online.home.offset = 0;
        if self.online.logged_in() && !self.online.home.loaded_once && !self.online.home.loading {
            self.online_refresh_home(false, now);
        }
        if self.online.logged_in() {
            let _ = self.online_request_home_covers();
        }
        self.dirty = true;
    }

    /// The "推荐歌单" tab: public recommendations, browsable without login.
    pub fn online_home_show_recommended(&mut self, now: Instant) {
        self.online_ensure_status();
        self.online.home.tab = ONLINE_TAB_RECOMMENDED;
        self.online.home.sel = 0;
        self.online.home.offset = 0;
        if self.online.loaded && !self.online.enabled {
            self.mark_dirty();
            return;
        }
        if self.online.loaded && !self.online.home.rec_loaded && !self.online.home.rec_loading {
            self.online_refresh_recommended(now);
        }
        if self.online.loaded && self.online.enabled {
            let _ = self.online_request_home_covers();
        }
        self.mark_dirty();
    }

    /// Explicit refresh / error retry of the recommended playlists. Keeps the
    /// old list on screen until the new page arrives, and drops stale results
    /// through the new generation.
    pub fn online_refresh_recommended(&mut self, _now: Instant) {
        if !self.online.loaded {
            self.online_ensure_status();
            self.mark_dirty();
            return;
        }
        if !self.online.enabled {
            self.mark_dirty();
            return;
        }
        let gen = self.online.new_generation();
        self.online.home.rec_generation = gen;
        self.online.home.rec_error = None;
        self.online.home.rec_loading = true;
        self.online.playlist_cover_failed.clear();
        self.online.enqueue(OnlineOp::RecommendedPlaylists { generation: gen });
        self.mark_dirty();
    }

    /// Ids whose covers should be kept warm for the active home tab: the first
    /// 12 entries plus the window around the selection.
    fn online_home_cover_ids(&self) -> Vec<i64> {
        let o = &self.online;
        let list = match o.home.tab {
            ONLINE_TAB_RECOMMENDED => &o.home.recommended[..],
            ONLINE_TAB_MINE => &o.home.playlists[..],
            _ => return Vec::new(),
        };
        if list.is_empty() {
            return Vec::new();
        }
        let mut ids: Vec<i64> = list.iter().take(12).map(|p| p.id).collect();
        let sel = o.home.sel.min(list.len() - 1);
        let start = sel.saturating_sub(3);
        let end = (sel + 6).min(list.len() - 1);
        for p in &list[start..=end] {
            if !ids.contains(&p.id) {
                ids.push(p.id);
            }
        }
        ids
    }

    /// Request missing covers for the active home tab (top 12 + selection
    /// window), bounded by the in-flight cap.
    pub fn online_request_home_covers(&mut self) -> usize {
        let ids = self.online_home_cover_ids();
        if ids.is_empty() {
            return 0;
        }
        self.online_request_playlist_covers(&ids)
    }

    /// Enqueue `PlaylistCover` for each id that has a cover URL and is not
    /// already loaded / loading / failed. At most PLAYLIST_COVER_MAX_INFLIGHT
    /// requests stay in flight; later calls fill the rest.
    pub fn online_request_playlist_covers(&mut self, ids: &[i64]) -> usize {
        if self.online.loaded && !self.online.enabled {
            return 0;
        }
        let mut enqueued = 0usize;
        let mut seen: HashSet<i64> = HashSet::new();
        for &id in ids {
            if id <= 0 || !seen.insert(id) {
                continue;
            }
            let url = {
                let o = &self.online;
                if o.playlist_thumbs.contains_key(&id)
                    || o.playlist_cover_paths.contains_key(&id)
                    || o.playlist_cover_loading.contains(&id)
                    || o.playlist_cover_failed.contains(&id)
                {
                    continue;
                }
                if o.pending.values().any(|op| matches!(op, OnlineOp::PlaylistCover { playlist_id, .. } if *playlist_id == id)) {
                    continue;
                }
                if o.playlist_cover_loading.len() >= PLAYLIST_COVER_MAX_INFLIGHT {
                    break;
                }
                let url = o
                    .home
                    .recommended
                    .iter()
                    .find(|p| p.id == id)
                    .and_then(|p| p.cover_url.clone())
                    .or_else(|| o.home.playlists.iter().find(|p| p.id == id).and_then(|p| p.cover_url.clone()));
                match url {
                    Some(url) if !url.trim().is_empty() => url.trim().to_string(),
                    _ => continue,
                }
            };
            self.online.playlist_cover_loading.insert(id);
            self.online.enqueue(OnlineOp::PlaylistCover {
                playlist_id: id,
                url: Some(thumbnail_cover_url(&url)),
                refresh: false,
            });
            enqueued += 1;
        }
        if enqueued > 0 {
            self.mark_dirty();
        }
        enqueued
    }
}

// fill_* helpers keep result application readable.

fn fill_playlist_detail(detail: &mut DetailState, dto: OnlinePlaylistDetailDto) {
    let pl = dto.playlist;
    detail.title = pl.name;
    detail.subtitle = pl.creator.unwrap_or_default();
    detail.cover_url = pl.cover_url.clone();
    detail.description = pl.description.clone();
    let total = if pl.track_count > 0 { pl.track_count as u64 } else { dto.track_ids.len() as u64 };
    let count = if total > 0 { total } else { dto.tracks.len() as u64 };
    detail.meta = format!("{count} 首");
    detail.has_more = dto.track_ids.len() > dto.tracks.len();
    detail.tracks = dto.tracks;
    detail.track_ids = dto.track_ids;
    detail.total = Some(count);
    detail.next_offset = detail.tracks.len() as u32;
    detail.sel = detail.sel.min(detail.tracks.len().saturating_sub(1));
}

fn fill_album_detail(detail: &mut DetailState, dto: OnlineAlbumDto) {
    detail.title = dto.name;
    detail.subtitle = dto.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(" / ");
    detail.cover_url = dto.cover_url.clone();
    detail.description = dto.description.clone();
    let year = timestamp_year(dto.publish_time_ms.unwrap_or(0));
    let count = if dto.track_count > 0 { dto.track_count } else { dto.songs.len() as u32 };
    let mut parts: Vec<String> = Vec::new();
    if !detail.subtitle.is_empty() {
        parts.push(detail.subtitle.clone());
    }
    if let Some(y) = year {
        parts.push(y.to_string());
    }
    parts.push(format!("{count} 首"));
    detail.meta = parts.join(" · ");
    detail.tracks = dto.songs;
    detail.track_ids = detail.tracks.iter().map(|t| t.id).collect();
    detail.total = Some(count as u64);
    detail.has_more = false;
    detail.next_offset = detail.tracks.len() as u32;
    detail.sel = detail.sel.min(detail.tracks.len().saturating_sub(1));
}

fn fill_artist_detail(detail: &mut DetailState, dto: OnlineArtistDetailDto) {
    detail.title = dto.artist.name.clone();
    detail.subtitle = if dto.alias.is_empty() { String::new() } else { dto.alias.join(" / ") };
    detail.cover_url = dto.artist.avatar_url.clone();
    detail.description = dto.brief_desc.clone();
    let mut parts: Vec<String> = Vec::new();
    if let Some(albums) = dto.album_count {
        parts.push(format!("{albums} 张专辑"));
    }
    if let Some(songs) = dto.song_count {
        parts.push(format!("{songs} 首"));
    }
    detail.meta = parts.join(" · ");
    detail.tracks = dto.hot_songs;
    detail.track_ids = detail.tracks.iter().map(|t| t.id).collect();
    detail.total = dto.song_count;
    detail.has_more = dto.song_count.map(|n| (detail.tracks.len() as u64) < n).unwrap_or(false);
    detail.next_offset = detail.tracks.len() as u32;
    detail.albums_loaded = false;
    detail.sel = detail.sel.min(detail.tracks.len().saturating_sub(1));
}

// ---------------------------------------------------------------------------
// Human formatting helpers (used by draw modules and tests)
// ---------------------------------------------------------------------------

/// Format a byte count for cache usage lines.
pub fn format_bytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else if mb >= 1.0 {
        format!("{:.0} MB", mb)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

// ---------------------------------------------------------------------------
// Offscreen render fixtures (used by tui::render_offscreen; no network)
// ---------------------------------------------------------------------------

pub fn demo_playlist(id: i64, name: &str, track_count: u32, creator: Option<&str>) -> OnlinePlaylistDto {
    OnlinePlaylistDto {
        id,
        name: name.to_string(),
        cover_url: None,
        creator: creator.map(str::to_string),
        creator_id: Some(42),
        track_count,
        play_count: None,
        subscribed: Some(false),
        description: None,
        updated_at_ms: None,
    }
}

pub fn demo_album(id: i64, name: &str, artist: &str, track_count: u32) -> OnlineAlbumSummaryDto {
    OnlineAlbumSummaryDto {
        id,
        name: name.to_string(),
        cover_url: None,
        artist_names: vec![artist.to_string()],
        track_count: Some(track_count),
        publish_time_ms: Some(1_704_067_200_000),
    }
}

fn demo_track(id: i64, title: &str, artist: &str, album: &str, duration_ms: u64) -> OnlineTrackDto {
    OnlineTrackDto {
        id,
        title: title.to_string(),
        artists: vec![crate::daemon::OnlineArtistDto { id: 5001, name: artist.to_string(), avatar_url: None }],
        album: Some(crate::daemon::OnlineAlbumRefDto { id: 3001, name: album.to_string(), cover_url: None }),
        duration_ms,
        cover_url: None,
        track_no: None,
        disc_no: None,
        play_count: None,
        fee: None,
        alias: Vec::new(),
        publish_time_ms: None,
    }
}

pub fn demo_tracks() -> Vec<OnlineTrackDto> {
    vec![
        demo_track(1972004, "晚风来信", "陈默与潮汐", "晚风来信", 286_000),
        demo_track(1972005, "潮骚", "陈晚风", "沿海公路", 214_000),
        demo_track(1972006, "夜を越えて", "Midnight FM", "ON AIR", 251_000),
        demo_track(1972007, "雨停以前", "陈默与潮汐", "晚风来信", 198_000),
    ]
}

pub fn demo_qr_grid() -> QrGrid {
    let size = 33usize;
    let mut modules = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let finder = |ox: usize, oy: usize| {
                let dx = x as i32 - ox as i32;
                let dy = y as i32 - oy as i32;
                if dx >= 0 && dx < 7 && dy >= 0 && dy < 7 {
                    let ring = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                    let core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                    Some(ring || core)
                } else {
                    None
                }
            };
            let on = finder(0, 0).or_else(|| finder(size - 7, 0)).or_else(|| finder(0, size - 7)).unwrap_or_else(|| {
                let h = (x * 31 + y * 17 + x * y * 7) % 11;
                h <= 4
            });
            modules.push(on);
        }
    }
    QrGrid { width: size, height: size, modules }
}

pub fn demo_downloads() -> Vec<DownloadItem> {
    let tracks = demo_tracks();
    vec![
        DownloadItem { id: 1, track: tracks[0].clone(), phase: DownloadPhase::Running { bytes_done: 6_400_000, total: Some(10_000_000) } },
        DownloadItem { id: 2, track: tracks[1].clone(), phase: DownloadPhase::Queued },
        DownloadItem {
            id: 3,
            track: tracks[2].clone(),
            phase: DownloadPhase::Failed {
                message: "需要网易云会员（VIP）".into(),
                retryable: false,
                needs_login: false,
                code: "vip_required".into(),
            },
        },
        DownloadItem { id: 4, track: tracks[3].clone(), phase: DownloadPhase::Done { path: "~/Music/ymp/downloads/netease/demo.flac".into(), downgraded: false, actual: Some(OnlineQuality::Lossless) } },
    ]
}

pub fn demo_remote_queue() -> crate::daemon::QueueSnapshot {
    let tracks = demo_tracks();
    let items: Vec<crate::daemon::QueueEntry> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| crate::daemon::QueueEntry {
            index: i,
            current: i == 0,
            track: crate::daemon::TrackInfo {
                path: format!("online://netease/song/{}", t.id),
                title: t.title.clone(),
                artist: track_label(t),
                album: t.album.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
                duration_ms: t.duration_ms,
            },
        })
        .collect();
    crate::daemon::QueueSnapshot {
        session: "render".into(),
        queue_len: items.len(),
        queue_pos: Some(0),
        order: crate::core::PlaybackOrder::Seq,
        repeat: crate::core::Repeat::Off,
        shuffle: false,
        items,
    }
}

/// Seed online progress / cached / failure badges for the demo queue.
pub fn demo_seed_track_online(model: &mut Model) {
    let o = &mut model.online;
    let e = o.track_entry_mut(1972004);
    e.progress = Some(TransferInfo {
        kind: OnlineTransferKind::CacheAudio,
        stage: OnlineTransferStage::Downloading,
        bytes_done: 62,
        bytes_total: Some(100),
    });
    e.resolved = None;
    let e2 = o.track_entry_mut(1972005);
    e2.progress = Some(TransferInfo {
        kind: OnlineTransferKind::CacheAudio,
        stage: OnlineTransferStage::Downloading,
        bytes_done: 58,
        bytes_total: Some(100),
    });
    let e3 = o.track_entry_mut(1972006);
    e3.resolved = Some(ResolvedInfo {
        requested: OnlineQuality::Hires,
        actual: Some(OnlineQuality::Lossless),
        level: "lossless".into(),
        file_type: "flac".into(),
        br: 999_000,
        downgraded: true,
        trial: false,
    });
    let e4 = o.track_entry_mut(1972007);
    let _ = e4;
}


/// Format the resolved audio badge, e.g. FLAC · hires.
pub fn resolved_badge(resolved: &ResolvedInfo) -> String {
    let level = resolved.actual.unwrap_or(resolved.requested);
    let file = resolved.file_type.to_ascii_uppercase();
    if file.is_empty() {
        level.to_string()
    } else {
        format!("{file} · {}", level.as_str())
    }
}

/// Build the queue second line for a remote queue entry.
pub fn remote_queue_status(lang: Lang, model: &Model, track_id: i64, is_current: bool, is_next: bool) -> String {
    let entry = model.online.track_entry(track_id);
    if let Some(t) = entry {
        if let Some(f) = &t.failure {
            let code = f.code.as_str();
            let text = if code == "vip_required" {
                tr_owned(lang, "需 VIP · 保留（R 去登录）".into(), "VIP needed · kept (R sign in)".into())
            } else if f.needs_login || matches!(code, "login_required" | "login_expired" | "not_authenticated") {
                tr_owned(lang, "需登录 · 保留（R 重试）".into(), "Sign-in needed · kept (R retry)".into())
            } else if matches!(code, "copyright_restricted" | "region_restricted" | "empty_url" | "unavailable") {
                tr_owned(lang, "版权受限 · 保留（R 重试）".into(), "Copyright restricted · kept (R retry)".into())
            } else if matches!(code, "offline" | "timeout") {
                tr_owned(lang, "离线不可用 · 保留".into(), "Offline · kept".into())
            } else {
                tr_owned(lang, "播放受限 · 保留（R 重试）".into(), "Unavailable · kept (R retry)".into())
            };
            return text;
        }
        if let Some(p) = &t.progress {
            if p.stage == OnlineTransferStage::Resolving {
                return tr_owned(lang, "解析地址".into(), "Resolving".into());
            }
            if let Some(pct) = p.percent() {
                if is_next && !is_current {
                    return tr_owned(lang, format!("下一首在线 · 预取 {pct}%"), format!("Next online · prefetch {pct}%"));
                }
                return tr_owned(lang, format!("缓存 {pct}%"), format!("Caching {pct}%"));
            }
            if is_next && !is_current {
                return tr_owned(lang, "下一首在线 · 预取中".into(), "Next online · prefetching".into());
            }
            return tr_owned(lang, "缓存中".into(), "Caching".into());
        }
        if t.cached {
            return tr_owned(lang, "已缓存 · 命中不请求".into(), "Cached · no request".into());
        }
        if let Some(r) = &t.resolved {
            let base = resolved_badge(r);
            if is_current {
                let state = model.status.as_ref().map(|s| s.state).unwrap_or(crate::daemon::PlaybackState::Stopped);
                let tail = match state {
                    crate::daemon::PlaybackState::Playing => tr(lang, "正在播放", "playing"),
                    crate::daemon::PlaybackState::Paused => tr(lang, "已暂停", "paused"),
                    crate::daemon::PlaybackState::Stopped => tr(lang, "当前", "current"),
                };
                return format!("{base} · {tail}");
            }
            return format!("{base} · {}", tr(lang, "在线待播", "online queued"));
        }
        if is_current {
            return tr_owned(lang, "在线 · 解析地址".into(), "Online · resolving".into());
        }
    }
    if is_current {
        tr_owned(lang, "在线 · 解析地址".into(), "Online · resolving".into())
    } else if is_next {
        tr_owned(lang, "下一首在线".into(), "Next online".into())
    } else {
        tr_owned(lang, "在线 · 待播".into(), "Online · queued".into())
    }
}

/// Transport chip for the current remote track.
pub fn remote_transport_chip(lang: Lang, model: &Model, track_id: i64) -> String {
    if let Some(t) = model.online.track_entry(track_id) {
        if t.failure.is_some() {
            return tr_owned(lang, "在线 · 无法播放".into(), "Online · unavailable".into());
        }
        if let Some(p) = &t.progress {
            if let Some(pct) = p.percent() {
                return tr_owned(lang, format!("在线 · 云端缓存 {pct}%"), format!("Online · caching {pct}%"));
            }
            if p.stage == OnlineTransferStage::Resolving {
                return tr_owned(lang, "在线 · 解析地址".into(), "Online · resolving".into());
            }
        }
        if let Some(r) = &t.resolved {
            if r.downgraded {
                let req = r.requested.as_str();
                let act = r.actual.unwrap_or(r.requested).as_str();
                return tr_owned(lang, format!("请求 {req} → {act}"), format!("asked {req} → {act}"));
            }
            return tr_owned(lang, format!("在线 · {}", resolved_badge(r)), format!("Online · {}", resolved_badge(r)));
        }
        if t.cached {
            return tr_owned(lang, "在线 · 已缓存".into(), "Online · cached".into());
        }
    }
    tr_owned(lang, "在线 · 解析地址".into(), "Online · resolving".into())
}

/// Stage info line for remote tracks: quality · source · cache state.
pub fn remote_stage_info(lang: Lang, model: &Model, track_id: i64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = model.online.track_entry(track_id) {
        if let Some(r) = &t.resolved {
            if r.trial {
                parts.push(tr(lang, "试听", "preview").to_string());
            }
            parts.push(resolved_badge(r));
            if r.br > 0 {
                parts.push(format!("{} kbps", r.br / 1000));
            }
        }
        if let Some(p) = &t.progress {
            if let Some(pct) = p.percent() {
                parts.push(tr_owned(lang, format!("缓存 {pct}%"), format!("caching {pct}%")));
            } else if p.stage == OnlineTransferStage::Resolving {
                parts.push(tr_owned(lang, "解析地址".into(), "resolving".into()));
            }
        } else if t.cached {
            parts.push(tr_owned(lang, "已缓存".into(), "cached".into()));
        }
    }
    if parts.is_empty() {
        parts.push(tr_owned(lang, "在线 · 解析地址".into(), "Online · resolving".into()));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod qr_tests {
    use super::*;
    use crate::theme::ColorDepth;
    use crate::tui::text;
    use ratatui::style::Color;

    fn decode_rows(rows: &[String], quiet: usize, width: usize, height: usize) -> Vec<bool> {
        let pixel = |x: usize, y: usize| -> bool {
            let ch = rows[y / 2].chars().nth(x).expect("QR cell");
            match (y % 2, ch) {
                (0, '█') | (0, '▀') => true,
                (0, '▄') | (0, ' ') => false,
                (1, '█') | (1, '▄') => true,
                (1, '▀') | (1, ' ') => false,
                _ => panic!("unexpected QR glyph {ch:?}"),
            }
        };
        let mut out = Vec::with_capacity(width * height);
        for gy in 0..height {
            for gx in 0..width {
                out.push(pixel(gx + quiet, gy + quiet));
            }
        }
        out
    }

    /// Independent reference implementation of the exact half-block render.
    fn reference_rows(grid: &QrGrid, quiet: usize) -> Vec<String> {
        let total_w = grid.width + quiet * 2;
        let total_h = grid.height + quiet * 2;
        let mut rows = Vec::new();
        for row in 0..total_h.div_ceil(2) {
            let mut line = String::new();
            for x in 0..total_w {
                let dark = |y: usize| -> bool {
                    if x < quiet || y < quiet {
                        return false;
                    }
                    let (gx, gy) = (x - quiet, y - quiet);
                    if gx >= grid.width || gy >= grid.height {
                        return false;
                    }
                    grid.modules[gy * grid.width + gx]
                };
                line.push(match (dark(row * 2), dark(row * 2 + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
            rows.push(line);
        }
        rows
    }

    #[test]
    fn exact_render_is_module_for_module_with_two_and_four_module_quiet_zone() {
        let grid = demo_qr_grid();
        assert_eq!((grid.width, grid.height), (33, 33));
        for quiet in [QR_QUIET_MIN, QR_QUIET_PREFERRED] {
            let rows = qr_render_rows_exact(&grid, quiet);
            let (cols, row_count) = qr_exact_size(&grid, quiet);
            assert_eq!(cols, 33 + 2 * quiet);
            assert_eq!(row_count, (33 + 2 * quiet).div_ceil(2));
            assert_eq!(rows.len(), row_count, "quiet {quiet}: row count");
            assert!(
                rows.iter().all(|r| text::width(r) == cols),
                "quiet {quiet}: every row must have the same width"
            );
            // Outer quiet ring is light (spaces) on both sides of every row.
            for r in &rows {
                let chars: Vec<char> = r.chars().collect();
                assert!(chars[..quiet].iter().all(|c| *c == ' '), "left quiet ring");
                assert!(chars[cols - quiet..].iter().all(|c| *c == ' '), "right quiet ring");
            }
            // Decode the rendered half-blocks back into module bits: 1:1 with the matrix.
            assert_eq!(
                decode_rows(&rows, quiet, grid.width, grid.height),
                grid.modules,
                "quiet {quiet}: decoded modules must match QrGrid exactly"
            );
            assert_eq!(rows, reference_rows(&grid, quiet), "quiet {quiet}: row layout");
        }
    }

    #[test]
    fn exact_render_pads_odd_row_count_and_rejects_empty_grid() {
        let empty = QrGrid { width: 0, height: 0, modules: Vec::new() };
        assert_eq!(qr_exact_size(&empty, 2), (0, 0));
        assert!(qr_render_rows_exact(&empty, 2).is_empty());

        // 5x5 with a 2-module quiet zone: 9 module rows -> 5 character rows; the
        // bottom half of the last row lies beyond the matrix and stays light.
        let grid = QrGrid { width: 5, height: 5, modules: (0..25).map(|i| i % 2 == 0).collect() };
        let rows = qr_render_rows_exact(&grid, 2);
        let (cols, row_count) = qr_exact_size(&grid, 2);
        assert_eq!((cols, row_count), (9, 5));
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|r| r.chars().count() == 9));
        assert_eq!(decode_rows(&rows, 2, 5, 5), grid.modules);
        assert_eq!(rows, reference_rows(&grid, 2));
        assert!(rows[4].chars().all(|c| c == ' '), "odd bottom quiet row must be light");
    }

    #[test]
    fn cell_style_is_fixed_dark_on_light_for_every_colour_depth() {
        assert!(
            crate::tui::style::contrast(QR_DARK_RGB, QR_LIGHT_RGB) >= 15.0,
            "QR palette must keep a very high contrast ratio"
        );
        let tc = qr_cell_style(ColorDepth::Truecolor);
        assert_eq!(tc.fg, Some(Color::Rgb(16, 16, 16)));
        assert_eq!(tc.bg, Some(Color::Rgb(246, 246, 246)));
        let idx = qr_cell_style(ColorDepth::Ansi256);
        assert_eq!(idx.fg, Some(Color::Indexed(16)));
        assert_eq!(idx.bg, Some(Color::Indexed(231)));
        let ansi = qr_cell_style(ColorDepth::Ansi16);
        assert_eq!(ansi.fg, Some(Color::Black));
        assert_eq!(ansi.bg, Some(Color::White));
        for depth in [ColorDepth::Truecolor, ColorDepth::Ansi256, ColorDepth::Ansi16] {
            let style = qr_cell_style(depth);
            assert!(style.fg.is_some() && style.bg.is_some(), "{depth:?}: fg/bg must be set");
            assert_ne!(style.fg, style.bg, "{depth:?}: fg/bg must differ");
            assert!(style.add_modifier.is_empty(), "{depth:?}: QR cells must never be dimmed");
        }
        // NO_COLOR: glyphs still render, no colours are injected.
        let none = qr_cell_style(ColorDepth::None);
        assert!(none.fg.is_none() && none.bg.is_none());
    }

    #[test]
    fn legacy_scaled_renderer_keeps_working_for_old_callers() {
        let grid = demo_qr_grid();
        let rows = qr_render_rows(&grid, 16);
        assert_eq!(rows.len(), 10); // (16 + 4) / 2
        assert!(rows.iter().all(|r| r.chars().count() == 20));
    }
}
