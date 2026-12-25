//! Interactive session loop (design §2.8, §5, §6).
//!
//! Responsibilities: terminal setup and restore, the daemon session
//! (ensure + connect + reconnect), input routing (57 actions, overlay keys,
//! text-input states, mouse), the frame budget, and the per-frame graphics
//! sync contract.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;

use crate::config::{AnimationMode, Config, KittyZ, Paths};
use crate::core::view::BrowseView;
use crate::daemon::protocol::ready_timeout;
use crate::daemon::{
    ensure_daemon_session, exit_code, ClientError, NoticeKind, PlaylistAction, PlaylistInfo,
    RpcCommand, RpcResult, SessionClient, SessionEvent, SessionEventKind, SpawnError,
};
use crate::graphics::Protocol;
use crate::guide::{GuideQuery, GuideStore};
use crate::i18n::Lang;
use crate::term::{self, Caps};
use crate::theme::{self, BackgroundSpec, ColorDepth};

use super::actions::{self, Ctx};
use super::anim::PROGRESS_TICK_MS;
use super::background::{BackgroundEngine, BackgroundWant};
use super::cover::{CoverEngine, CoverState, CoverWant};
use super::draw;
use super::draw::overlays as overlay_draw;
use super::file_picker::{
    self, EntryKind, FilePicker, PickerActivate, PickerHit, PickerInput, PickerMode,
};
use super::draw::{
    footer as footer_draw, header as header_draw, list as list_draw, queue as queue_draw,
    stage as stage_draw,
};
use super::input::KeyMap;
use super::layout::{self, Layout, LayoutOpts};
use super::model::{ConnState, DragHandle, Exit, Focus, LayoutHint, Model, ModelInit, Row};
use super::overlay::{DrawerKind, MenuAction, Overlay};
use super::settings::{self, SettingsAction, SettingsCommand, SettingsHit, SliderKind, SliderPart};
use super::palette::{self, PalettePayload};
use super::strings::tr;
use super::style::{Glyphs, Palette};

/// Everything \`run\` needs; \`main.rs\` builds it from the CLI and the config.
pub struct Launch {
    pub paths: Paths,
    pub session: String,
    pub cfg: Config,
    pub lang: Lang,
    pub caps: Caps,
    pub proto: Protocol,
    /// Extra argv handed to a freshly spawned daemon.
    pub daemon_args: Vec<String>,
    /// \`--graphics kitty\` (or \`[graphics] backend = "kitty"\`) was requested.
    pub kitty_forced: bool,
    pub no_guide: bool,
    pub terminal_guide: bool,
}

/// Theme names offered by the command palette: built-ins plus user files.
pub fn theme_names(paths: &Paths) -> Vec<String> {
    let mut names: Vec<String> = theme::BUILTIN_THEMES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    if let Ok(entries) = std::fs::read_dir(paths.themes_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                if !names.iter().any(|name| name == stem) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names
}

fn env_is_utf8() -> bool {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            let upper = value.to_uppercase();
            return upper.contains("UTF-8") || upper.contains("UTF8");
        }
    }
    true
}

fn no_color_env() -> bool {
    std::env::var_os("NO_COLOR").is_some()
}

pub(super) fn animations_enabled(cfg: &Config) -> bool {
    match cfg.ui.animations {
        AnimationMode::On => true,
        AnimationMode::Off => false,
        AnimationMode::Auto => !cfg.ui.reduce_motion,
    }
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return format!("{}/{}", home.to_string_lossy(), rest);
        }
    }
    path.to_string()
}

fn inside(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.x + rect.width
        && y >= rect.y
        && y < rect.y + rect.height
}

/// Start the interactive UI. Returns the process exit code.
pub fn run(launch: Launch) -> i32 {
    let Launch {
        paths,
        session,
        cfg,
        lang,
        caps,
        proto,
        daemon_args,
        kitty_forced,
        no_guide,
        terminal_guide,
    } = launch;

    if let Err(error) = ensure_daemon_session(&paths, &session, &daemon_args, ready_timeout()) {
        eprintln!("ymp: {error}");
        return match error {
            SpawnError::InvalidSessionName(_) => exit_code::USAGE,
            _ => exit_code::RUNTIME,
        };
    }
    let client = match SessionClient::connect_ui(&paths, &session) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("ymp: {}", error.message());
            return error.exit_code();
        }
    };

    let dir = paths.themes_dir();
    let resolved = theme::resolve(
        &cfg.theme,
        &cfg.theme_auto_dark,
        &cfg.theme_auto_light,
        caps.light,
        Some(dir.as_path()),
    );
    let depth = ColorDepth::from_env();
    let no_color = no_color_env();
    let palette = Palette::new(resolved.tokens, depth, no_color);
    let glyphs = Glyphs::resolve(cfg.ui.icons, env_is_utf8());
    let keymap = KeyMap::from_config(&cfg);
    let spectrum_bands = cfg.graphics.spectrum_bands as usize;
    let animations = animations_enabled(&cfg);
    let themes = theme_names(&paths);
    let cover = CoverEngine::new(proto, caps.cell_w, caps.cell_h, &cfg.graphics, &caps);

    let mut model = Model::new(ModelInit {
        cfg,
        lang,
        session: session.clone(),
        palette,
        glyphs,
        keymap,
        theme_name: resolved.name,
        theme_source: resolved.source,
        theme_warnings: resolved.warnings,
        animations,
        spectrum_bands,
        themes,
        caps: caps.clone(),
        background: resolved.background.clone(),
    });
    model.backgrounds = settings::list_backgrounds(&paths);

    let guide_store = GuideStore::new(paths.state_dir());
    let is_kitty_backend = matches!(proto, Protocol::Kitty);
    let explicit_off = matches!(proto, Protocol::Off);
    let needs_guide = crate::guide::needs_guide(
        is_kitty_backend,
        explicit_off,
        kitty_forced && !caps.kitty,
    );
    let outcome = guide_store.check(&GuideQuery {
        mode: model.cfg.graphics.guide,
        caps: &caps,
        app_version: crate::daemon::APP_VERSION,
        needs_guide,
        interactive: true,
        no_guide,
        terminal_guide,
    });

    if let Err(error) = term::enter() {
        eprintln!("ymp: cannot initialise terminal: {error}");
        return exit_code::TERMINAL;
    }
    let mouse = model.cfg.ui.mouse;
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Never leave the user's terminal in mouse-reporting or bracketed-paste
        // mode after a panic.
        {
            let mut out = io::stdout();
            let _ = crossterm::execute!(out, DisableBracketedPaste);
            if mouse {
                let _ = crossterm::execute!(out, DisableMouseCapture);
            }
            let _ = out.flush();
        }
        let _ = term::leave();
        default_hook(info);
    }));

    let mut terminal = match Terminal::new(CrosstermBackend::new(io::stdout())) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = term::leave();
            eprintln!("ymp: {error}");
            return exit_code::TERMINAL;
        }
    };
    // Bracketed paste makes Cmd+V arrive as one `Event::Paste` payload instead
    // of raw key events (or escape-wrapped text that used to be dropped). Enable
    // it together with mouse capture AFTER the alternate screen and Terminal
    // setup, on the exact backend writer, and flush before the first frame.
    let _ = crossterm::execute!(terminal.backend_mut(), EnableBracketedPaste);
    if mouse {
        // The terminal reports SGR mouse events (wheel, click, drag, release).
        let _ = crossterm::execute!(terminal.backend_mut(), EnableMouseCapture);
    }
    let _ = terminal.backend_mut().flush();
    let out = io::stdout();

    let cover_id_base = cover.graphics.id_range().0;
    let background = BackgroundEngine::new(
        proto,
        paths.background_cache_dir(),
        paths.backgrounds_dir(),
        cover_id_base,
        std::env::var_os("HOME").map(std::path::PathBuf::from),
    );

    let mut app = App {
        paths,
        session,
        model,
        client,
        cover,
        background,
        layout: Layout::compute(80, 24, &Config::default(), LayoutOpts::default()),
        depth,
        no_color,
        out,
        terminal,
        last_frame: Instant::now(),
        last_cover_state: None,
        guide_store,
        session_over: false,
        reconnect_at: None,
        reconnect_attempts: 0,
        last_library_refresh: None,
    };

    let now = Instant::now();
    app.refresh_all(now);
    app.refresh_playlists();
    if outcome.show {
        app.model.guide_marker = Some(outcome.marker);
        app.model.open_overlay(Overlay::Guide, now);
    }

    let loop_result = app.run_loop();

    // Teardown: remove only our own placements, never a global delete.
    let _ = app.cover.clear_own(&mut app.out);
    let _ = app.background.clear_own(&mut app.out);
    let _ = app.out.flush();
    if mouse {
        let _ = crossterm::execute!(app.out, DisableMouseCapture);
    }
    let _ = crossterm::execute!(app.out, DisableBracketedPaste);
    let _ = app.out.flush();
    let _ = term::leave();

    if let Err(error) = loop_result {
        eprintln!("ymp: {error}");
        app.model.exit = Some(Exit::Failed);
    }
    match app.model.exit.unwrap_or(Exit::Detach) {
        Exit::Detach => {
            println!(
                "{}",
                crate::i18n::t(
                    "已从会话脱离，后台继续播放（用 ymp --session <name> 重新连接）",
                    "detached; playback continues (reconnect with ymp --session <name>)",
                )
            );
            exit_code::SUCCESS
        }
        Exit::Quit => {
            println!(
                "{}",
                crate::i18n::t("会话已结束", "session ended")
            );
            exit_code::SUCCESS
        }
        Exit::GuideQuit => {
            println!(
                "{}",
                crate::i18n::t(
                    "已从终端图形引导退出",
                    "quit from the terminal graphics guide",
                )
            );
            exit_code::TERMINAL
        }
        Exit::Failed => exit_code::RUNTIME,
    }
}

struct App {
    paths: Paths,
    session: String,
    model: Model,
    client: SessionClient,
    cover: CoverEngine,
    background: BackgroundEngine,
    layout: Layout,
    depth: ColorDepth,
    no_color: bool,
    out: io::Stdout,
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    last_frame: Instant,
    last_cover_state: Option<CoverState>,
    guide_store: GuideStore,
    session_over: bool,
    reconnect_at: Option<Instant>,
    reconnect_attempts: u32,
    last_library_refresh: Option<Instant>,
}

impl App {
    // ---- daemon ----------------------------------------------------------

    fn refresh_all(&mut self, now: Instant) {
        if let Ok(status) = self.client.status() {
            self.model.apply_status(status, now);
        }
        if let Ok(queue) = self.client.queue_snapshot() {
            self.model.apply_queue(queue);
        }
        if let Ok(view) = self.client.library() {
            self.model.set_library(view, now);
        }
        self.model.conn = ConnState::Connected;
        self.model.mark_dirty();
    }

    fn refresh_library(&mut self, now: Instant) {
        match self.client.library() {
            Ok(view) => self.model.set_library(view, now),
            Err(error) => {
                let message = error.message();
                self.model.push_toast(NoticeKind::Warning, message, now);
            }
        }
    }

    fn refresh_playlists(&mut self) {
        if let Some(playlists) = fetch_playlists(&mut self.client) {
            self.model.playlists = playlists;
        }
    }

    fn pump_daemon(&mut self, now: Instant) {
        loop {
            match self.client.try_next_event() {
                Ok(Some(event)) => self.on_event(event, now),
                Ok(None) => break,
                Err(error) => {
                    self.on_disconnected(&error, now);
                    break;
                }
            }
        }
    }

    fn on_event(&mut self, event: SessionEvent, now: Instant) {
        match event.kind {
            SessionEventKind::Status(status) => self.model.apply_status(status, now),
            SessionEventKind::Queue(queue) => self.model.apply_queue(queue),
            SessionEventKind::Notice(notice) => {
                if matches!(notice.kind, NoticeKind::Error) {
                    self.model.set_banner(notice.message.clone(), now);
                }
                self.model.push_toast(notice.kind, notice.message, now);
            }
            SessionEventKind::Library(_) => {
                self.model.pending_library_refresh = true;
            }
            SessionEventKind::Shutdown { reason } => {
                self.session_over = true;
                self.model.conn = ConnState::Ended { reason };
                let message = tr(
                    self.model.lang,
                    "守护进程已停止，播放已结束。",
                    "the daemon stopped and playback ended.",
                )
                .to_string();
                self.model
                    .open_overlay(Overlay::SessionEnded { reason, message }, now);
            }
            SessionEventKind::Spectrum { bands } => {
                self.model.spectrum.push(&bands, now);
                self.model.mark_dirty();
            }
        }
    }

    fn on_disconnected(&mut self, error: &ClientError, now: Instant) {
        if self.session_over {
            return;
        }
        self.reconnect_attempts += 1;
        if self.reconnect_attempts > 5 {
            self.session_over = true;
            self.model.conn = ConnState::Ended { reason: None };
            let message = error.message();
            self.model
                .open_overlay(Overlay::SessionEnded { reason: None, message }, now);
            return;
        }
        self.model.conn = ConnState::Lost;
        self.reconnect_at = Some(now + Duration::from_millis(400 * self.reconnect_attempts as u64));
        self.model.mark_dirty();
    }

    fn try_reconnect(&mut self, now: Instant) {
        self.reconnect_at = None;
        self.model.conn = ConnState::Reconnecting {
            attempts: self.reconnect_attempts,
        };
        self.model.mark_dirty();
        match SessionClient::connect_ui(&self.paths, &self.session) {
            Ok(client) => {
                self.client = client;
                self.reconnect_attempts = 0;
                self.refresh_all(now);
            }
            Err(error) => {
                self.on_disconnected(&error, now);
            }
        }
    }

}

// ---- interactive controller ---------------------------------------------

/// Input controller: key and mouse handling against the pure `Model`, a
/// layout snapshot, the cover engine and an RPC client. The event loop builds
/// one per event around the live `SessionClient`; tests build one around an
/// in-memory `RpcClient`.
pub struct Ui<'a> {
    pub model: &'a mut Model,
    pub layout: &'a Layout,
    pub cover: &'a mut CoverEngine,
    pub client: &'a mut dyn actions::RpcClient,
    pub paths: &'a Paths,
    pub depth: ColorDepth,
    pub no_color: bool,
    pub now: Instant,
}

fn fetch_playlists(client: &mut dyn actions::RpcClient) -> Option<Vec<PlaylistInfo>> {
    let command = RpcCommand::Playlist {
        action: PlaylistAction::List,
    };
    match client.request(command) {
        Ok(RpcResult::PlaylistList { playlists }) => Some(playlists),
        _ => None,
    }
}

/// Map an x column inside the progress bar to a position in milliseconds.
fn progress_ms_at(rect: Rect, x: u16, duration: u64) -> u64 {
    if duration == 0 || rect.width == 0 {
        return 0;
    }
    let offset = x.saturating_sub(rect.x).min(rect.width - 1) as u64;
    duration.saturating_mul(offset) / rect.width as u64
}


/// Strip one or more matching pairs of quote/backtick wrappers that usually
/// come along when a path is copied from Finder, docs or a chat message.
pub(super) fn strip_wrapping_quotes(raw: &str) -> &str {
    let mut text = raw.trim();
    loop {
        let mut chars = text.chars();
        let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else {
            break;
        };
        let paired = matches!(
            (first, last),
            ('"', '"')
                | ('\'', '\'')
                | ('`', '`')
                | ('\u{201c}', '\u{201d}')
                | ('\u{2018}', '\u{2019}')
                | ('\u{300c}', '\u{300d}')
        );
        let start = first.len_utf8();
        let end = text.len().saturating_sub(last.len_utf8());
        if !paired || start > end {
            break;
        }
        text = text[start..end].trim();
    }
    text
}

/// Decode `%XX` escapes in a `file://` URL path (`%20` → space, UTF-8 bytes
/// included). Invalid escapes are kept literally.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}

/// Convert a local `file://` URL into a filesystem path. Supports
/// `file:///abs/path` and `file://localhost/abs/path`, including
/// percent-encoded spaces and non-ASCII bytes. Remote hosts and other schemes
/// return `None`.
pub(super) fn file_url_to_path(raw: &str) -> Option<String> {
    let scheme = raw.get(..7)?;
    if !scheme.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &raw[7..];
    let path = if rest.starts_with('/') {
        rest
    } else if let Some(after_host) = rest.strip_prefix("localhost") {
        if after_host.starts_with('/') {
            after_host
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(percent_decode(path))
}

/// Normalise a user-supplied background path: trim whitespace/newlines, strip
/// paired quote/backtick wrappers, and decode a `file://` URL.
pub(super) fn normalize_background_input(raw: &str) -> String {
    let unquoted = strip_wrapping_quotes(raw);
    let decoded = file_url_to_path(unquoted).unwrap_or_else(|| unquoted.to_string());
    strip_wrapping_quotes(&decoded).trim().to_string()
}

/// Resolve the image source for a normalised path. Absolute paths (including
/// `~/` after expansion) are checked directly; relative paths are tried
/// against the current directory, then `backgrounds_dir`, then `home`.
/// Returns the candidate list on failure so the caller can show where it
/// looked.
pub(super) fn locate_background_source(
    normalized: &str,
    backgrounds_dir: &Path,
    home: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<PathBuf, Vec<PathBuf>> {
    let expanded = theme::expand_home_path(normalized, home);
    if expanded.is_absolute() {
        if expanded.is_file() {
            return Ok(expanded.clone());
        }
        return Err(vec![expanded]);
    }
    let mut tried = Vec::new();
    if let Some(cwd) = cwd {
        let candidate = cwd.join(&expanded);
        tried.push(candidate.clone());
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let candidate = backgrounds_dir.join(&expanded);
    tried.push(candidate.clone());
    if candidate.is_file() {
        return Ok(candidate);
    }
    if let Some(home) = home {
        let candidate = home.join(&expanded);
        tried.push(candidate.clone());
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(tried)
}

/// Fold pasted text into a single-line input: newlines and tabs become spaces
/// and other control characters are dropped. Spaces already in the text are
/// preserved so paths with spaces survive intact.
pub(super) fn paste_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl<'a> Ui<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        model: &'a mut Model,
        layout: &'a Layout,
        cover: &'a mut CoverEngine,
        client: &'a mut dyn actions::RpcClient,
        paths: &'a Paths,
        depth: ColorDepth,
        no_color: bool,
        now: Instant,
    ) -> Self {
        Self {
            model,
            layout,
            cover,
            client,
            paths,
            depth,
            no_color,
            now,
        }
    }

    fn ctx(&mut self) -> Ctx<'_> {
        Ctx {
            model: self.model,
            client: self.client,
            cover: self.cover,
            now: self.now,
        }
    }

    fn refresh_playlists(&mut self) {
        if let Some(playlists) = fetch_playlists(self.client) {
            self.model.playlists = playlists;
        }
    }

    fn send(&mut self, command: RpcCommand) {
        if let Err(error) = self.client.request(command) {
            let message = error.message();
            self.model
                .push_toast(NoticeKind::Error, message.clone(), self.now);
            self.model.set_banner(message, self.now);
        }
    }

    // ---- actions ---------------------------------------------------------

    pub fn run_action(&mut self, action: &str) {
        if action == "play_selected" && actions::queue_context(self.model) {
            actions::queue_play_selected(&mut self.ctx());
            return;
        }
        let known = actions::dispatch(&mut self.ctx(), action);
        if !known {
            let label = tr(self.model.lang, "未知动作", "unknown action").to_string();
            self.model
                .push_toast(NoticeKind::Warning, format!("{label}: {action}"), self.now);
        }
        if action.starts_with("playlist") {
            self.refresh_playlists();
        }
        if self.model.view == BrowseView::Settings {
            self.refresh_settings_lists();
        }
    }

    fn reload_resolved_theme(&mut self) {
        let dir = self.paths.themes_dir();
        let resolved = theme::resolve(
            &self.model.cfg.theme,
            &self.model.cfg.theme_auto_dark,
            &self.model.cfg.theme_auto_light,
            self.model.caps.light,
            Some(dir.as_path()),
        );
        let theme::ResolvedTheme {
            tokens,
            name: resolved_name,
            source,
            warnings,
            background,
        } = resolved;
        self.model.palette = Palette::new(tokens, self.depth, self.no_color);
        self.model.theme_name = resolved_name;
        self.model.theme_source = source;
        self.model.theme_warnings = warnings;
        self.model.background = background;
        self.model.mark_dirty();
    }

    fn apply_theme(&mut self, name: &str, persist: bool) {
        self.reload_theme_named(name);
        self.model.cfg.theme = name.to_string();
        self.model.mark_dirty();
        if persist {
            if let Err(error) = crate::config::write_theme_to_paths(self.paths, name) {
                let message = tr(
                    self.model.lang,
                    "无法写入配置：",
                    "cannot write config: ",
                )
                .to_string();
                self.model
                    .push_toast(NoticeKind::Warning, format!("{message}{error}"), self.now);
            }
        }
        self.refresh_settings_lists();
        let message = tr(self.model.lang, "主题已切换", "theme switched").to_string();
        self.model.push_toast(NoticeKind::Info, message, self.now);
    }

    fn reload_theme_named(&mut self, name: &str) {
        let dir = self.paths.themes_dir();
        let resolved = theme::resolve(
            name,
            &self.model.cfg.theme_auto_dark,
            &self.model.cfg.theme_auto_light,
            self.model.caps.light,
            Some(dir.as_path()),
        );
        let theme::ResolvedTheme {
            tokens,
            name: resolved_name,
            source,
            warnings,
            background,
        } = resolved;
        self.model.palette = Palette::new(tokens, self.depth, self.no_color);
        self.model.theme_name = resolved_name;
        self.model.theme_source = source;
        self.model.theme_warnings = warnings;
        self.model.background = background;
        self.model.mark_dirty();
    }

    fn refresh_settings_lists(&mut self) {
        self.model.themes = theme_names(self.paths);
        self.model.backgrounds = settings::list_backgrounds(self.paths);
        settings::normalize(self.model);
        self.model.mark_dirty();
    }

    fn set_language(&mut self, lang: Lang) {
        self.model.lang = lang;
        self.model.cfg.lang = lang;
        crate::i18n::set(lang);
        if let Err(error) = crate::config::write_lang_to_paths(self.paths, lang) {
            let message = tr(lang, "无法写入配置：", "cannot write config: ").to_string();
            self.model
                .push_toast(NoticeKind::Warning, format!("{message}{error}"), self.now);
        }
        self.refresh_settings_lists();
        self.model.mark_dirty();
    }

    fn persist_background(&mut self, clear: bool, position: &str, enable_kitty_z: bool) {
        let target = self.model.theme_name.clone();
        let base = self.model.palette.tokens().base();
        let spec: Option<BackgroundSpec> = if clear {
            None
        } else {
            self.model.background.clone()
        };
        let result = theme::write_theme_background(
            &self.paths.themes_dir(),
            &target,
            base,
            spec.as_ref(),
            position,
        );
        match result {
            Ok(_) => {
                self.model.settings.message = None;
                self.reload_resolved_theme();
                self.refresh_settings_lists();
                if enable_kitty_z && !clear {
                    self.enable_kitty_z_for_background();
                }
            }
            Err(error) => {
                self.model.settings.message = Some(error.clone());
                self.model.push_toast(NoticeKind::Warning, error, self.now);
                self.model.mark_dirty();
            }
        }
    }

    /// Re-resolve the live kitty_z decision after config/caps changed and
    /// apply it to the cover engine so the next frame re-places on the new z.
    fn refresh_cover_kitty_z(&mut self) {
        if self
            .cover
            .refresh_kitty_z(&self.model.cfg.graphics, &self.model.caps)
        {
            self.model.mark_dirty();
        }
    }

    /// Auto-enable Kitty negative-z layering when a background image is
    /// imported or selected: persist `[graphics] kitty_z = "on"` (unless the
    /// file already says so) and apply it live so no restart is needed.
    fn enable_kitty_z_for_background(&mut self) {
        let lang = self.model.lang;
        let was_on = self.model.cfg.graphics.kitty_z == KittyZ::On;
        self.model.cfg.graphics.kitty_z = KittyZ::On;
        self.refresh_cover_kitty_z();
        match crate::config::write_kitty_z_to_paths(self.paths, KittyZ::On) {
            Ok(_) => {
                if !was_on {
                    let message = tr(
                        lang,
                        "已自动启用 Kitty 负 z（kitty_z = \"on\"）",
                        "auto-enabled Kitty negative-z layering (kitty_z = \"on\")",
                    )
                    .to_string();
                    self.model.push_toast(NoticeKind::Info, message, self.now);
                }
            }
            Err(error) => {
                let message = tr(lang, "无法写入配置：", "cannot write config: ").to_string();
                self.model
                    .push_toast(NoticeKind::Warning, format!("{message}{error}"), self.now);
            }
        }
        self.model.mark_dirty();
    }

    fn background_missing_message(&self, raw: &str, tried: &[PathBuf]) -> String {
        let label = tr(self.model.lang, "找不到图片", "image not found");
        let resolved = tr(self.model.lang, "已解析为", "resolved to");
        let candidates = tried
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" / ");
        format!("{label}: {} ({resolved}: {candidates})", raw.trim())
    }

    fn import_background(&mut self, raw: &str) -> Result<(), String> {
        let lang = self.model.lang;
        let empty_message = || {
            tr(
                lang,
                "请输入图片路径（或 backgrounds 目录下的文件名）",
                "enter an image path (or a file name in backgrounds/)",
            )
            .to_string()
        };
        if raw.trim().is_empty() {
            return Err(empty_message());
        }
        let normalized = normalize_background_input(raw);
        if normalized.is_empty() {
            return Err(empty_message());
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dir = self.paths.backgrounds_dir();
        let cwd = std::env::current_dir().ok();
        let source = match locate_background_source(&normalized, &dir, home.as_deref(), cwd.as_deref()) {
            Ok(path) => path,
            Err(tried) => return Err(self.background_missing_message(raw, &tried)),
        };
        self.import_background_file(&source)
    }

    /// Import one concrete image file (absolute path): copy it into
    /// backgrounds/, apply it live, write the theme background fields and
    /// auto-enable kitty_z. Shared by the manual path input and the file picker.
    fn import_background_file(&mut self, source: &Path) -> Result<(), String> {
        let lang = self.model.lang;
        if !settings::image_supported(source) {
            return Err(tr(
                lang,
                "仅支持 png / jpg / webp 图片",
                "supported formats: png / jpg / webp",
            )
            .to_string());
        }
        let dir = self.paths.backgrounds_dir();
        let file_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "invalid file name".to_string())?
            .to_string();
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let target = dir.join(&file_name);
        let same = match (source.canonicalize(), target.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => source == target,
        };
        if !same {
            std::fs::copy(source, &target)
                .map_err(|e| format!("{}: {e}", target.display()))?;
        }
        let mut spec = settings::current_spec(self.model);
        spec.image = file_name;
        self.model.background = Some(spec.clone());
        self.model.settings.edit = None;
        self.persist_background(false, &settings::position_label(&spec), true);
        Ok(())
    }

    fn apply_settings_command(&mut self, command: SettingsCommand) {
        match command {
            SettingsCommand::None | SettingsCommand::StartImport => {}
            SettingsCommand::OpenFilePicker => self.open_file_picker(PickerMode::Image),
            SettingsCommand::ApplyTheme(name) => self.apply_theme(&name, true),
            SettingsCommand::ApplyLang(lang) => self.set_language(lang),
            SettingsCommand::PersistBackground {
                clear,
                position,
                enable_kitty_z,
            } => self.persist_background(clear, &position, enable_kitty_z),
            SettingsCommand::PersistUiBool(key, value) => {
                if let Err(error) = crate::config::write_ui_bool_to_paths(self.paths, key, value) {
                    let message = tr(self.model.lang, "无法写入配置：", "cannot write config: ").to_string();
                    self.model.push_toast(NoticeKind::Warning, format!("{message}{error}"), self.now);
                }
                self.model.mark_dirty();
            }
            SettingsCommand::PersistUiString(key, value) => {
                if let Err(error) = crate::config::write_ui_string_to_paths(self.paths, key, value) {
                    let message = tr(self.model.lang, "无法写入配置：", "cannot write config: ").to_string();
                    self.model.push_toast(NoticeKind::Warning, format!("{message}{error}"), self.now);
                }
                self.model.mark_dirty();
            }
            SettingsCommand::Message(message) => {
                self.model.settings.message = Some(message);
                self.model.mark_dirty();
            }
        }
        settings::normalize(self.model);
    }


    fn update_overlay<F: FnOnce(&mut Overlay)>(&mut self, edit: F) {
        if let Some(top) = self.model.overlays.top_mut() {
            edit(top);
        }
        self.model.mark_dirty();
    }

    fn dismiss_guide(&mut self) {
        // The guide marker is persisted by App::tick once the overlay closes.
        self.model.close_overlay(self.now);
    }

    fn palette_len(&self, query: &str, category: usize) -> usize {
        let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
        palette::filter(&items, query, category, 200).len()
    }

    fn palette_activate(&mut self, query: &str, sel: usize, category: usize) {
        let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
        let filtered = palette::filter(&items, query, category, 200);
        let picked = filtered
            .get(sel.min(filtered.len().saturating_sub(1)))
            .and_then(|index| items.get(*index).cloned());
        self.model.close_overlay(self.now);
        let Some(item) = picked else {
            return;
        };
        match item.payload {
            PalettePayload::Action(action) => self.run_action(&action),
            PalettePayload::Track(path) => {
                let command = RpcCommand::Play {
                    paths: vec![path],
                    autoplay: true,
                };
                self.send(command);
            }
            PalettePayload::Group(key) => {
                let index = self
                    .model
                    .rows
                    .iter()
                    .position(|row| matches!(row, Row::Group(group) if group.key == key));
                match index {
                    Some(index) => {
                        self.model.set_sel(index);
                        self.model.focus = Focus::List;
                        self.model.mark_dirty();
                    }
                    None => {
                        let message = tr(
                            self.model.lang,
                            "当前视图里没有这个分组",
                            "that group is not in the current view",
                        )
                        .to_string();
                        self.model.push_toast(NoticeKind::Info, message, self.now);
                    }
                }
            }
            PalettePayload::Playlist(name) => {
                let command = RpcCommand::Playlist {
                    action: PlaylistAction::Play { name },
                };
                self.send(command);
                self.refresh_playlists();
            }
            PalettePayload::Theme(name) => self.apply_theme(&name, true),
        }
    }

    // ---- keyboard --------------------------------------------------------

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q'))
        {
            self.run_action("quit");
            return;
        }
        let settings_active = self.model.overlays.is_empty()
            && self.model.view == BrowseView::Settings;
        if settings_active {
            if self.model.settings.edit.is_some() {
                self.settings_edit_key(key);
                return;
            }
            if self.settings_key(key) {
                return;
            }
        }
        if self.model.overlays.has_text_input() {
            if self.overlay_text_key(key, self.now) {
                return;
            }
        } else if self.model.searching && self.search_key(key, self.now) {
            return;
        }
        if self.model.banner.is_some()
            && self.model.overlays.is_empty()
            && !self.model.searching
            && matches!(key.code, KeyCode::Char('x'))
            && !key.modifiers.contains(KeyModifiers::CONTROL)
        {
            // The banner row advertises [x] (design §4.16).
            self.model.clear_banner();
            return;
        }
        if !self.model.overlays.is_empty() {
            // Design §9.4 Q1: with an overlay open the detach key closes the
            // top overlay instead of leaving the UI.
            if let Some(action) = self.model.keymap.resolve(&key) {
                if action == "detach" {
                    self.model.close_overlay(self.now);
                    return;
                }
            }
            if self.overlay_key(key, self.now) {
                return;
            }
        }
        if let Some(action) = self.model.keymap.resolve(&key) {
            self.run_action(&action);
        }
    }

    /// Handle a bracketed-paste payload. Routes the text to whichever text
    /// input is active (settings import field, overlay text inputs, search
    /// box) and ignores paste elsewhere. Multi-line payloads are folded into
    /// single-line input so a copied path never submits early.
    pub fn on_paste(&mut self, text: &str) {
        let settings_active = self.model.overlays.is_empty()
            && self.model.view == BrowseView::Settings;
        if settings_active {
            if self.model.settings.edit.is_some() {
                let clean = paste_single_line(text);
                if let Some(edit) = self.model.settings.edit.as_mut() {
                    edit.text.push_str(&clean);
                    edit.error = None;
                }
                self.model.mark_dirty();
            }
            return;
        }
        if self.model.overlays.has_text_input() {
            let clean = paste_single_line(text);
            if clean.is_empty() {
                return;
            }
            let Some(top) = self.model.overlays.top().cloned() else {
                return;
            };
            if matches!(top, Overlay::FilePicker(_)) {
                let lang = self.model.lang;
                if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                    match state.input {
                        PickerInput::Path => {
                            state.path.insert_str(&clean);
                            state.error = None;
                        }
                        PickerInput::Filter => {
                            state.filter.insert_str(&clean);
                            state.apply_filter(lang);
                        }
                        PickerInput::None => {}
                    }
                }
                self.model.mark_dirty();
                return;
            }
            match top {
                Overlay::Palette {
                    mut query,
                    category,
                    ..
                } => {
                    query.push_str(&clean);
                    self.reset_palette(query, 0, category);
                }
                Overlay::PlaylistSave { mut name, .. } => {
                    name.push_str(&clean);
                    self.set_playlist_name(name);
                }
                Overlay::OpenDir { mut input, .. } => {
                    input.push_str(&clean);
                    self.set_open_dir_input(input);
                }
                _ => {}
            }
            return;
        }
        if self.model.searching {
            let clean = paste_single_line(text);
            if !clean.is_empty() {
                let mut query = self.model.query.clone();
                query.push_str(&clean);
                self.model.set_query(query);
            }
        }
    }

    fn search_key(&mut self, key: KeyEvent, _now: Instant) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.model.clear_filter();
            }
            KeyCode::Enter => {
                self.model.commit_search();
            }
            KeyCode::Backspace => {
                let mut query = self.model.query.clone();
                query.pop();
                self.model.set_query(query);
            }
            KeyCode::Char('c') if ctrl => {
                self.model.set_query(String::new());
            }
            KeyCode::Char(c) if !ctrl => {
                let mut query = self.model.query.clone();
                query.push(c);
                self.model.set_query(query);
            }
            _ => return false,
        }
        true
    }

    fn overlay_text_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let Some(top) = self.model.overlays.top().cloned() else {
            return false;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match top {
            Overlay::FilePicker(_) => self.picker_text_key(key),
            Overlay::Palette {
                mut query,
                sel,
                category,
                ..
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.model.close_overlay(now);
                    }
                    KeyCode::Enter => self.palette_activate(&query, sel, category),
                    KeyCode::Backspace => {
                        query.pop();
                        self.reset_palette(query, 0, category);
                    }
                    KeyCode::Up => {
                        self.set_palette(query, sel.saturating_sub(1), category)
                    }
                    KeyCode::Down => {
                        let last = self.palette_len(&query, category).saturating_sub(1);
                        self.set_palette(query, (sel + 1).min(last), category)
                    }
                    KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        let count = palette::CATEGORIES.len();
                        let next = (category + count - 1) % count;
                        self.reset_palette(query, 0, next);
                    }
                    KeyCode::Tab => {
                        let next = (category + 1) % palette::CATEGORIES.len();
                        self.reset_palette(query, 0, next);
                    }
                    KeyCode::BackTab => {
                        let count = palette::CATEGORIES.len();
                        let next = (category + count - 1) % count;
                        self.reset_palette(query, 0, next);
                    }
                    KeyCode::Char('c') if ctrl => {
                        self.reset_palette(String::new(), 0, category)
                    }
                    KeyCode::Char(c) if !ctrl => {
                        query.push(c);
                        self.reset_palette(query, 0, category);
                    }
                    _ => return false,
                }
                true
            }
            Overlay::PlaylistSave {
                mut name,
                from_library,
                exists,
                ..
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.model.close_overlay(now);
                    }
                    KeyCode::Enter => {
                        actions::playlist_save_submit(
                            &mut self.ctx(),
                            name.clone(),
                            from_library,
                            exists,
                        );
                        self.refresh_playlists();
                    }
                    KeyCode::Tab => self.update_overlay(|top| {
                        if let Overlay::PlaylistSave {
                            from_library,
                            error,
                            ..
                        } = top
                        {
                            *from_library = !*from_library;
                            *error = None;
                        }
                    }),
                    KeyCode::Backspace => {
                        name.pop();
                        self.set_playlist_name(name);
                    }
                    KeyCode::Char('c') if ctrl => self.set_playlist_name(String::new()),
                    KeyCode::Char(c) if !ctrl => {
                        name.push(c);
                        self.set_playlist_name(name);
                    }
                    _ => return false,
                }
                true
            }
            Overlay::OpenDir {
                mut input,
                candidates,
                sel,
                ..
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.model.close_overlay(now);
                    }
                    KeyCode::Enter => {
                        self.apply_open_dir_input(input);
                    }
                    KeyCode::Up => {
                        let next = sel.saturating_sub(1);
                        self.update_overlay(|top| {
                            if let Overlay::OpenDir { sel, .. } = top {
                                *sel = next;
                            }
                        });
                    }
                    KeyCode::Down => {
                        let last = candidates.len().saturating_sub(1);
                        let next = (sel + 1).min(last);
                        self.update_overlay(|top| {
                            if let Overlay::OpenDir { sel, .. } = top {
                                *sel = next;
                            }
                        });
                    }
                    KeyCode::Tab => {
                        if let Some(candidate) = candidates.get(sel) {
                            let filled = actions::fill_open_dir_candidate(&input, candidate);
                            // Keep the candidate list so another Tab/click can pick again.
                            self.update_overlay(|top| {
                                if let Overlay::OpenDir { input, error, .. } = top {
                                    *input = filled;
                                    *error = None;
                                }
                            });
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        self.set_open_dir_input(input);
                    }
                    KeyCode::Char('c') if ctrl => self.set_open_dir_input(String::new()),
                    KeyCode::Char(c) if !ctrl => {
                        input.push(c);
                        self.set_open_dir_input(input);
                    }
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }

    fn apply_open_dir_input(&mut self, input: String) {
        let paths: Vec<String> = input
            .split_whitespace()
            .map(expand_tilde)
            .collect();
        if paths.is_empty() {
            let message = tr(
                self.model.lang,
                "请输入至少一个目录",
                "enter at least one folder",
            )
            .to_string();
            self.update_overlay(|top| {
                if let Overlay::OpenDir { error, .. } = top {
                    *error = Some(message);
                }
            });
        } else {
            actions::set_library_roots(&mut self.ctx(), paths);
        }
    }

    // ---- file picker ------------------------------------------------------

    fn picker_rect(&self) -> Rect {
        let area = self.layout.overlay_area();
        match self.model.overlays.top() {
            Some(overlay @ Overlay::FilePicker(_)) => {
                overlay_draw::placed_rect(self.model, overlay, area, self.now)
            }
            _ => Rect::default(),
        }
    }

    fn picker_visible_rows(&self) -> usize {
        let lang = self.model.lang;
        let rect = self.picker_rect();
        match self.model.overlays.top() {
            Some(Overlay::FilePicker(state)) => {
                file_picker::geometry(rect, state, lang).list.height.max(1) as usize
            }
            _ => 1,
        }
    }

    fn open_file_picker(&mut self, mode: PickerMode) {
        let lang = self.model.lang;
        let backgrounds = self.paths.backgrounds_dir();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let start = file_picker::initial_dir(
            mode,
            &backgrounds,
            &self.model.library.roots,
            self.model.file_picker_last_dir.as_deref(),
            home.as_deref(),
        );
        let quick = file_picker::quick_locations(
            lang,
            mode,
            &backgrounds,
            &self.model.library.roots,
            home.as_deref(),
        );
        let state = FilePicker::new(mode, &start, lang).with_places(home, quick);
        self.model.open_overlay(Overlay::FilePicker(state), self.now);
    }

    fn set_picker_error(&mut self, message: String) {
        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
            state.error = Some(message);
        }
        self.model.mark_dirty();
    }

    fn picker_move_sel(&mut self, delta: i32) {
        let lang = self.model.lang;
        let visible = self.picker_visible_rows();
        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
            state.move_sel(delta, visible, lang);
        }
        self.model.mark_dirty();
    }

    fn picker_activate_selected(&mut self) {
        let lang = self.model.lang;
        let outcome = match self.model.overlays.top_mut() {
            Some(Overlay::FilePicker(state)) => state.enter_or_confirm(lang),
            _ => return,
        };
        match outcome {
            PickerActivate::Confirm => self.picker_confirm(),
            PickerActivate::Error(message) => self.set_picker_error(message),
            PickerActivate::Entered => self.model.mark_dirty(),
        }
    }

    fn picker_click_row(&mut self, index: usize, double: bool) {
        let lang = self.model.lang;
        let visible = self.picker_visible_rows();
        match self.model.overlays.top_mut() {
            Some(Overlay::FilePicker(state)) => state.set_sel(index, visible, lang),
            _ => return,
        }
        self.model.mark_dirty();
        if double {
            self.picker_activate_selected();
        }
    }

    /// Keys while the picker list (not a text field) has focus. The picker is
    /// a modal focus trap: every key is consumed so playback/stage shortcuts
    /// never fire behind it.
    fn picker_key(&mut self, key: KeyEvent) {
        let lang = self.model.lang;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let visible = self.picker_visible_rows();
        let mut activate = false;
        let mut confirm = false;
        let mut close = false;
        {
            let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() else {
                return;
            };
            if ctrl {
                if matches!(key.code, KeyCode::Char('l') | KeyCode::Char('L')) {
                    state.begin_path_input();
                }
            } else {
                match key.code {
                    KeyCode::Down | KeyCode::Char('j') => state.move_sel(1, visible, lang),
                    KeyCode::Up | KeyCode::Char('k') => state.move_sel(-1, visible, lang),
                    KeyCode::PageDown | KeyCode::Char('d') => {
                        state.move_sel(visible as i32, visible, lang)
                    }
                    KeyCode::PageUp | KeyCode::Char('u') => {
                        state.move_sel(-(visible as i32), visible, lang)
                    }
                    KeyCode::Home => state.set_sel(0, visible, lang),
                    KeyCode::Char('g') if !shift => state.set_sel(0, visible, lang),
                    KeyCode::End | KeyCode::Char('G') => {
                        let last = state.entries.len().saturating_sub(1);
                        state.set_sel(last, visible, lang);
                    }
                    KeyCode::Char('g') if shift => {
                        let last = state.entries.len().saturating_sub(1);
                        state.set_sel(last, visible, lang);
                    }
                    KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => activate = true,
                    KeyCode::Backspace | KeyCode::Char('h') | KeyCode::Left => {
                        let _ = state.go_parent(lang);
                    }
                    KeyCode::Char(' ') => confirm = true,
                    KeyCode::Char('/') => state.begin_filter_input(),
                    KeyCode::Char('.') => state.toggle_hidden(lang),
                    KeyCode::Esc => {
                        if !state.filter.text.is_empty() {
                            state.clear_filter(lang);
                        } else {
                            close = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if activate {
            self.picker_activate_selected();
        } else if confirm {
            self.picker_confirm();
        } else if close {
            self.model.close_overlay(self.now);
        }
        self.model.mark_dirty();
    }

    /// Keys while the path-jump or filter input owns the keyboard.
    fn picker_text_key(&mut self, key: KeyEvent) -> bool {
        let lang = self.model.lang;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut submit_path = false;
        {
            let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() else {
                return false;
            };
            match state.input {
                PickerInput::None => return false,
                PickerInput::Path => match key.code {
                    KeyCode::Esc => state.cancel_path_input(),
                    KeyCode::Enter => submit_path = true,
                    KeyCode::Left => state.path.left(),
                    KeyCode::Right => state.path.right(),
                    KeyCode::Home => state.path.home(),
                    KeyCode::End => state.path.end(),
                    KeyCode::Backspace => {
                        state.path.backspace();
                        state.error = None;
                    }
                    KeyCode::Delete => {
                        state.path.delete();
                        state.error = None;
                    }
                    KeyCode::Char('u') if ctrl => {
                        state.path.clear();
                        state.error = None;
                    }
                    KeyCode::Char('a') if ctrl => state.path.home(),
                    KeyCode::Char('e') if ctrl => state.path.end(),
                    KeyCode::Char(c) if !ctrl => {
                        state.path.insert_char(c);
                        state.error = None;
                    }
                    _ => {}
                },
                PickerInput::Filter => match key.code {
                    KeyCode::Esc => state.cancel_filter_input(lang),
                    KeyCode::Enter => state.commit_filter_input(),
                    KeyCode::Left => state.filter.left(),
                    KeyCode::Right => state.filter.right(),
                    KeyCode::Home => state.filter.home(),
                    KeyCode::End => state.filter.end(),
                    KeyCode::Backspace => {
                        state.filter.backspace();
                        state.apply_filter(lang);
                    }
                    KeyCode::Delete => {
                        state.filter.delete();
                        state.apply_filter(lang);
                    }
                    KeyCode::Char('u') if ctrl => {
                        state.filter.clear();
                        state.apply_filter(lang);
                    }
                    KeyCode::Char('a') if ctrl => state.filter.home(),
                    KeyCode::Char('e') if ctrl => state.filter.end(),
                    KeyCode::Char(c) if !ctrl => {
                        state.filter.insert_char(c);
                        state.apply_filter(lang);
                    }
                    _ => {}
                },
            }
        }
        if submit_path {
            self.picker_submit_path();
        }
        self.model.mark_dirty();
        true
    }

    /// Enter inside the Ctrl+L input: jump to a folder, or (image mode) jump
    /// to the parent folder and highlight a file. Missing/unreadable targets
    /// show an error and keep the current listing usable.
    fn picker_submit_path(&mut self) {
        let lang = self.model.lang;
        let Some((raw, cwd, mode)) = (match self.model.overlays.top() {
            Some(Overlay::FilePicker(state)) => {
                Some((state.path.text.clone(), state.cwd.clone(), state.mode))
            }
            _ => None,
        }) else {
            return;
        };
        if raw.trim().is_empty() {
            let message = tr(lang, "请输入路径", "enter a path").to_string();
            self.set_picker_error(message);
            return;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let backgrounds = self.paths.backgrounds_dir();
        let Some(target) =
            file_picker::resolve_path_input(&raw, home.as_deref(), &cwd, &backgrounds)
        else {
            let message = tr(lang, "请输入路径", "enter a path").to_string();
            self.set_picker_error(message);
            return;
        };
        match std::fs::metadata(&target) {
            Ok(meta) if meta.is_dir() => {
                let ok = match self.model.overlays.top_mut() {
                    Some(Overlay::FilePicker(state)) => {
                        state.filter.clear();
                        state.load_dir(&target, lang, None)
                    }
                    _ => false,
                };
                if ok {
                    if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                        state.input = PickerInput::None;
                        state.path.clear();
                    }
                }
            }
            Ok(meta) if meta.is_file() => {
                if mode == PickerMode::Folder {
                    let message = format!(
                        "{}{}",
                        tr(lang, "路径不是文件夹：", "not a folder: "),
                        target.display()
                    );
                    self.set_picker_error(message);
                    return;
                }
                let parent = target
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| cwd.clone());
                let canon_target = target.canonicalize().unwrap_or_else(|_| target.clone());
                let (ok, found) = match self.model.overlays.top_mut() {
                    Some(Overlay::FilePicker(state)) => {
                        state.filter.clear();
                        let ok = state.load_dir(&parent, lang, Some(&canon_target));
                        let found = ok
                            && state
                                .entries
                                .get(state.sel)
                                .map(|entry| {
                                    entry.path == canon_target
                                        || entry.path.canonicalize().ok().as_deref()
                                            == Some(canon_target.as_path())
                                })
                                .unwrap_or(false);
                        (ok, found)
                    }
                    _ => (false, false),
                };
                if ok {
                    if found {
                        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                            state.input = PickerInput::None;
                            state.path.clear();
                        }
                    } else {
                        let message = format!(
                            "{}{}",
                            tr(lang, "未在文件夹中找到：", "not found in folder: "),
                            target.display()
                        );
                        self.set_picker_error(message);
                    }
                }
            }
            _ => {
                let message = format!(
                    "{}{}",
                    tr(lang, "路径不存在：", "path not found: "),
                    target.display()
                );
                self.set_picker_error(message);
            }
        }
        self.model.mark_dirty();
    }

    /// Confirm / import the highlighted image, or choose the current folder.
    fn picker_confirm(&mut self) {
        let lang = self.model.lang;
        let Some((mode, selected)) = (match self.model.overlays.top() {
            Some(Overlay::FilePicker(state)) => Some((state.mode, state.selected().cloned())),
            _ => None,
        }) else {
            return;
        };
        if mode == PickerMode::Folder {
            let cwd = match self.model.overlays.top() {
                Some(Overlay::FilePicker(state)) => state.cwd.clone(),
                _ => return,
            };
            self.confirm_library_folder(cwd);
            return;
        }
        let Some(entry) = selected else {
            self.set_picker_error(
                tr(lang, "没有可选择的项目", "nothing to select").to_string(),
            );
            return;
        };
        if entry.kind != EntryKind::Image {
            self.set_picker_error(
                tr(
                    lang,
                    "仅支持 png / jpg / jpeg / webp 图片",
                    "supported formats: png / jpg / jpeg / webp",
                )
                .to_string(),
            );
            return;
        }
        match self.import_background_file(&entry.path) {
            Ok(()) => {
                self.model.file_picker_last_dir = entry.path.parent().map(Path::to_path_buf);
                self.model.settings.edit = None;
                self.model.settings.message = None;
                self.model.close_overlay(self.now);
                self.refresh_settings_lists();
                let message =
                    tr(lang, "背景图片已导入", "background image imported").to_string();
                self.model.push_toast(NoticeKind::Info, message, self.now);
            }
            Err(message) => self.set_picker_error(message),
        }
    }

    /// Folder mode confirmation: SetLibraryRoots (same RPC as the old path
    /// modal), close the modal and request a library refresh.
    fn confirm_library_folder(&mut self, cwd: PathBuf) {
        let lang = self.model.lang;
        let path = cwd.to_string_lossy().into_owned();
        match self.client.request(RpcCommand::SetLibraryRoots { paths: vec![path] }) {
            Ok(_) => {
                self.model.pending_library_refresh = true;
                self.model.file_picker_last_dir = Some(cwd);
                self.model.close_overlay(self.now);
                let message =
                    tr(lang, "已更新曲库目录", "library folders updated").to_string();
                self.model.push_toast(NoticeKind::Info, message, self.now);
            }
            Err(error) => {
                let message = error.message();
                self.set_picker_error(message);
            }
        }
    }

    /// Update palette query/selection while keeping the stored window scroll
    /// (used by wheel, clicks and arrow keys so the list does not jump).
    fn set_palette(&mut self, query: String, sel: usize, category: usize) {
        self.update_overlay(|top| {
            if let Overlay::Palette {
                query: slot,
                sel: sel_slot,
                category: category_slot,
                ..
            } = top
            {
                *slot = query;
                *sel_slot = sel;
                *category_slot = category;
            }
        });
    }

    /// Same as `set_palette` but resets the window to the top (typing, Tab).
    fn reset_palette(&mut self, query: String, sel: usize, category: usize) {
        self.update_overlay(|top| {
            if let Overlay::Palette {
                query: slot,
                sel: sel_slot,
                category: category_slot,
                scroll,
            } = top
            {
                *slot = query;
                *sel_slot = sel;
                *category_slot = category;
                *scroll = 0;
            }
        });
    }

    fn set_playlist_name(&mut self, name: String) {
        self.update_overlay(|top| {
            if let Overlay::PlaylistSave {
                name: slot,
                error,
                exists,
                ..
            } = top
            {
                *slot = name;
                *error = None;
                *exists = false;
            }
        });
    }

    fn set_open_dir_input(&mut self, input: String) {
        let candidates = actions::open_dir_candidates(&input, &self.model.library.roots);
        self.update_overlay(|top| {
            if let Overlay::OpenDir {
                input: slot,
                error,
                candidates: cand_slot,
                sel,
                scroll,
            } = top
            {
                *slot = input;
                *error = None;
                *cand_slot = candidates;
                *sel = 0;
                *scroll = 0;
            }
        });
    }

    fn overlay_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let Some(top) = self.model.overlays.top().cloned() else {
            return false;
        };
        match top {
            Overlay::FilePicker(_) => {
                self.picker_key(key);
                true
            }
            Overlay::Help { scroll } => {
                let max = overlay_draw::help_max_scroll(self.model, self.layout);
                let next = match key.code {
                    KeyCode::Up => scroll.saturating_sub(1),
                    KeyCode::Down => (scroll + 1).min(max),
                    KeyCode::PageUp => scroll.saturating_sub(10),
                    KeyCode::PageDown => (scroll + 10).min(max),
                    KeyCode::Home => 0,
                    KeyCode::End => max,
                    _ => return false,
                };
                self.update_overlay(|top| {
                    if let Overlay::Help { scroll } = top {
                        *scroll = next;
                    }
                });
                true
            }
            Overlay::Guide => {
                match key.code {
                    KeyCode::Enter | KeyCode::Esc => self.dismiss_guide(),
                    KeyCode::Char('q') => self.model.exit = Some(Exit::GuideQuit),
                    KeyCode::Char('o') => {
                        let url = crate::guide::terminals()
                            .first()
                            .map(|terminal| terminal.url)
                            .unwrap_or("https://sw.kovidgoyal.net/kitty/");
                        let _ = Command::new("open").arg(url).spawn();
                    }
                    KeyCode::Char('?') => {}
                    _ => return false,
                }
                true
            }
            Overlay::PlaylistOpen { playlists, sel, .. } => {
                let last = playlists.len().saturating_sub(1);
                match key.code {
                    KeyCode::Up => {
                        let next = sel.saturating_sub(1);
                        if next != sel {
                            self.select_playlist(next);
                        }
                    }
                    KeyCode::Down => {
                        let next = (sel + 1).min(last);
                        if next != sel {
                            self.select_playlist(next);
                        }
                    }
                    KeyCode::PageUp => {
                        self.update_overlay(|top| {
                            if let Overlay::PlaylistOpen { detail_scroll, .. } = top {
                                *detail_scroll = detail_scroll.saturating_sub(5);
                            }
                        });
                    }
                    KeyCode::PageDown => {
                        self.update_overlay(|top| {
                            if let Overlay::PlaylistOpen { detail_scroll, .. } = top {
                                *detail_scroll = detail_scroll.saturating_add(5);
                            }
                        });
                    }
                    KeyCode::Enter => {
                        actions::playlist_play_selected(&mut self.ctx());
                        self.refresh_playlists();
                    }
                    KeyCode::Delete | KeyCode::Char('x') => {
                        actions::playlist_remove_selected(&mut self.ctx());
                        self.refresh_playlists();
                    }
                    KeyCode::Esc => {
                        self.model.close_overlay(now);
                    }
                    _ => return false,
                }
                true
            }
            Overlay::Menu { sel, scroll } => {
                let total = MenuAction::ALL.len();
                let visible = self.menu_visible_rows();
                let last = total.saturating_sub(1);
                let next;
                let mut next_scroll = scroll;
                match key.code {
                    KeyCode::Esc => {
                        self.model.close_overlay(now);
                        return true;
                    }
                    KeyCode::Up => next = sel.saturating_sub(1),
                    KeyCode::Down => next = (sel + 1).min(last),
                    KeyCode::PageUp => next = sel.saturating_sub(visible),
                    KeyCode::PageDown => next = (sel + visible).min(last),
                    KeyCode::Home => next = 0,
                    KeyCode::End => next = last,
                    KeyCode::Enter => {
                        let action = MenuAction::ALL[sel.min(last)];
                        self.execute_menu_action(action);
                        return true;
                    }
                    _ => return false,
                }
                next_scroll = overlay_draw::selection_window(next_scroll, next, visible, total);
                self.update_overlay(|top| {
                    if let Overlay::Menu { sel, scroll } = top {                        *sel = next;                        *scroll = next_scroll;
                    }
                });
                true
            }
            Overlay::Error { .. } => {
                match key.code {
                    KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => {
                        self.model.close_overlay(now);
                    }
                    _ => return false,
                }
                true
            }
            Overlay::SessionEnded { .. } => {
                match key.code {
                    KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => {
                        self.model.exit = Some(Exit::Detach)
                    }
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }

    fn select_playlist(&mut self, index: usize) {
        self.update_overlay(|top| {
            if let Overlay::PlaylistOpen {
                sel,
                confirm_delete,
                detail_scroll,
                ..
            } = top
            {
                *sel = index;
                *confirm_delete = false;
                *detail_scroll = 0;
            }
        });
        actions::playlist_refresh_detail(&mut self.ctx());
    }

    fn activate_overlay_button(&mut self, action: overlay_draw::OverlayButton) {
        use overlay_draw::OverlayButton::*;
        match action {
            Save => {
                if let Some(Overlay::PlaylistSave {
                    name,
                    from_library,
                    exists,
                    ..
                }) = self.model.overlays.top().cloned()
                {
                    actions::playlist_save_submit(&mut self.ctx(), name, from_library, exists);
                    self.refresh_playlists();
                }
            }
            ToggleSource => self.update_overlay(|top| {
                if let Overlay::PlaylistSave {
                    from_library,
                    error,
                    exists,
                    ..
                } = top
                {
                    *from_library = !*from_library;
                    *error = None;
                    *exists = false;
                }
            }),
            Cancel | Close => {
                self.model.close_overlay(self.now);
            }
            Apply => {
                if let Some(Overlay::OpenDir { input, .. }) = self.model.overlays.top().cloned() {
                    self.apply_open_dir_input(input);
                }
            }
            Play => {
                actions::playlist_play_selected(&mut self.ctx());
                self.refresh_playlists();
            }
            Delete => {
                actions::playlist_remove_selected(&mut self.ctx());
                self.refresh_playlists();
            }
            Quit => {
                self.model.exit = Some(Exit::Detach);
            }
        }
    }

    fn settings_edit_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.model.settings.edit = None;
                self.model.settings.message = None;
                self.model.mark_dirty();
            }
            KeyCode::Enter => {
                let text = self
                    .model
                    .settings
                    .edit
                    .as_ref()
                    .map(|edit| edit.text.clone())
                    .unwrap_or_default();
                match self.import_background(&text) {
                    Ok(()) => {
                        self.model.settings.edit = None;
                        self.model.settings.message = None;
                        self.refresh_settings_lists();
                    }
                    Err(error) => {
                        if let Some(edit) = self.model.settings.edit.as_mut() {
                            edit.error = Some(error);
                        }
                        self.model.mark_dirty();
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(edit) = self.model.settings.edit.as_mut() {
                    edit.text.pop();
                    edit.error = None;
                }
                self.model.mark_dirty();
            }
            KeyCode::Char('u') if ctrl => {
                if let Some(edit) = self.model.settings.edit.as_mut() {
                    edit.text.clear();
                    edit.error = None;
                }
                self.model.mark_dirty();
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(edit) = self.model.settings.edit.as_mut() {
                    edit.text.push(c);
                    edit.error = None;
                }
                self.model.mark_dirty();
            }
            _ => {}
        }
    }

    fn settings_key(&mut self, key: KeyEvent) -> bool {
        let Some(action) = self.model.keymap.resolve(&key) else {
            return false;
        };
        match action.as_str() {
            "move_up" => {
                settings::move_sel(self.model, -1);
                true
            }
            "move_down" => {
                settings::move_sel(self.model, 1);
                true
            }
            "page_up" => {
                let step = settings::visible_rows(self.layout).max(1) as i32;
                settings::move_sel(self.model, -step);
                true
            }
            "page_down" => {
                let step = settings::visible_rows(self.layout).max(1) as i32;
                settings::move_sel(self.model, step);
                true
            }
            "home" => {
                settings::move_home(self.model);
                true
            }
            "end" => {
                settings::move_end(self.model);
                true
            }
            "seek_backward" => {
                let command = settings::adjust_selected(self.model, -1);
                self.apply_settings_command(command);
                true
            }
            "seek_forward" => {
                let command = settings::adjust_selected(self.model, 1);
                self.apply_settings_command(command);
                true
            }
            "play_selected" | "play_pause" => {
                let command = settings::activate_selected(self.model);
                self.apply_settings_command(command);
                true
            }
            "back" => {
                let back = self.model.settings_return_view();
                self.model.set_view(back);
                self.model.mark_dirty();
                true
            }
            "search" => {
                self.model.settings.message = Some(
                    tr(
                        self.model.lang,
                        "设置页不支持搜索过滤，请用 ↑↓ 选择",
                        "search is not available on the settings page; use up/down",
                    )
                    .to_string(),
                );
                self.model.mark_dirty();
                true
            }
            // Tab / Shift-Tab move through settings rows instead of switching
            // music tracks while the settings page is open.
            "next" => {
                settings::move_sel(self.model, 1);
                true
            }
            "prev" => {
                settings::move_sel(self.model, -1);
                true
            }
            // Swallow playback / queue toggles that would otherwise change
            // music behind the settings page. Navigation/openers (help,
            // palette, playlists, cycle_view, detach, ...) and the stage
            // visibility toggles (cover / spectrum / lyrics) still fall
            // through to the normal action dispatch.
            "seek_backward_long"
            | "seek_forward_long"
            | "volume_down"
            | "volume_up"
            | "mute"
            | "mode_seq"
            | "mode_rev"
            | "mode_shuffle"
            | "mode_one"
            | "mode_all"
            | "cycle_mode"
            | "cycle_repeat"
            | "cycle_sort"
            | "queue_view"
            | "play_next"
            | "add_to_queue"
            | "remove_from_queue"
            | "queue_move_up"
            | "queue_move_down"
            | "clear_queue"
            | "goto_now"
            | "toggle_follow"
            | "focus_cycle"
            | "focus_prev"
            | "stage_cycle" => true,
            _ => false,
        }
    }

    fn menu_visible_rows(&self) -> usize {
        let area = self.layout.overlay_area();
        let rect = overlay_draw::rect_for(
            &Overlay::Menu {
                sel: 0,
                scroll: 0,
            },
            area,
        );
        overlay_draw::modal_content_rect(rect).height.max(1) as usize
    }

    fn switch_view(&mut self, view: BrowseView) {
        self.model.set_view(view);
        self.model.focus = Focus::List;
        self.refresh_settings_lists();
        self.model.mark_dirty();
    }

    fn toggle_queue_panel(&mut self) {
        if self.model.view_hides_queue() {
            let message = tr(
                self.model.lang,
                "当前视图不显示队列",
                "the queue is hidden in this view",
            )
            .to_string();
            self.model.push_toast(NoticeKind::Info, message, self.now);
            return;
        }
        let was_open = self.model.queue_expanded && !self.model.left_collapsed;
        if self.model.toggle_queue() {
            self.model.focus = if was_open {
                Focus::List
            } else {
                Focus::Queue
            };
            self.model.mark_dirty();
        }
    }

    fn execute_menu_action(&mut self, action: MenuAction) {
        let now = self.now;
        self.model.close_overlay(now);
        match action {
            MenuAction::Search => self.run_action("search"),
            MenuAction::PlaylistOpen => self.run_action("playlist_open"),
            MenuAction::PlaylistSave => self.run_action("playlist_save"),
            MenuAction::OpenDir => self.run_action("open_dir"),
            MenuAction::Palette => self.run_action("command_palette"),
            MenuAction::Help => self.run_action("help"),
            MenuAction::TerminalGuide => self.run_action("terminal_guide"),
            MenuAction::Settings => self.switch_view(BrowseView::Settings),
            MenuAction::ToggleQueue => self.toggle_queue_panel(),
            MenuAction::ToggleStage => self.model.toggle_stage(),
            MenuAction::ToggleLyrics => self.run_action("toggle_lyrics"),
            MenuAction::ToggleCover => self.run_action("toggle_cover"),
        }
    }

    fn on_header_action(&mut self, action: header_draw::HeaderAction) {
        use header_draw::HeaderAction::*;
        match action {
            View(view) => self.switch_view(view),
            CycleView => self.run_action("cycle_view"),
            ToggleLeft => self.model.toggle_left(),
            ToggleStage => self.model.toggle_stage(),
            ToggleQueue => self.toggle_queue_panel(),
            TogglePlay => self.run_action("play_pause"),
            Search => self.run_action("search"),
            PlaylistOpen => self.run_action("playlist_open"),
            Palette => self.run_action("command_palette"),
            Menu => {
                let now = self.now;
                if matches!(self.model.overlays.top(), Some(Overlay::Menu { .. })) {
                    self.model.close_overlay(now);
                } else {
                    self.model
                        .open_overlay(Overlay::Menu { sel: 0, scroll: 0 }, now);
                }
            }
            Help => self.run_action("help"),
            CycleMode => self.run_action("cycle_mode"),
            Mute => self.run_action("mute"),
        }
        self.model.mark_dirty();
    }

    fn click_settings(&mut self, x: u16, y: u16) {
        if self.model.settings.edit.is_some() {
            let hit = settings::hit(self.model, self.layout, x, y);
            let same_import = matches!(
                &hit,
                SettingsHit::Row {
                    action: SettingsAction::ImportBackground,
                    ..
                }
            );
            if !same_import {
                self.model.settings.edit = None;
            }
        }
        settings::normalize(self.model);
        let hit = settings::hit(self.model, self.layout, x, y);
        match hit {
            SettingsHit::None => {
                self.model.focus = Focus::List;
                self.model.settings.message = None;
                self.model.mark_dirty();
            }
            SettingsHit::Row { line, action } => {
                self.model.settings.sel = line;
                self.model.settings.message = None;
                if !matches!(action, SettingsAction::ImportBackground) {
                    self.model.settings.edit = None;
                }
                let command = settings::activate(self.model, action);
                self.apply_settings_command(command);
                settings::normalize(self.model);
                self.model.mark_dirty();
            }
            SettingsHit::Slider {
                line,
                kind,
                part,
                drag,
            } => {
                self.model.settings.sel = line;
                self.model.settings.message = None;
                self.model.settings.edit = None;
                let had_background = self.model.background.is_some();
                let command = match part {
                    SliderPart::Minus => settings::adjust_selected(self.model, -1),
                    SliderPart::Plus => settings::adjust_selected(self.model, 1),
                    SliderPart::Drag => {
                        let clamped = x.clamp(drag.x, drag.x + drag.width.saturating_sub(1));
                        settings::set_slider_from_x(self.model, kind, drag, clamped)
                    }
                };
                if matches!(part, SliderPart::Drag) && had_background {
                    self.model.drag_handle = DragHandle::SettingsSlider(kind);
                }
                self.apply_settings_command(command);
                self.model.mark_dirty();
            }
        }
    }

    fn drag_left_divider(&mut self, x: u16) {
        let body = self.layout.body;
        if body.width == 0 {
            return;
        }
        let max_left = body
            .width
            .saturating_sub(layout::DIVIDER_COLS + layout::STAGE_MIN_COLS)
            .max(layout::LEFT_MIN_COLS);
        let x = x.clamp(body.x, body.x + body.width.saturating_sub(1));
        if self.model.left_collapsed {
            let want = x.saturating_sub(body.x);
            if want >= layout::LEFT_MIN_COLS {
                self.model.left_collapsed = false;
                self.model.left_pref = Some(want.min(max_left));
            }
            self.model.mark_dirty();
            return;
        }
        if self.model.stage_collapsed {
            let left_w = x.saturating_sub(body.x).min(body.width.saturating_sub(1));
            let stage_w = body.width.saturating_sub(layout::DIVIDER_COLS + left_w);
            if stage_w >= layout::STAGE_MIN_COLS {
                self.model.stage_collapsed = false;
                self.model.left_pref = Some(left_w.clamp(layout::LEFT_MIN_COLS, max_left));
            }
            self.model.mark_dirty();
            return;
        }
        let want = x.saturating_sub(body.x);
        if want < layout::LEFT_MIN_COLS {
            self.model.left_collapsed = true;
            if self.model.focus == Focus::Queue {
                self.model.focus = Focus::List;
            }
        } else if want > max_left {
            self.model.stage_collapsed = true;
            self.model.left_pref = Some(max_left);
        } else {
            self.model.left_pref = Some(want);
        }
        self.model.mark_dirty();
    }

    fn drag_queue_divider(&mut self, y: u16) {
        let Some(left) = self.layout.left else {
            return;
        };
        if left.height == 0 {
            return;
        }
        let mouse_y = y.clamp(left.y, left.y + left.height.saturating_sub(1));
        let bottom = left.y + left.height;
        let want = bottom.saturating_sub(mouse_y + 1);
        let max_q = left
            .height
            .saturating_sub(1 + 3)
            .max(layout::QUEUE_MIN_ROWS)
            .min(left.height.saturating_sub(2).max(1));
        if want < layout::QUEUE_MIN_ROWS {
            self.model.queue_expanded = false;
            if self.model.focus == Focus::Queue {
                self.model.focus = Focus::List;
            }
        } else {
            self.model.queue_expanded = true;
            self.model.queue_pref_height = Some(want.min(max_q));
            self.model.focus = Focus::Queue;
        }
        self.model.mark_dirty();
    }

    fn drag_settings_slider(&mut self, kind: SliderKind, x: u16) {
        let Some(area) = self.layout.list else {
            return;
        };
        settings::normalize(self.model);
        let visible = settings::visible_rows(self.layout);
        let lines = settings::lines(self.model);
        let Some(index) = lines
            .iter()
            .position(|line| matches!(line.slider, Some((k, _, _)) if k == kind))
        else {
            return;
        };
        let scroll = self.model.settings.scroll;
        if visible == 0 || index < scroll || index >= scroll + visible {
            return;
        }
        let row = Rect::new(area.x, area.y + (index - scroll) as u16, area.width, 1);
        let hit = settings::slider_hit(row);
        if hit.drag.width == 0 {
            return;
        }
        let clamped = x.clamp(hit.drag.x, hit.drag.x + hit.drag.width.saturating_sub(1));
        let command = settings::set_slider_from_x(self.model, kind, hit.drag, clamped);
        self.apply_settings_command(command);
    }

    // ---- mouse -----------------------------------------------------------

    pub fn on_mouse(&mut self, mouse: MouseEvent) {
        if !self.model.cfg.ui.mouse {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll(1, mouse.column, mouse.row),
            MouseEventKind::ScrollUp => self.scroll(-1, mouse.column, mouse.row),
            MouseEventKind::Down(MouseButton::Left) => self.click(mouse.column, mouse.row),
            MouseEventKind::Drag(MouseButton::Left) => self.drag(mouse.column, mouse.row),
            MouseEventKind::Up(MouseButton::Left) => {
                self.release();
            }
            _ => {}
        }
    }

    fn scroll(&mut self, direction: i32, x: u16, y: u16) {
        if let Some(top) = self.model.overlays.top().cloned() {
            self.scroll_overlay(&top, direction, x, y);
            return;
        }
        let lines = self.model.cfg.ui.scroll_lines.max(1) as i32 * direction;
        // Settings page.
        if self.model.view == BrowseView::Settings {
            if let Some(panel) = self.layout.list {
                if inside(panel, x, y) {
                    settings::move_sel(self.model, lines);
                }
            }
            return;
        }
        // Header volume badge: wheel adjusts volume.
        for (rect, action) in header_draw::hit_rects(self.model, self.layout, self.now) {
            if inside(rect, x, y) {
                match action {
                    header_draw::HeaderAction::Mute => {
                        self.run_action(if direction > 0 { "volume_up" } else { "volume_down" });
                        return;
                    }
                    _ => {}
                }
            }
        }
        // Expanded queue panel.
        if let Some(panel) = queue_draw::panel_rect(self.model, self.layout) {
            if inside(panel, x, y) {
                self.model.move_queue_sel(lines);
                return;
            }
        }
        // Lyrics column.
        if self.model.show_lyrics {
            if let Some(area) = self.layout.lyrics {
                if inside(area, x, y) {
                    if let Some(body_h) = stage_draw::lyrics_body_height(self.model, self.layout) {
                        let base =
                            stage_draw::lyrics_effective_scroll(self.model, body_h, self.now);
                        self.model.scroll_lyrics_from(base, lines, self.now);
                    }
                    return;
                }
            }
        }
        // List panel (including its header row).
        if let Some(panel) = self.layout.list {
            if inside(panel, x, y) {
                self.model.move_sel(lines);
            }
        }
    }

    fn scroll_overlay(&mut self, overlay: &Overlay, direction: i32, x: u16, y: u16) {
        let area = self.layout.overlay_area();
        let rect = overlay_draw::placed_rect(self.model, overlay, area, self.now);
        let lines = self.model.cfg.ui.scroll_lines.max(1) as i32 * direction;
        match overlay {
            Overlay::Help { scroll } => {
                let max = overlay_draw::help_max_scroll(self.model, self.layout);
                let next = ((*scroll as i64) + lines as i64).clamp(0, max as i64) as usize;
                self.update_overlay(|top| {
                    if let Overlay::Help { scroll } = top {
                        *scroll = next;
                    }
                });
            }
            Overlay::Palette {
                query,
                sel,
                category,
                ..
            } => {
                let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
                let filtered = palette::filter(&items, query, *category, 200);
                if filtered.is_empty() {
                    return;
                }
                let next =
                    ((*sel as i64) + direction as i64).clamp(0, filtered.len() as i64 - 1) as usize;
                self.set_palette(query.clone(), next, *category);
            }
            Overlay::PlaylistOpen {
                playlists,
                sel,
                detail,
                detail_scroll,
                ..
            } => {
                let (_, left, right, _) = overlay_draw::playlist_geometry(rect);
                if inside(right, x, y) {
                    let total = detail.as_ref().map(|d| d.entries.len()).unwrap_or(0);
                    let max = total.saturating_sub(1);
                    let next = ((*detail_scroll as i64) + lines as i64).clamp(0, max as i64) as usize;
                    self.update_overlay(|top| {
                        if let Overlay::PlaylistOpen { detail_scroll, .. } = top {
                            *detail_scroll = next;
                        }
                    });
                } else if inside(left, x, y) && !playlists.is_empty() {
                    let next = ((*sel as i64) + direction as i64)
                        .clamp(0, playlists.len() as i64 - 1) as usize;
                    if next != *sel {
                        self.select_playlist(next);
                    }
                }
            }
            Overlay::OpenDir {
                candidates, sel, ..
            } => {
                if candidates.is_empty() {
                    return;
                }
                let next = ((*sel as i64) + direction as i64)
                    .clamp(0, candidates.len() as i64 - 1) as usize;
                self.update_overlay(|top| {
                    if let Overlay::OpenDir { sel, .. } = top {
                        *sel = next;
                    }
                });
            }
            Overlay::FilePicker(state) => {
                if state.input == PickerInput::Path || !inside(rect, x, y) {
                    return;
                }
                self.picker_move_sel(lines);
            }
            Overlay::Menu { sel, scroll } => {
                let total = MenuAction::ALL.len();
                let visible = self.menu_visible_rows();
                let next = ((*sel as i64) + direction as i64).clamp(0, total as i64 - 1) as usize;
                let next_scroll = overlay_draw::selection_window(*scroll, next, visible, total);
                self.update_overlay(|top| {
                    if let Overlay::Menu { sel, scroll } = top {
                        *sel = next;
                        *scroll = next_scroll;
                    }
                });
            }
            Overlay::Drawer { what } => match what {
                DrawerKind::Queue => self.model.move_queue_sel(lines),
                DrawerKind::Lyrics => {
                    let content = overlay_draw::modal_content_rect(rect);
                    let body_h = content.height.saturating_sub(1) as usize;
                    let base = stage_draw::lyrics_effective_scroll(self.model, body_h, self.now);
                    self.model.scroll_lyrics_from(base, lines, self.now);
                }
                DrawerKind::Cover => {}
            },
            _ => {}
        }
    }

    fn click(&mut self, x: u16, y: u16) {
        let double = self
            .model
            .last_click
            .map(|(at, cx, cy)| {
                cx == x
                    && cy == y
                    && self.now.saturating_duration_since(at) < Duration::from_millis(400)
            })
            .unwrap_or(false);
        self.model.last_click = Some((self.now, x, y));

        if let Some(top) = self.model.overlays.top().cloned() {
            self.click_overlay(&top, x, y, double);
            return;
        }

        // Progress bar: press starts the preview; release commits the seek.
        if let Some(rect) = self.layout.progress {
            if inside(rect, x, y) {
                if self.model.cfg.ui.progress_click_seek {
                    let duration = self.model.duration_ms();
                    if duration > 0 && rect.width > 0 {
                        self.model.dragging_progress = true;
                        self.model.drag_seek = Some(progress_ms_at(rect, x, duration));
                        self.model.mark_dirty();
                    }
                }
                return;
            }
        }

        // Header buttons (view tabs, s/t/v toggles, overlays, mode, volume, lamp).
        for (rect, action) in header_draw::hit_rects(self.model, self.layout, self.now) {
            if inside(rect, x, y) {
                self.on_header_action(action);
                return;
            }
        }

        // Transport buttons (prev / play-pause / next).
        for (rect, action) in footer_draw::transport_buttons(self.model, self.layout) {
            if inside(rect, x, y) {
                match action {
                    footer_draw::TransportAction::Prev => self.run_action("prev"),
                    footer_draw::TransportAction::PlayPause => self.run_action("play_pause"),
                    footer_draw::TransportAction::Next => self.run_action("next"),
                }
                return;
            }
        }

        // Vertical divider / edge handle: start a width drag.
        if let Some(rect) = self.layout.left_divider {
            if inside(rect, x, y) {
                self.model.drag_handle = DragHandle::LeftDivider;
                self.model.mark_dirty();
                return;
            }
        }

        // Queue divider row: start a height drag.
        if let Some(divider) = self.layout.queue_divider {
            if inside(divider, x, y) {
                self.model.drag_handle = DragHandle::QueueDivider;
                self.model.mark_dirty();
                return;
            }
        }

        // Collapsed queue bar: click anywhere on the bar to expand (and allow a        // drag upward right away).
        if let Some(bar) = self.layout.queue_bar {
            if inside(bar, x, y) {
                self.model.drag_handle = DragHandle::QueueDivider;
                self.toggle_queue_panel();
                return;
            }
        }

        // Settings page.
        if self.model.view == BrowseView::Settings {
            if let Some(area) = self.layout.list {
                if inside(area, x, y) {
                    self.click_settings(x, y);
                    return;
                }
            }
        }

        // Expanded queue panel.
        if let Some(panel) = queue_draw::panel_rect(self.model, self.layout) {
            if inside(panel, x, y) {
                if let Some(rows) = queue_draw::rows_rect_in(panel) {
                    if inside(rows, x, y) {
                        let line = (y - rows.y) as usize;
                        let index = self.model.queue_offset + line;
                        if self.model.queue_entry(index).is_some() {
                            self.model.queue_sel = index;
                            self.model.focus = Focus::Queue;
                            self.model.mark_dirty();
                            if double {
                                actions::queue_play_selected(&mut self.ctx());
                            }
                        }
                    } else {
                        self.model.focus = Focus::Queue;
                        self.model.mark_dirty();
                    }
                }
                return;
            }
        }

        // List panel and its rows.
        if let Some(panel) = self.layout.list {
            if inside(panel, x, y) {
                if let Some(rows) = list_draw::rows_rect(self.layout) {
                    if inside(rows, x, y) {
                        let line = (y - rows.y) as usize;
                        let index = self.model.offset + line;
                        if index < self.model.row_count() {
                            self.model.set_sel(index);
                            self.model.focus = Focus::List;
                            self.model.mark_dirty();
                            if double {
                                self.run_action("play_selected");
                            }
                        }
                    } else {
                        // Banner / search bar / breadcrumb / column header.
                        self.model.focus = Focus::List;
                        self.model.mark_dirty();
                    }
                }
                return;
            }
        }

        // Stage content: clicking the cover/info/lyrics focuses the stage.
        if let Some(area) = self.layout.stage_rect() {
            if inside(area, x, y) {
                self.model.focus = Focus::Stage;
                if let Some(rect) = self.layout.cover {
                    if inside(rect, x, y) {
                        self.model.mark_dirty();
                    }
                }
                self.model.mark_dirty();
            }
        }
    }

    fn click_overlay(&mut self, top: &Overlay, x: u16, y: u16, double: bool) {
        let area = self.layout.overlay_area();
        let rect = overlay_draw::placed_rect(self.model, top, area, self.now);
        if !inside(rect, x, y) {
            // Clicking outside a modal/popover closes it (design §6.8 table);
            // the session-ended modal needs an explicit key.
            match top {
                Overlay::SessionEnded { .. } => {}
                Overlay::Guide => self.dismiss_guide(),
                _ => {
                    self.model.close_overlay(self.now);
                }
            }
            return;
        }
        for button in overlay_draw::hint_buttons(self.model, top, rect) {
            if inside(button.rect, x, y) {
                self.activate_overlay_button(button.action);
                return;
            }
        }
        match top {
            Overlay::Palette {
                query,
                sel,
                category,
                scroll,
            } => {
                for (tab_rect, index) in overlay_draw::palette_category_rects(self.model, rect) {
                    if inside(tab_rect, x, y) {
                        self.reset_palette(query.clone(), 0, index);
                        return;
                    }
                }
                let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
                let filtered = palette::filter(&items, query, *category, 200);
                if filtered.is_empty() {
                    return;
                }
                let items_area = overlay_draw::palette_items_area(rect);
                if !inside(items_area, x, y) {
                    return;
                }
                let visible = items_area.height as usize;
                let start = overlay_draw::selection_window(*scroll, *sel, visible, filtered.len());
                let index = start + (y - items_area.y) as usize;
                if index >= filtered.len() {
                    return;
                }
                if double {
                    self.palette_activate(query, index, *category);
                } else {
                    self.set_palette(query.clone(), index, *category);
                }
            }
            Overlay::PlaylistOpen {
                playlists,
                sel,
                list_scroll,
                ..
            } => {
                let (_, left, _, _) = overlay_draw::playlist_geometry(rect);
                if inside(left, x, y) && !playlists.is_empty() {
                    let visible = left.height as usize;
                    let start = overlay_draw::selection_window(
                        *list_scroll,
                        *sel,
                        visible,
                        playlists.len(),
                    );
                    let index = start + (y - left.y) as usize;
                    if index >= playlists.len() {
                        return;
                    }
                    self.select_playlist(index);
                    if double {
                        actions::playlist_play_selected(&mut self.ctx());
                        self.refresh_playlists();
                    }
                }
            }
            Overlay::OpenDir {
                input,
                candidates,
                sel,
                scroll,
                ..
            } => {
                let list_area = overlay_draw::open_dir_candidates_area(rect);
                if !inside(list_area, x, y) || candidates.is_empty() {
                    return;
                }
                let visible = list_area.height as usize;
                let start = overlay_draw::selection_window(*scroll, *sel, visible, candidates.len());
                let index = start + (y - list_area.y) as usize;
                let Some(candidate) = candidates.get(index).cloned() else {
                    return;
                };
                let filled = actions::fill_open_dir_candidate(input, &candidate);
                // Single click fills the input but keeps the candidate list, so
                // the second click of a double-click still sees the same rows
                // and applies the candidate.
                self.update_overlay(|top| {
                    if let Overlay::OpenDir {
                        input,
                        error,
                        sel,
                        ..
                    } = top
                    {
                        *input = filled.clone();
                        *error = None;
                        *sel = index;
                    }
                });
                if double {
                    self.apply_open_dir_input(filled);
                }
            }
            Overlay::FilePicker(state) => {
                let lang = self.model.lang;
                match file_picker::hit(rect, state, lang, x, y) {
                    PickerHit::Outside | PickerHit::Body | PickerHit::PathInput => {}
                    PickerHit::PathButton => {
                        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                            state.begin_path_input();
                        }
                        self.model.mark_dirty();
                    }
                    PickerHit::FilterInput => {
                        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                            state.begin_filter_input();
                        }
                        self.model.mark_dirty();
                    }
                    PickerHit::Sidebar(index) => {
                        let path = state.quick.get(index).map(|item| item.path.clone());
                        if let Some(path) = path {
                            if let Some(Overlay::FilePicker(state)) =
                                self.model.overlays.top_mut()
                            {
                                let _ = state.load_dir(&path, lang, None);
                            }
                        }
                        self.model.mark_dirty();
                    }
                    PickerHit::Row(index) => self.picker_click_row(index, double),
                    PickerHit::PrimaryButton => self.picker_confirm(),
                    PickerHit::CancelButton => {
                        self.model.close_overlay(self.now);
                    }
                }
            }
            Overlay::PlaylistSave { .. } => {
                if inside(overlay_draw::playlist_save_checkbox_rect(rect), x, y) {
                    self.activate_overlay_button(overlay_draw::OverlayButton::ToggleSource);
                }
            }
            Overlay::Menu { sel, scroll } => {
                let total = MenuAction::ALL.len();
                for (row_rect, index) in overlay_draw::menu_row_rects(rect, *scroll, *sel, total) {
                    if inside(row_rect, x, y) {
                        if let Some(action) = MenuAction::ALL.get(index).copied() {
                            self.execute_menu_action(action);
                        }
                        return;
                    }
                }
            }
            Overlay::Drawer {
                what: DrawerKind::Queue,
            } => {
                let content = overlay_draw::modal_content_rect(rect);
                if let Some(rows) = queue_draw::rows_rect_in(content) {
                    if inside(rows, x, y) {
                        let index = self.model.queue_offset + (y - rows.y) as usize;
                        if self.model.queue_entry(index).is_some() {
                            self.model.queue_sel = index;
                            self.model.focus = Focus::Queue;
                            self.model.mark_dirty();
                            if double {
                                actions::queue_play_selected(&mut self.ctx());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn drag(&mut self, x: u16, y: u16) {
        if self.model.dragging_progress {
            let Some(rect) = self.layout.progress else {
                return;
            };
            let duration = self.model.duration_ms();
            if duration == 0 || rect.width == 0 {
                return;
            }
            self.model.drag_seek = Some(progress_ms_at(rect, x, duration));
            self.model.mark_dirty();
            return;
        }
        match self.model.drag_handle {
            DragHandle::LeftDivider => self.drag_left_divider(x),
            DragHandle::QueueDivider => self.drag_queue_divider(y),
            DragHandle::SettingsSlider(kind) => self.drag_settings_slider(kind, x),
            DragHandle::None => {}
        }
    }

    fn release(&mut self) {
        if self.model.drag_handle != DragHandle::None {
            self.model.drag_handle = DragHandle::None;
            self.model.mark_dirty();
        }
        if !self.model.dragging_progress {
            return;
        }
        self.model.dragging_progress = false;
        let Some(rect) = self.layout.progress else {
            self.model.drag_seek = None;
            return;
        };
        let duration = self.model.duration_ms();
        let Some(ms) = self.model.drag_seek else {
            return;
        };
        if duration == 0 || rect.width == 0 {
            self.model.drag_seek = None;
            self.model.mark_dirty();
            return;
        }
        // Keep the optimistic preview until the next status frame confirms
        // the seek; the RPC is sent exactly once, on release.
        self.model.mark_dirty();
        actions::seek_absolute(&mut self.ctx(), ms);
    }
}

impl App {
    // ---- frame -----------------------------------------------------------

    fn poll_timeout(&self, now: Instant) -> Duration {
        let mut wait = Duration::from_millis(100);
        if let Some(deadline) = self.model.anim.next_deadline() {
            wait = wait.min(deadline.saturating_duration_since(now));
        }
        if self.model.is_playing() {
            let next = self.last_frame + Duration::from_millis(PROGRESS_TICK_MS);
            wait = wait.min(next.saturating_duration_since(now));
        }
        if !self.model.spectrum.is_quiet() {
            wait = wait.min(Duration::from_millis(33));
        }
        if self.reconnect_at.is_some() {
            wait = wait.min(Duration::from_millis(50));
        }
        let budget = self.frame_budget();
        let since = now.saturating_duration_since(self.last_frame);
        if since < budget {
            wait = wait.min(budget - since);
        }
        wait.max(Duration::from_millis(1))
    }

    fn frame_budget(&self) -> Duration {
        let fps = self.model.cfg.ui.max_fps.max(1) as u64;
        Duration::from_millis(1000 / fps)
    }

    fn needs_redraw(&self, now: Instant) -> bool {
        if self.model.anim.is_active(now) {
            return true;
        }
        if !self.model.spectrum.is_quiet() {
            return true;
        }
        if matches!(self.cover.state(), CoverState::Loading { .. }) {
            return true;
        }
        self.model.is_playing()
            && now.saturating_duration_since(self.last_frame)
                >= Duration::from_millis(PROGRESS_TICK_MS)
    }

    fn cover_want(&self, now: Instant) -> CoverWant {
        if let Some(Overlay::Drawer {
            what: DrawerKind::Cover,
        }) = self.model.overlays.top()
        {
            let rect = overlay_draw::drawer_cover_rect(self.layout.overlay_area());
            return CoverWant {
                source: self.model.cover_ref(),
                rect: Some(rect),
                hidden: false,
            };
        }
        let hidden = self.cover.needs_overlay_hiding()
            && overlay_draw::hides_cover(&self.model, &self.layout, now);
        CoverWant {
            source: self.model.cover_ref(),
            rect: self.layout.cover,
            hidden,
        }
    }

    fn frame(&mut self, now: Instant) -> io::Result<()> {
        let size = self.terminal.size()?;
        let opts = LayoutOpts {
            cover: self.model.show_cover,
            spectrum: self.model.show_spectrum,
            lyrics: self.model.show_lyrics,
            left_collapsed: self.model.left_collapsed,
            stage_collapsed: self.model.stage_collapsed,
            left_pref: self.model.left_pref,
            queue_expanded: self.model.queue_expanded,
            queue_pref_height: self.model.queue_pref_height,
            hide_queue: self.model.view_hides_queue(),
            settings: self.model.view == BrowseView::Settings,
        };
        let layout = Layout::compute(size.width, size.height, &self.model.cfg, opts);
        self.model.layout_hint = LayoutHint {
            left_visible: layout.left.is_some(),
            stage_visible: layout.stage.is_some(),
            queue_visible: layout.queue.is_some(),
            queue_available: layout.queue_available,
            left_collapsed: layout.left.is_none(),
            stage_collapsed: layout.stage.is_none(),
        };
        self.layout = layout;

        // Background image layer: full terminal canvas, below the cover z.
        let bg_spec = self.model.background.clone();
        let bg_want = bg_spec.as_ref().map(|spec| BackgroundWant {
            spec: Some(spec),
            cols: size.width,
            rows: size.height,
            cell_w: self.cover.graphics.cell_w,
            cell_h: self.cover.graphics.cell_h,
            z_cover: self.cover.z.z(),
        });
        self.model.background_image_active = self.background.will_show(bg_want.as_ref());

        let state_changed = self.last_cover_state.as_ref() != Some(self.cover.state());
        let since = now.saturating_duration_since(self.last_frame);
        if (self.model.dirty || state_changed || self.needs_redraw(now)) && since >= self.frame_budget()
        {
            let layout = self.layout.clone();
            {
                let App {
                    model,
                    cover,
                    terminal,
                    ..
                } = &mut *self;
                terminal.draw(|frame| draw::draw(frame, model, &layout, cover, now))?;
            }
            self.model.dirty = false;
            self.last_frame = now;
        }

        // Graphics contract (ymp.md §5.1): sync on every frame, including
        // CoverTarget::None, and never send a global delete.
        let want = self.cover_want(now);
        let sync = self.cover.sync(&mut self.out, &want, now)?;
        if let Some(error) = sync.error {
            self.model.push_toast(NoticeKind::Warning, error, now);
        }
        let bg_sync = self.background.sync(&mut self.out, bg_want.as_ref(), now)?;
        if let Some(notice) = bg_sync.notice {
            self.model.push_toast(NoticeKind::Warning, notice, now);
        }
        self.last_cover_state = Some(self.cover.state().clone());
        self.out.flush()?;
        Ok(())
    }

    fn tick(&mut self, now: Instant) {
        // Once the one-time install guide closes, remember that it was seen.
        if let Some(marker) = self.model.guide_marker.clone() {
            if !self
                .model
                .overlays
                .items()
                .iter()
                .any(|overlay| matches!(overlay, Overlay::Guide))
            {
                let _ = self.guide_store.mark_seen(&marker);
                self.model.guide_marker = None;
            }
        }
        self.model.expire_toasts(now);
        self.model.anim.clear_expired(now);
        if !self.model.is_playing() && self.model.spectrum.decay(now) {
            self.model.mark_dirty();
        }
        if self.model.pending_library_refresh {
            let due = self
                .last_library_refresh
                .map(|last| now.saturating_duration_since(last) >= Duration::from_millis(300))
                .unwrap_or(true);
            if due {
                self.model.pending_library_refresh = false;
                self.last_library_refresh = Some(now);
                self.refresh_library(now);
            }
        }
        if let Some(at) = self.reconnect_at {
            if now >= at {
                self.try_reconnect(now);
            }
        }
    }
    fn dispatch_key(&mut self, key: KeyEvent, now: Instant) {
        let App {
            model,
            layout,
            cover,
            client,
            paths,
            depth,
            no_color,
            ..
        } = self;
        let layout: &Layout = layout;
        let mut ui = Ui::new(model, layout, cover, client, paths, *depth, *no_color, now);
        ui.on_key(key);
    }

    fn dispatch_mouse(&mut self, mouse: MouseEvent, now: Instant) {
        let App {
            model,
            layout,
            cover,
            client,
            paths,
            depth,
            no_color,
            ..
        } = self;
        let layout: &Layout = layout;
        let mut ui = Ui::new(model, layout, cover, client, paths, *depth, *no_color, now);
        ui.on_mouse(mouse);
    }

    fn dispatch_paste(&mut self, text: String, now: Instant) {
        let App {
            model,
            layout,
            cover,
            client,
            paths,
            depth,
            no_color,
            ..
        } = self;
        let layout: &Layout = layout;
        let mut ui = Ui::new(model, layout, cover, client, paths, *depth, *no_color, now);
        ui.on_paste(&text);
    }

    fn run_loop(&mut self) -> io::Result<()> {
        loop {
            let now = Instant::now();
            self.pump_daemon(now);
            if self.model.exit.is_some() {
                break;
            }
            let timeout = self.poll_timeout(now);
            if event::poll(timeout)? {
                match event::read()? {
                    Event::Key(key) => self.dispatch_key(key, now),
                    Event::Mouse(mouse) => self.dispatch_mouse(mouse, now),
                    Event::Paste(text) => self.dispatch_paste(text, now),
                    Event::Resize(_, _) => {
                        let (cell_w, cell_h) = (self.model.caps.cell_w, self.model.caps.cell_h);
                        self.cover.on_resize(cell_w, cell_h);
                        self.model.mark_dirty();
                    }
                    _ => {}
                }
            }
            let now = Instant::now();
            self.tick(now);
            if self.model.exit.is_some() {
                break;
            }
            self.frame(now)?;
        }
        Ok(())
    }
}
