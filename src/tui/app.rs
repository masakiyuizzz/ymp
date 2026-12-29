//! Interactive session loop and controller (Cloud II, design §4.2, §10).
//!
//! Responsibilities: terminal setup/restore, daemon session (ensure, connect,
//! reconnect), layer-stack input routing, text inputs, mouse hit-testing,
//! frame budget and the per-frame graphics sync contract.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;

use crate::config::{Config, KittyZ, Paths, SettingValue};
use crate::core::view::BrowseView;
use crate::daemon::protocol::ready_timeout;
use crate::daemon::{
    ensure_daemon_session, exit_code, ClientError, NoticeKind, OnlineQuality, PlaylistAction,
    PlaylistInfo, RpcCommand, RpcResult, SessionClient, SessionEvent, SessionEventKind, SpawnError,
    VolumeSpec,
};
use crate::graphics::Protocol;
use crate::guide::{GuideQuery, GuideStore};
use crate::i18n::Lang;
use crate::term::{self, Caps};
use crate::theme::{self, ColorDepth};

use super::actions::{self, Ctx};
use super::anim::PROGRESS_TICK_MS;
use super::backdrop::{self, BackdropCache};
use super::background::{BackgroundEngine, BackgroundWant};
use super::cover::{CoverEngine, CoverState, CoverWant};
use super::draw;
use super::draw::{
    footer as footer_draw, header as header_draw, list as list_draw, overlays as overlay_draw,
    queue as queue_draw, settings as settings_draw, stage as stage_draw,
};
use super::file_picker::{
    self, EntryKind, FilePicker, PickerActivate, PickerHit, PickerInput, PickerMode,
};
use super::home_art::{HomeArtEngine, HomeArtWant};
use super::input::KeyMap;
use super::layout::{Layout, LayoutOpts, SizeClass};
use super::mini_cover::{MiniCoverEngine, MiniCoverWant};
use super::model::{ConnState, Exit, Model, ModelInit, Row, Source};
use super::online::{
    self, DetailKind, DownloadPhase, LoginState, OnlineOp, ONLINE_TAB_ALBUMS, ONLINE_TAB_ARTISTS,
    ONLINE_TAB_MINE,
};
use super::overlay::{ConfirmAction, ConfirmState, MenuAction, Overlay, OverlayKind};
use super::palette::{self, PalettePayload};
use super::picker_preview::{PickerPreviewEngine, PickerPreviewWant};
use super::settings::{self, SettingsCommand};
use super::strings::tr;
use super::style::{Glyphs, Palette};
use super::worker::{OnlineJob, OnlineWorker};

/// Everything `run` needs; `main.rs` builds it from the CLI and the config.
pub struct Launch {
    pub paths: Paths,
    pub session: String,
    pub cfg: Config,
    pub lang: Lang,
    pub caps: Caps,
    pub proto: Protocol,
    /// Extra argv handed to a freshly spawned daemon.
    pub daemon_args: Vec<String>,
    /// `--graphics kitty` (or `[graphics] backend = "kitty"`) was requested.
    pub kitty_forced: bool,
    pub no_guide: bool,
    pub terminal_guide: bool,
}

/// Theme names offered by the command palette: built-ins plus user files.
pub fn theme_names(paths: &Paths) -> Vec<String> {
    let mut names: Vec<String> = vec![
        "midnight".to_string(),
        "paper".to_string(),
        "glass".to_string(),
        "amber".to_string(),
    ];
    if let Ok(entries) = std::fs::read_dir(paths.themes_dir()) {
        let mut extra: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("toml") {
                    path.file_stem().and_then(|s| s.to_str()).map(str::to_string)
                } else {
                    None
                }
            })
            .filter(|name| !names.contains(name))
            .collect();
        extra.sort();
        names.extend(extra);
    }
    names
}

fn env_is_utf8() -> bool {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                let lower = value.to_ascii_lowercase();
                return lower.contains("utf-8") || lower.contains("utf8");
            }
        }
    }
    true
}

fn no_color_env() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return true;
    }
    matches!(std::env::var("TERM").as_deref(), Ok("dumb"))
}

fn expand_tilde(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            if path == "~" {
                return home.to_string_lossy().into_owned();
            }
            return home.join(&path[2..]).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

fn inside(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0 && rect.height > 0 && x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn animations_enabled(cfg: &Config) -> bool {
    cfg.ui.effective_animations() != crate::config::AnimationMode::Off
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
    // Background images are a Kitty negative-z layer only; Blocks / iTerm2 /
    // off terminals skip them with a one-shot hint (M-7).
    model.bg_supported = matches!(proto, Protocol::Kitty);

    let guide_store = GuideStore::new(paths.state_dir());
    let is_kitty_backend = matches!(proto, Protocol::Kitty);
    let explicit_off = matches!(proto, Protocol::Off);
    let needs_guide = crate::guide::needs_guide(is_kitty_backend, explicit_off, kitty_forced && !caps.kitty);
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
    let _ = crossterm::execute!(terminal.backend_mut(), EnableBracketedPaste);
    if mouse {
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

    let picker_preview = PickerPreviewEngine::new(
        proto,
        cover.graphics.cell_w,
        cover.graphics.cell_h,
    );
    let mini_cover = MiniCoverEngine::new(proto, cover.graphics.cell_w, cover.graphics.cell_h);
    let home_art = HomeArtEngine::new(proto, cover.graphics.cell_w, cover.graphics.cell_h);
    let online_worker = Some(OnlineWorker::spawn(&paths, &session));
    let mut app = App {
        paths,
        session,
        model,
        client,
        cover,
        background,
        picker_preview,
        mini_cover,
        home_art,
        online_worker,
        backdrop: BackdropCache::new(),
        layout: Layout::compute(80, 24, 8, LayoutOpts::default()),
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
        last_tick: Instant::now(),
    };

    let now = Instant::now();
    app.refresh_all(now);
    app.refresh_playlists();
    if outcome.show {
        app.model.guide_marker = Some(outcome.marker);
        app.model.open_overlay(Overlay::Guide, now);
    } else {
        // Home one-line hint when this terminal cannot show the backdrop.
        app.model.maybe_notify_bg_skip(false, now);
    }

    let loop_result = app.run_loop();

    let _ = app.cover.clear_own(&mut app.out);
    let _ = app.background.clear_own(&mut app.out);
    let _ = app.picker_preview.clear_own(&mut app.out);
    let _ = app.mini_cover.clear_own(&mut app.out);
    let _ = app.home_art.clear_own(&mut app.out);
    if let Some(worker) = app.online_worker.take() {
        worker.shutdown();
    }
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
                    "detached; playback continues (reconnect with ymp --session <name>)"
                )
            );
            exit_code::SUCCESS
        }
        Exit::Quit => {
            println!("{}", crate::i18n::t("会话已结束", "session ended"));
            exit_code::SUCCESS
        }
        Exit::GuideQuit => {
            println!(
                "{}",
                crate::i18n::t("已从终端图形引导退出", "quit from the terminal graphics guide")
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
    picker_preview: PickerPreviewEngine,
    mini_cover: MiniCoverEngine,
    home_art: HomeArtEngine,
    online_worker: Option<OnlineWorker>,
    backdrop: BackdropCache,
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
    last_tick: Instant,
}

impl App {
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
                // The daemon mirrors remote playback failures as plain notices;
                // the structured online_notice owns the modal + queue state, so
                // those duplicates are not surfaced as local errors again.
                // Plain notices mirrored by a structured online_notice (quality
                // fallback/downgrade, config write failure, remote playback
                // failures) are de-duplicated so the user gets one toast (M-6).
                if !online::plain_notice_is_duplicate(&notice.message) {
                    if matches!(notice.kind, NoticeKind::Error) {
                        self.model.set_banner(notice.message.clone(), now);
                    }
                    self.model.push_toast(notice.kind, notice.message, now);
                }
            }
            SessionEventKind::OnlineProgress(progress) => {
                self.model.apply_online_progress(progress, now);
            }
            SessionEventKind::OnlineAuthChanged(auth) => {
                self.model.apply_online_auth(auth, now);
            }
            SessionEventKind::OnlineNotice(notice) => {
                self.model.apply_online_notice(notice, now);
            }
            SessionEventKind::Library(_) => {
                self.model.pending_library_refresh = true;
            }
            SessionEventKind::Shutdown { reason } => {
                self.session_over = true;
                self.model.conn = ConnState::Ended { reason };
                let message = tr(self.model.lang, "守护进程已停止，播放已结束。", "the daemon stopped and playback ended.").to_string();
                self.model.open_overlay(Overlay::SessionEnded { reason, message }, now);
            }
            SessionEventKind::Spectrum { bands } => {
                self.model.spectrum.push(&bands, now);
                self.model.mark_dirty();
            }
            // Unknown future event kinds are ignored without panicking.
            #[allow(unreachable_patterns)]
            _ => {}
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
            self.model.open_overlay(Overlay::SessionEnded { reason: None, message }, now);
            return;
        }
        self.model.conn = ConnState::Lost;
        self.reconnect_at = Some(now + Duration::from_millis(400 * self.reconnect_attempts as u64));
        self.model.mark_dirty();
    }

    fn try_reconnect(&mut self, now: Instant) {
        self.reconnect_at = None;
        self.model.conn = ConnState::Reconnecting { attempts: self.reconnect_attempts };
        self.model.mark_dirty();
        match SessionClient::connect_ui(&self.paths, &self.session) {
            Ok(client) => {
                self.client = client;
                self.reconnect_attempts = 0;
                self.refresh_all(now);
            }
            Err(error) => self.on_disconnected(&error, now),
        }
    }
}

// ---- interactive controller ---------------------------------------------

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
    let command = RpcCommand::Playlist { action: PlaylistAction::List };
    match client.request(command) {
        Ok(RpcResult::PlaylistList { playlists }) => Some(playlists),
        _ => None,
    }
}

fn progress_ms_at(rect: Rect, x: u16, duration: u64) -> u64 {
    if duration == 0 || rect.width == 0 {
        return 0;
    }
    let offset = x.saturating_sub(rect.x).min(rect.width - 1) as u64;
    duration.saturating_mul(offset) / rect.width as u64
}

/// 0..=1 ratio of an x coordinate inside a horizontal track rect.
fn track_ratio(rect: Rect, x: u16) -> f32 {
    if rect.width <= 1 {
        return if x <= rect.x { 0.0 } else { 1.0 };
    }
    let span = (rect.width - 1) as f32;
    let rel = x.saturating_sub(rect.x).min(rect.width - 1) as f32;
    (rel / span).clamp(0.0, 1.0)
}

/// Volume (0..=100, snapped to 5% steps) for an x coordinate in the transport
/// volume hit rect. Maps onto the visible slider bar (`footer::volume_bar_rect`)
/// so pointer and slider agree; x left of the bar clamps to 0%, x right of it
/// clamps to 100%.
fn volume_at_x(rect: Rect, x: u16) -> u8 {
    let Some(bar) = footer_draw::volume_bar_rect(rect) else {
        return 0;
    };
    if x < bar.x {
        return 0;
    }
    let ratio = track_ratio(bar, x);
    let snapped = (ratio * 100.0 / 5.0).round() * 5.0;
    snapped.clamp(0.0, 100.0) as u8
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
        Self { model, layout, cover, client, paths, depth, no_color, now }
    }

    fn ctx(&mut self) -> Ctx<'_> {
        Ctx { model: self.model, client: self.client, now: self.now }
    }

    fn refresh_playlists(&mut self) {
        if let Some(playlists) = fetch_playlists(self.client) {
            self.model.playlists = playlists;
        }
    }

    fn send(&mut self, command: RpcCommand) {
        if let Err(error) = self.client.request(command) {
            let message = error.message();
            self.model.push_toast(NoticeKind::Error, message.clone(), self.now);
            self.model.set_banner(message, self.now);
        }
    }

    fn toast(&mut self, kind: NoticeKind, message: &str) {
        self.model.push_toast(kind, message, self.now);
    }

    // ---- layers ----------------------------------------------------------

    /// Open a layer; the same hotkey on top closes it, and another layer of
    /// the same shape replaces the top one (design §4.2).
    fn open_layer(&mut self, overlay: Overlay) {
        let now = self.now;
        let new_kind = overlay.kind();
        if !matches!(overlay, Overlay::Settings) {
            self.clear_settings_subviews();
        }
        self.clear_drag_preview();
        let mut stack_stage = false;
        if let Some(top) = self.model.overlays.top() {
            let top_kind = top.kind();
            if top_kind == OverlayKind::Modal {
                if new_kind == OverlayKind::Modal {
                    self.model.overlays.pop();
                    self.model.open_overlay(overlay, now);
                }
                return;
            }
            if let (Some(a), Some(b)) = (top.toggle_key(), overlay.toggle_key()) {
                if a == b {
                    self.model.close_overlay(now);
                    return;
                }
            }
            // The stage keeps the full page underneath it (e.g. online playlist
            // detail): [detail, Stage] renders the stage and Esc returns to the
            // detail page instead of replacing it.
            stack_stage = matches!(overlay, Overlay::Stage)
                && top_kind == OverlayKind::FullPage
                && !matches!(top, Overlay::Stage);
            let replace = !stack_stage
                && matches!(
                    (top_kind, new_kind),
                    (OverlayKind::FullPage, OverlayKind::FullPage)
                        | (OverlayKind::Sheet, OverlayKind::Sheet)
                        | (OverlayKind::Sheet, OverlayKind::FullPage)
                );
            if replace {
                self.model.overlays.pop();
            }
        }
        if stack_stage {
            // Append without push_layer's same-shape replacement.
            self.model.push_overlay(overlay, now);
        } else {
            self.model.open_overlay(overlay, now);
        }
    }

    /// Drop any in-flight volume / slider drag preview (releases and layer
    /// changes never leave a stale preview behind).
    fn clear_drag_preview(&mut self) {
        self.model.dragging_volume = false;
        self.model.drag_volume = None;
        self.model.volume_drag_rect = None;
        self.model.dragging_slider = None;
        self.model.drag_slider_changed = false;
    }

    fn pop_layer(&mut self) {
        let now = self.now;
        self.clear_drag_preview();
        if let Some(popped) = self.model.overlays.pop() {
            self.model.anim.overlay_out = Some(now);
            self.model.anim.overlay_in = None;
            match popped {
                Overlay::Settings => {
                    self.clear_settings_subviews();
                }
                Overlay::Login(mut login) => {
                    // Dropping the login modal cancels any pending QR login
                    // and wipes every secret from memory.
                    login.qr_generation = login.qr_generation.wrapping_add(1);
                    let key = login.qr_key.take();
                    login.wipe_secrets();
                    if key.is_some() {
                        self.model.online.enqueue(OnlineOp::LoginQrCancel { key });
                    }
                }
                Overlay::OnlineDetail => {
                    self.model.online_close_detail();
                }
                Overlay::Search { .. } => {
                    self.model.online_search_clear();
                }
                _ => {}
            }
            // Leaving the search page clears the local filter.
            if !self.model.overlays.items().iter().any(|o| matches!(o, Overlay::Search { .. })) {
                if self.model.searching || self.model.filter_active {
                    self.model.clear_filter();
                }
            }
            self.model.mark_dirty();
            return;
        }
        // Empty stack: Esc keeps the old detach semantics.
        self.model.anim.detach_flash = Some(now);
        self.model.exit = Some(Exit::Detach);
    }

    fn open_confirm(&mut self, action: ConfirmAction) {
        let lang = self.model.lang;
        let (title, body) = match &action {
            ConfirmAction::ClearQueue => (
                tr(lang, "清空队列", "Clear queue").to_string(),
                vec![tr(lang, "清空后当前播放会停止，此操作不可撤销。", "Playback stops and this cannot be undone.").to_string()],
            ),
            ConfirmAction::DeletePlaylist(name) => (
                tr(lang, "删除播放列表", "Delete playlist").to_string(),
                vec![format!("{}{} ?", tr(lang, "确定删除播放列表 ", "Delete the playlist "), name)],
            ),
            ConfirmAction::CleanDownloads => (
                tr(lang, "清理下载", "Clean downloads").to_string(),
                vec![tr(lang, "清理已下载的在线音乐文件。", "Remove downloaded online music files.").to_string()],
            ),
            ConfirmAction::CleanCache => (
                tr(lang, "清理在线缓存", "Clean online cache").to_string(),
                vec![tr(lang, "清理缓存的在线音频、封面与歌词；正在播放与下一首不受影响。", "Remove cached online audio, covers and lyrics; current and next tracks stay safe.").to_string()],
            ),
            ConfirmAction::DownloadAll { title, tracks } => (
                tr(lang, "下载全部", "Download all").to_string(),
                // M-4: the second line follows the add_to_library switch.
                online::download_confirm_body(self.model, &title, tracks.len()),
            ),
        };
        let now = self.now;
        self.model.push_overlay(Overlay::Confirm(ConfirmState { title, body, action }), now);
    }

    fn confirm_execute(&mut self, action: ConfirmAction) {
        let now = self.now;
        self.model.close_overlay(now);
        let lang = self.model.lang;
        match action {
            ConfirmAction::ClearQueue => {
                self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Clear });
            }
            ConfirmAction::DeletePlaylist(name) => {
                self.send(RpcCommand::Playlist { action: PlaylistAction::Remove { name } });
                self.refresh_playlists();
            }
            ConfirmAction::CleanDownloads => {
                let _ = lang;
                self.model.online_clean_downloads(now);
            }
            ConfirmAction::CleanCache => {
                let _ = lang;
                self.model.online_clean_cache(now);
            }
            ConfirmAction::DownloadAll { tracks, .. } => {
                self.model.online_start_downloads(tracks, now);
            }
        }
    }

    // ---- actions ---------------------------------------------------------

    pub fn run_action(&mut self, action: &str) {
        let now = self.now;
        let lang = self.model.lang;
        match action {
            "back" => {
                if !self.model.overlays.is_empty() {
                    self.pop_layer();
                } else if self.model.leave_drill() {
                    self.model.mark_dirty();
                } else if self.model.searching || self.model.filter_active {
                    self.model.clear_filter();
                } else {
                    self.model.anim.detach_flash = Some(now);
                    self.model.exit = Some(Exit::Detach);
                }
            }
            "stage" => {
                self.open_layer(Overlay::Stage);
                self.model.maybe_notify_bg_skip(true, now);
            }
            "cycle_view" => {
                self.model.online_ensure_status();
                self.open_layer(Overlay::Settings);
            }
            "help" => self.open_layer(Overlay::Help { scroll: 0 }),
            "menu" => self.open_layer(Overlay::Menu { sel: 0, scroll: 0 }),
            "downloads" => {
                self.model.online_bootstrap(now);
                self.model.online_refresh_status();
                self.open_layer(Overlay::Downloads { sel: 0, scroll: 0 });
            }
            "queue_view" => {
                if matches!(self.model.overlays.top(), Some(Overlay::Queue)) {
                    self.model.close_overlay(now);
                } else {
                    if let Ok(queue) = self.client.queue_snapshot() {
                        self.model.apply_queue(queue);
                    }
                    self.open_layer(Overlay::Queue);
                }
            }
            "search" => {
                if matches!(self.model.overlays.top(), Some(Overlay::Search { .. })) {
                    self.model.close_overlay(now);
                } else {
                    self.model.clear_filter();
                    // "全部" searches every track; scope chips narrow the row kind.
                    self.model.view = BrowseView::All;
                    self.model.drill.clear();
                    self.model.sel = 0;
                    self.model.offset = 0;
                    self.model.rebuild_rows();
                    self.model.start_search();
                    let scope = if self.model.source == Source::Online {
                        self.model.online_ensure_status();
                        online::scope_for_search_kind(self.model.online.search.kind)
                    } else {
                        0
                    };
                    self.open_layer(Overlay::Search { scope, list: false });
                }
            }
            "toggle_spectrum" => self.open_layer(Overlay::SpectrumOptions { sel: 0 }),
            "spectrum_style_next" => {
                let cmd = settings::cycle_spectrum_style(self.model, 1);
                self.apply_settings(cmd);
                let name = self.model.cfg.graphics.spectrum_style.as_str();
                let msg = format!("{} {name}", tr(lang, "频谱样式", "Spectrum style"));
                self.toast(NoticeKind::Info, &msg);
            }
            "lyrics_options" => {
                if self.model.stage_is_base() {
                    self.open_layer(Overlay::LyricsOptions { sel: 0 });
                } else if self.model.overlays.has_full_page() || !self.model.overlays.is_empty() {
                    // from another layer: switch to settings › lyrics
                    self.model.overlays.pop();
                    settings::select_section(self.model, 1);
                    self.open_layer(Overlay::Settings);
                } else {
                    settings::select_section(self.model, 1);
                    self.open_layer(Overlay::Settings);
                }
            }
            "toggle_lyrics" => {
                self.model.cycle_lyric_mode();
                let label = self.model.lyric_mode.label(lang);
                let msg = format!("{}：{label}", tr(lang, "歌词", "Lyrics"));
                self.toast(NoticeKind::Info, &msg);
            }
            "toggle_cover" => {
                self.model.stage_cover = !self.model.stage_cover;
                self.model.mark_dirty();
            }
            // Right-column tab switching was removed with the tab-less stage;
            // the action stays configurable but is a harmless no-op.
            "stage_cycle" => {}
            "toggle_follow" => {
                if self.model.stage_is_base() {
                    self.model.lyric_follow = !self.model.lyric_follow;
                    if !self.model.lyric_follow {
                        let pos = self.model.position_ms();
                        self.model.stage_auto_scroll = self.model.lyrics.current_index(pos).unwrap_or(0);
                    }
                    let msg = if self.model.lyric_follow {
                        tr(lang, "歌词跟随已开启", "Lyric follow on")
                    } else {
                        tr(lang, "歌词跟随已暂停", "Lyric follow paused")
                    };
                    self.toast(NoticeKind::Info, msg);
                } else {
                    self.model.follow = !self.model.follow;
                    if self.model.follow {
                        self.model.select_current_track();
                    }
                    self.model.mark_dirty();
                }
            }
            "source_switch" => {
                self.model.toggle_source();
                if self.model.source == Source::Online {
                    self.model.online_bootstrap(now);
                }
            }
            "playlist_open" => {
                if matches!(self.model.overlays.top(), Some(Overlay::PlaylistOpen { .. })) {
                    self.model.close_overlay(now);
                } else {
                    self.refresh_playlists();
                    let playlists = self.model.playlists.clone();
                    let mut detail = None;
                    if let Some(first) = playlists.first().cloned() {
                        detail = actions::playlist_show(&mut self.ctx(), first.name);
                    }
                    self.open_layer(Overlay::PlaylistOpen { playlists, sel: 0, detail, detail_scroll: 0 });
                }
            }
            "playlist_save" => {
                let name = actions::default_playlist_name();
                self.open_layer(Overlay::PlaylistSave { name, from_library: false, error: None, exists: false });
            }
            "command_palette" => {
                self.refresh_playlists();
                self.open_layer(Overlay::Palette { query: String::new(), sel: 0, category: 0, scroll: 0 });
            }
            "open_dir" => self.open_file_picker(PickerMode::Folder),
            "terminal_guide" => self.open_layer(Overlay::Guide),
            "clear_queue" => self.open_confirm(ConfirmAction::ClearQueue),
            "page_down" if self.model.overlays.is_empty() => {
                self.open_layer(Overlay::Downloads { sel: 0, scroll: 0 });
            }
            "rescan" => {
                let roots = self.model.library.roots.clone();
                if roots.is_empty() {
                    self.toast(NoticeKind::Info, tr(lang, "还没有曲库目录 · Ctrl+O 选择", "No library folder yet · Ctrl+O"));
                } else if let Err(error) = self.client.request(RpcCommand::SetLibraryRoots { paths: roots }) {
                    let message = error.message();
                    self.toast(NoticeKind::Error, &message);
                } else {
                    self.toast(NoticeKind::Info, tr(lang, "已重新扫描", "Rescan started"));
                }
            }
            "refresh_covers" => {
                self.cover.invalidate();
                self.model.mark_dirty();
                self.toast(NoticeKind::Info, tr(lang, "封面缓存已清空", "Cover cache cleared"));
            }
            "play_selected" if self.model.source == Source::Online => {
                self.online_home_activate();
            }
            "play_selected" if self.model.wall_mode() => {
                // On the cover wall Enter opens the selected album first.
                if !self.model.enter_selected_group() {
                    actions::play_selected(&mut self.ctx());
                }
            }
            "play_selected" if self.model.home_playlists => {
                let sel = self.model.home_playlist_sel;
                if let Some(pl) = self.model.playlists.get(sel).cloned() {
                    self.send(RpcCommand::Playlist { action: PlaylistAction::Play { name: pl.name } });
                    self.model.overlays.pop();
                    self.model.mark_dirty();
                }
            }
            _ => {
                let known = actions::dispatch(&mut self.ctx(), action);
                if !known {
                    let label = tr(lang, "未知动作", "unknown action");
                    self.toast(NoticeKind::Warning, &format!("{label}: {action}"));
                }
            }
        }
        let _ = now;
        if action.starts_with("playlist") {
            self.refresh_playlists();
        }
    }

    fn apply_theme(&mut self, name: &str, persist: bool) {
        let dir = self.paths.themes_dir();
        let resolved = theme::resolve(name, &self.model.cfg.theme_auto_dark, &self.model.cfg.theme_auto_light, self.model.caps.light, Some(dir.as_path()));
        let theme::ResolvedTheme { tokens, name: resolved_name, source, warnings, background } = resolved;
        self.model.palette = Palette::new(tokens, self.depth, self.no_color);
        self.model.theme_name = resolved_name;
        self.model.theme_source = source;
        self.model.theme_warnings = warnings;
        self.model.background = background;
        self.model.cfg.theme = name.to_string();
        self.model.themes = theme_names(self.paths);
        self.model.mark_dirty();
        if persist {
            if let Err(error) = crate::config::write_theme_to_paths(self.paths, name) {
                let message = tr(self.model.lang, "无法写入配置：", "cannot write config: ").to_string();
                self.toast(NoticeKind::Warning, &format!("{message}{error}"));
            }
        }
        self.toast(NoticeKind::Info, tr(self.model.lang, "主题已切换", "Theme switched"));
    }

    fn set_language(&mut self, lang: Lang) {
        self.model.lang = lang;
        self.model.cfg.lang = lang;
        crate::i18n::set(lang);
        self.model.themes = theme_names(self.paths);
        self.model.mark_dirty();
        if let Err(error) = crate::config::write_lang_to_paths(self.paths, lang) {
            let message = tr(lang, "无法写入配置：", "cannot write config: ").to_string();
            self.model.push_toast(NoticeKind::Warning, format!("{message}{error}"), self.now);
        }
    }

    fn refresh_cover_kitty_z(&mut self) {
        if self.cover.refresh_kitty_z(&self.model.cfg.graphics, &self.model.caps) {
            self.model.mark_dirty();
        }
    }

    fn enable_kitty_z_for_background(&mut self) {
        let lang = self.model.lang;
        let was_on = self.model.cfg.graphics.kitty_z == KittyZ::On;
        self.model.cfg.graphics.kitty_z = KittyZ::On;
        self.refresh_cover_kitty_z();
        match crate::config::write_kitty_z_to_paths(self.paths, KittyZ::On) {
            Ok(_) => {
                if !was_on {
                    let message = tr(lang, "已自动开启 Kitty 负 z 图层", "Auto-enabled Kitty negative-z layering").to_string();
                    self.toast(NoticeKind::Info, &message);
                }
            }
            Err(error) => {
                let message = tr(lang, "无法写入配置：", "cannot write config: ").to_string();
                self.toast(NoticeKind::Warning, &format!("{message}{error}"));
            }
        }
        self.model.mark_dirty();
    }

    fn apply_settings(&mut self, command: SettingsCommand) {
        let lang = self.model.lang;
        match command {
            SettingsCommand::None => {}
            SettingsCommand::Theme(name) => self.apply_theme(&name, true),
            SettingsCommand::Lang(lang) => self.set_language(lang),
            SettingsCommand::Write(key, value) => {
                let rpc_value = value.clone();
                if let Err(error) = crate::config::write_setting_to_paths(self.paths, key, value) {
                    let message = tr(lang, "无法写入配置：", "cannot write config: ").to_string();
                    self.toast(NoticeKind::Warning, &format!("{message}{error}"));
                }
                // M-3: propagate runtime preferences to the daemon (config.toml
                // is already persisted above; the daemon never writes it).
                match (key, &rpc_value) {
                    ("playback.prefetch_next", SettingValue::Bool(v)) => {
                        self.model.online_set_prefs(Some(*v), None, None, None, None);
                    }
                    ("providers.netease.cache.max_size_mb", SettingValue::Integer(v)) => {
                        let mb = (*v).clamp(0, u32::MAX as i64) as u32;
                        self.model.online_set_prefs(None, Some(mb), None, None, None);
                    }
                    ("providers.netease.cache.max_age_days", SettingValue::Integer(v)) => {
                        let days = (*v).clamp(0, u32::MAX as i64) as u32;
                        self.model.online_set_prefs(None, None, Some(days), None, None);
                    }
                    ("providers.netease.cache.clean_on_startup", SettingValue::Bool(v)) => {
                        self.model.online_set_prefs(None, None, None, Some(*v), None);
                    }
                    ("providers.netease.download.add_to_library", SettingValue::Bool(v)) => {
                        self.model.online_set_prefs(None, None, None, None, Some(*v));
                    }
                    _ => {}
                }
                if key == "playback.mix_queue" {
                    // The daemon reads mix_queue at session start; tell the user
                    // the change is saved and applies after a restart.
                    let note = tr_owned_dl(lang, "混排队列已保存 · 重启会话后生效", "Mixed queue saved · applies after a session restart");
                    self.model.push_toast(NoticeKind::Info, note, self.now);
                }
                // Any backdrop adjustment (position / scale / fit / dim) keeps
                // kitty_z on, exactly like the preset and upload flows.
                if key.starts_with("graphics.background_") {
                    self.enable_kitty_z_for_background();
                }
                self.model.mark_dirty();
            }
            SettingsCommand::Volume(v) => {
                if let Err(error) = crate::config::write_setting_to_paths(self.paths, "playback.volume", v) {
                    let message = tr(lang, "无法写入配置：", "cannot write config: ").to_string();
                    self.toast(NoticeKind::Warning, &format!("{message}{error}"));
                }
                self.send(RpcCommand::Volume { value: VolumeSpec::set(v) });
                if let Some(status) = self.model.status.as_mut() {
                    status.volume = v;
                    status.muted = false;
                }
                self.model.mark_dirty();
            }
            SettingsCommand::Equalizer => {
                // P5b: snapshot the equalizer, persist the [audio] keys in
                // place (comments preserved), then apply the same snapshot to
                // the running daemon/audio engine as a runtime-only RPC.
                let eq = self.model.cfg.audio.equalizer();
                let written = crate::config::write_equalizer_enabled_to_paths(self.paths, eq.enabled)
                    .and_then(|_| {
                        crate::config::write_equalizer_preset_to_paths(self.paths, eq.preset)
                    })
                    .and_then(|_| {
                        crate::config::write_equalizer_preamp_db_to_paths(self.paths, eq.preamp_db)
                    })
                    .and_then(|_| {
                        crate::config::write_equalizer_bands_to_paths(self.paths, &eq.bands_db)
                    });
                if let Err(error) = written {
                    // Keep the in-memory value but never apply or announce a
                    // success that did not reach config.toml.
                    let message =
                        tr(lang, "无法写入均衡器配置: ", "Cannot write equalizer config: ");
                    self.toast(NoticeKind::Warning, &format!("{message}{error}"));
                } else {
                    let dto = crate::daemon::EqualizerDto::from_settings(&eq);
                    match self.client.request(RpcCommand::SetEqualizer { equalizer: dto }) {
                        Ok(RpcResult::Equalizer(_)) => {}
                        Ok(other) => {
                            let message = tr_owned_dl(
                                lang,
                                &format!("均衡器已保存，但当前会话应用失败：意外响应 {other:?}"),
                                &format!(
                                    "Equalizer saved, but applying it to this session failed: unexpected response {other:?}"
                                ),
                            );
                            self.toast(NoticeKind::Warning, &message);
                        }
                        Err(error) => {
                            let message = tr_owned_dl(
                                lang,
                                &format!("均衡器已保存，但当前会话应用失败：{}", error.message()),
                                &format!(
                                    "Equalizer saved, but applying it to this session failed: {}",
                                    error.message()
                                ),
                            );
                            self.toast(NoticeKind::Warning, &message);
                        }
                    }
                }
                self.model.mark_dirty();
            }
            SettingsCommand::Background => {
                let g = self.model.cfg.graphics.clone();
                // Explicit theme backgrounds follow the fit setting; the
                // backdrop plan key includes it and the engine re-bakes/re-sends.
                if let Some(background) = self.model.background.as_mut() {
                    background.fit = g.background_fit;
                }
                let writes: [(&'static str, SettingValue); 15] = [
                    ("graphics.background_normal", g.background_normal.as_str().into()),
                    ("graphics.background_stage", g.background_stage.as_str().into()),
                    ("graphics.background_fit", g.background_fit.as_str().into()),
                    ("graphics.background_dim_normal", g.background_dim_normal.into()),
                    ("graphics.background_dim_stage", g.background_dim_stage.into()),
                    ("graphics.background_normal_image", g.background_normal_image.as_str().into()),
                    ("graphics.background_stage_image", g.background_stage_image.as_str().into()),
                    ("graphics.background_normal_fit", g.background_normal_fit.as_str().into()),
                    ("graphics.background_stage_fit", g.background_stage_fit.as_str().into()),
                    ("graphics.background_normal_scale", g.background_normal_scale.into()),
                    ("graphics.background_stage_scale", g.background_stage_scale.into()),
                    ("graphics.background_normal_x", g.background_normal_x.into()),
                    ("graphics.background_stage_x", g.background_stage_x.into()),
                    ("graphics.background_normal_y", g.background_normal_y.into()),
                    ("graphics.background_stage_y", g.background_stage_y.into()),
                ];
                let mut failed = None;
                for (key, value) in writes {
                    if let Err(error) = crate::config::write_setting_to_paths(self.paths, key, value) {
                        failed = Some(error);
                        break;
                    }
                }
                if let Some(error) = failed {
                    // Keep the warning as the only toast: a success toast would
                    // replace it and hide the write failure.
                    self.toast(NoticeKind::Warning, &format!("{}: {error}", tr(lang, "无法写入配置", "cannot write config")));
                } else {
                    let active = g.background_normal.as_str() != "none"
                        || g.background_stage.as_str() != "none"
                        || !g.background_normal_image.is_empty()
                        || !g.background_stage_image.is_empty();
                    if active {
                        self.enable_kitty_z_for_background();
                    }
                    let custom = !g.background_normal_image.is_empty() || !g.background_stage_image.is_empty();
                    let note = if !self.model.caps.kitty {
                        tr(lang, "当前终端不支持背景图 · 已保存", "This terminal has no image backdrop · saved")
                    } else if custom {
                        tr(lang, "背景已保存 · 可预览调位置", "Backdrop saved · tune in preview")
                    } else {
                        tr(lang, "背景预设已保存 · 进入舞台时切换", "Backdrop preset saved · switches with the stage")
                    };
                    self.toast(NoticeKind::Info, note);
                }
                self.model.mark_dirty();
            }
            SettingsCommand::OpenBgLibrary(slot) => {
                let cmd = settings::open_bg_library(self.model, self.paths, slot);
                self.apply_settings(cmd);
            }
            SettingsCommand::Confirm(action) => self.open_confirm(action),
            SettingsCommand::OpenLogin => {
                self.open_login_modal();
            }
            SettingsCommand::Toast(message) => self.toast(NoticeKind::Info, &message),
            SettingsCommand::OnlineLogout => {
                self.model.online_logout(self.now);
            }
            SettingsCommand::OnlineSetEnabled(enabled) => {
                self.model.online_set_enabled(enabled, self.now);
            }
            SettingsCommand::OnlineSetQuality(quality) => {
                self.model.online_set_quality(quality, self.now);
            }
            SettingsCommand::OnlineRetryDownloads => {
                self.model.online_retry_failed_downloads(self.now);
            }
            SettingsCommand::Privacy => {
                let message = tr_owned_dl(
                    lang,
                    "仅登录后启用在线 · 凭据只存本机，不写入日志。 在线内容仅供个人播放，不提供受保护内容的解密或导出。 下载与缓存来自公开接口，请遵守当地法律与平台条款。",
                    "Online is enabled only after sign-in; credentials stay on this device and are never logged. Online content is for personal playback only; protected content is never decrypted or exported. Downloads and cache come from public endpoints; follow local law and the platform terms.",
                );
                self.model.push_overlay(
                    Overlay::Error { title: tr(lang, "隐私与免责声明", "Privacy & disclaimer").to_string(), message },
                    self.now,
                );
            }
            SettingsCommand::OpenDownloads => {
                self.model.online_refresh_status();
                self.open_layer(Overlay::Downloads { sel: 0, scroll: 0 });
            }
        }
    }

    fn open_login_modal(&mut self) {
        // opens the modal only; no network request until a method is chosen.
        // A fresh generation keeps late results from an older modal out (L-3).
        self.model.online_ensure_status();
        let mut login = LoginState::new();
        login.qr_generation = self.model.online.new_generation();
        self.open_layer(Overlay::Login(login));
    }

    fn open_online_search_scope(&mut self, scope: usize) {
        self.model.online_ensure_status();
        let kind = online::search_kind_for_scope(scope);
        self.model.online.search.kind = kind;
        self.open_layer(Overlay::Search { scope, list: false });
    }

    fn open_online_detail(&mut self, kind: DetailKind) {
        if matches!(&kind, DetailKind::Daily | DetailKind::Radio) && !self.model.online.logged_in() {
            self.open_login_modal();
            return;
        }
        let now = self.now;
        self.model.online_open_detail(kind, now);
        if matches!(self.model.overlays.top(), Some(Overlay::OnlineDetail)) {
            self.model.overlays.pop();
        }
        self.model.push_overlay(Overlay::OnlineDetail, now);
    }

    /// Open the daily-picks / personal-radio section: unlock needs a login.
    fn online_open_login_section(&mut self, tab: usize, prompt_login: bool) {
        let now = self.now;
        self.model.online.home.tab = tab;
        self.model.online.home.sel = 0;
        self.model.online.home.offset = 0;
        if self.model.online.logged_in() {
            let kind = if tab == online::ONLINE_TAB_DAILY {
                DetailKind::Daily
            } else {
                DetailKind::Radio
            };
            self.open_online_detail(kind);
            return;
        }
        self.model.mark_dirty();
        if prompt_login {
            self.open_login_modal();
        }
        let _ = now;
    }

    fn online_home_activate(&mut self) {
        let now = self.now;
        match self.model.online.home.tab {
            online::ONLINE_TAB_RECOMMENDED => {
                if self.model.online.loaded && !self.model.online.enabled {
                    self.open_login_modal();
                    return;
                }
                if let Some(pl) = self.model.online.home.recommended.get(self.model.online.home.sel).cloned() {
                    self.open_online_detail(DetailKind::Playlist { id: pl.id });
                } else if self.model.online.home.rec_error.is_some() {
                    self.model.online_refresh_recommended(now);
                } else if !self.model.online.home.rec_loaded && !self.model.online.home.rec_loading {
                    self.model.online_home_show_recommended(now);
                }
            }
            online::ONLINE_TAB_DAILY | online::ONLINE_TAB_RADIO => {
                if !self.model.online.logged_in() {
                    self.open_login_modal();
                    return;
                }
                let kind = if self.model.online.home.tab == online::ONLINE_TAB_DAILY {
                    DetailKind::Daily
                } else {
                    DetailKind::Radio
                };
                self.open_online_detail(kind);
            }
            ONLINE_TAB_MINE => {
                if !self.model.online.logged_in() {
                    self.open_login_modal();
                    return;
                }
                if let Some(pl) = self.model.online.home.playlists.get(self.model.online.home.sel).cloned() {
                    self.open_online_detail(DetailKind::Playlist { id: pl.id });
                } else if self.model.online.home.error.is_some() {
                    self.model.online_refresh_home(false, now);
                }
            }
            ONLINE_TAB_ALBUMS => self.open_online_search_scope(1),
            ONLINE_TAB_ARTISTS => self.open_online_search_scope(2),
            _ => {}
        }
    }

    fn online_after_home_move(&mut self) {
        let now = self.now;
        if self.model.source != Source::Online {
            return;
        }
        match self.model.online.home.tab {
            ONLINE_TAB_MINE => {
                let h = &self.model.online.home;
                if h.has_more && !h.loading && !h.playlists.is_empty() && h.sel + 1 >= h.playlists.len() {
                    self.model.online_refresh_home(true, now);
                }
                let _ = self.model.online_request_home_covers();
            }
            online::ONLINE_TAB_RECOMMENDED => {
                let _ = self.model.online_request_home_covers();
            }
            _ => {}
        }
    }

    fn update_overlay<F: FnOnce(&mut Overlay)>(&mut self, edit: F) {
        if let Some(top) = self.model.overlays.top_mut() {
            edit(top);
        }
        self.model.mark_dirty();
    }

    fn palette_len(&self, query: &str, category: usize) -> usize {
        let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
        palette::filter(&items, query, category, 200).len()
    }

    fn palette_activate(&mut self, query: &str, sel: usize, category: usize) {
        let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
        let filtered = palette::filter(&items, query, category, 200);
        let Some(&index) = filtered.get(sel) else {
            return;
        };
        let payload = items[index].payload.clone();
        self.model.close_overlay(self.now);
        match payload {
            PalettePayload::Action(action) => self.run_action(&action),
            PalettePayload::Track(path) => {
                self.send(RpcCommand::Play { paths: vec![path], autoplay: true });
            }
            PalettePayload::Group(key) => {
                if let Some(pos) = self.model.rows.iter().position(|row| matches!(row, Row::Group(g) if g.key == key)) {
                    self.model.set_home_sel(pos);
                    self.model.enter_selected_group();
                }
            }
            PalettePayload::Playlist(name) => {
                self.send(RpcCommand::Playlist { action: PlaylistAction::Play { name } });
            }
            PalettePayload::Theme(name) => self.apply_theme(&name, true),
        }
    }

    // ---- keyboard --------------------------------------------------------

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q')) {
            self.run_action("quit");
            return;
        }
        // Backdrop-only preview owns the keyboard until exited.
        if self.model.bg_preview.active {
            self.bg_preview_key(key);
            return;
        }
        // Text inputs own every character key.
        if self.model.overlays.has_text_input() && self.overlay_text_key(key, self.now) {
            return;
        }
        if let Some(top) = self.model.overlays.top().cloned() {
            // Esc pops one layer (text inputs handled above); settings in-page
            // sub-views (library / upload / naming / delete) handle Esc first.
            if matches!(key.code, KeyCode::Esc) && !self.settings_subview_open() {
                self.pop_layer();
                return;
            }
            // Global stage shortcut works from full pages that otherwise own the
            // keyboard (online detail, search, help, settings without subview).
            // FilePicker / Guide / modals / text inputs keep their own handling.
            let stage_from_page = match &top {
                Overlay::OnlineDetail | Overlay::Search { .. } | Overlay::Help { .. } => true,
                Overlay::Settings => !self.settings_subview_open(),
                _ => false,
            };
            if stage_from_page {
                if let Some(action) = self.model.keymap.resolve(&key) {
                    if action == "stage" {
                        self.run_action("stage");
                        return;
                    }
                }
            }
            match &top {
                Overlay::FilePicker(_) => {
                    self.picker_key(key);
                    return;
                }
                Overlay::Settings => {
                    self.settings_key(key);
                    return;
                }
                Overlay::OnlineDetail => {
                    self.online_detail_key(key);
                    return;
                }
                Overlay::Search { scope, list } => {
                    let handled = if self.model.source == Source::Online {
                        self.online_search_key(key, *list)
                    } else {
                        self.search_key(key, *scope, *list)
                    };
                    if handled {
                        return;
                    }
                }
                Overlay::Help { scroll } => {
                    if self.help_key(key, *scroll) {
                        return;
                    }
                }
                Overlay::Guide => {
                    if matches!(key.code, KeyCode::Enter) {
                        self.model.close_overlay(self.now);
                        return;
                    }
                    if let Some(action) = self.model.keymap.resolve(&key) {
                        if action == "detach" {
                            self.model.exit = Some(Exit::GuideQuit);
                            return;
                        }
                    }
                    return;
                }
                Overlay::Confirm(_)
                | Overlay::Error { .. }
                | Overlay::SessionEnded { .. }
                | Overlay::Login(_)
                | Overlay::OnlineError(_) => {
                    if self.modal_key(key, &top) {
                        return;
                    }
                }
                Overlay::Palette { .. } | Overlay::PlaylistSave { .. } | Overlay::OpenDir { .. } => {
                    if self.overlay_text_key(key, self.now) {
                        return;
                    }
                }
                Overlay::Queue | Overlay::Menu { .. } | Overlay::LyricsOptions { .. } | Overlay::SpectrumOptions { .. } | Overlay::Downloads { .. } | Overlay::PlaylistOpen { .. } => {
                    if self.sheet_key(key, &top) {
                        return;
                    }
                }
                _ => {}
            }
            if matches!(top, Overlay::Stage) && key.code == KeyCode::Char('R') && !ctrl {
                self.online_refresh_current_media();
                self.model.online_retry_liked_state();
                self.model.mark_dirty();
                return;
            }
            // Focus trap: only the stage and sheets let playback / layer hotkeys
            // through; settings, help, search, guide and modals own the keyboard.
            let allow_global = matches!(
                top,
                Overlay::Stage
                    | Overlay::Queue
                    | Overlay::Menu { .. }
                    | Overlay::LyricsOptions { .. }
                    | Overlay::SpectrumOptions { .. }
                    | Overlay::Downloads { .. }
                    | Overlay::PlaylistOpen { .. }
            );
            if allow_global {
                if let Some(action) = self.model.keymap.resolve(&key) {
                    self.run_action(&action);
                }
            }
            return;
        }
        // Home banner advertises `x` to dismiss it.
        if self.model.banner.is_some() && key.code == KeyCode::Char('x') && !ctrl {
            self.model.clear_banner();
            return;
        }
        // Base room (home): online views intercept retry keys first.
        if self.model.source == Source::Online && self.online_base_key(&key) {
            return;
        }
        if let Some(action) = self.model.keymap.resolve(&key) {
            self.run_action(&action);
            if self.model.source == Source::Online {
                self.online_after_home_move();
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        let Some(top) = self.model.overlays.top().cloned() else {
            return;
        };
        let clean = paste_single_line(text);
        if clean.is_empty() {
            return;
        }
        if self.model.settings.bg_name.is_some() {
            if let Some(state) = self.model.settings.bg_name.as_mut() {
                state.text.insert_str(&clean);
                state.error = None;
                state.overwrite = false;
            }
            self.model.mark_dirty();
            return;
        }
        if let Some(state) = self.model.settings.bg_upload.as_mut() {
            let lang = self.model.lang;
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
            self.model.mark_dirty();
            return;
        }
        if self.model.settings.bg_library.is_some() || self.model.settings.bg_delete.is_some() {
            return;
        }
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
            Overlay::Palette { mut query, category, .. } => {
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
            Overlay::Login(mut login) if login.tab != 0 => {
                login.push_str(&clean);
                login.error = None;
                login.info = None;
                if let Some(Overlay::Login(slot)) = self.model.overlays.top_mut() {
                    *slot = login;
                }
                self.model.mark_dirty();
            }
            _ => {}
        }
    }

    /// Local search page: cycle the result scope (全部/曲目/专辑/艺术家).
    fn search_scope_cycle(&mut self, scope: usize, dir: i32) {
        let count = 4usize;
        let next = ((scope as i32 + dir).rem_euclid(count as i32)) as usize;
        if let Some(Overlay::Search { scope: slot, list, .. }) = self.model.overlays.top_mut() {
            *slot = next;
            *list = false;
        }
        let view = match next {
            2 => BrowseView::Albums,
            3 => BrowseView::Artists,
            _ => BrowseView::All,
        };
        self.model.view = view;
        self.model.drill.clear();
        self.model.sel = 0;
        self.model.offset = 0;
        self.model.rebuild_rows();
        self.model.mark_dirty();
    }

    fn search_set_list(&mut self, value: bool) {
        if let Some(Overlay::Search { list, .. }) = self.model.overlays.top_mut() {
            *list = value;
        }
    }

    fn search_key(&mut self, key: KeyEvent, scope: usize, list: bool) -> bool {
        let lang = self.model.lang;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.pop_layer();
            }
            KeyCode::Enter => {
                let visible = search_visible_rows(self.model, self.layout);
                self.model.list_height = visible;
                if matches!(self.model.rows.get(self.model.sel), Some(Row::Group(_))) {
                    self.model.enter_selected_group();
                } else {
                    actions::play_selected(&mut self.ctx());
                    self.model.overlays.pop();
                    self.model.clear_filter();
                }
            }
            // Down / Up move from the query into the result list, then select.
            KeyCode::Down => {
                if list {
                    self.model.move_sel(1);
                } else {
                    self.search_set_list(true);
                }
            }
            KeyCode::Up => {
                if list {
                    self.model.move_sel(-1);
                } else {
                    self.search_set_list(true);
                }
            }
            KeyCode::Char('j') if list => self.model.move_sel(1),
            KeyCode::Char('k') if list => self.model.move_sel(-1),
            KeyCode::PageDown if list => self.model.page(1),
            KeyCode::PageUp if list => self.model.page(-1),
            KeyCode::Home if list => self.model.home(),
            KeyCode::End if list => self.model.end(),
            KeyCode::Char('e') if !ctrl && list => {
                let paths = self.model.selected_paths();
                if !paths.is_empty() {
                    self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Next { paths } });
                    self.toast(NoticeKind::Info, tr(lang, "已设为下一首", "Queued next"));
                }
            }
            KeyCode::Char('a') if !ctrl && list => {
                let paths = self.model.selected_paths();
                if !paths.is_empty() {
                    self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Add { paths } });
                    self.toast(NoticeKind::Info, tr(lang, "已加入队尾", "Added to queue"));
                }
            }
            KeyCode::Char('i') if !ctrl && list => {
                self.toast(NoticeKind::Info, tr(lang, "详情：本地曲目可在首页按 Enter 下钻", "Details: open the album from the home shelf"));
            }
            // Global Tab = source switch (design ruling); scope cycling uses
            // the registered search_scope_next action (Ctrl+B) or ←/→.
            KeyCode::Tab | KeyCode::BackTab => self.toggle_search_source(),
            KeyCode::Char('b') | KeyCode::Char('B') if ctrl => self.search_scope_cycle(scope, 1),
            KeyCode::Left => self.search_scope_cycle(scope, -1),
            KeyCode::Right => self.search_scope_cycle(scope, 1),
            KeyCode::Char('d') if !ctrl && list => self.model.page(1),
            KeyCode::Char('u') if !ctrl && list => self.model.page(-1),
            KeyCode::Backspace => {
                let mut q = self.model.query.clone();
                q.pop();
                self.model.set_query(q);
                self.search_set_list(false);
            }
            KeyCode::Char('u') if ctrl => {
                self.model.set_query(String::new());
                self.search_set_list(false);
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                let mut q = self.model.query.clone();
                q.push(c);
                self.model.set_query(q);
                self.search_set_list(false);
            }
            _ => return false,
        }
        self.model.mark_dirty();
        true
    }

    fn help_key(&mut self, key: KeyEvent, scroll: usize) -> bool {
        let max = overlay_draw::help_max_scroll(self.model, self.layout);
        let page = overlay_draw::help_visible_rows(self.layout) as usize;
        let next = match key.code {
            KeyCode::Char('j') | KeyCode::Down => scroll + 1,
            KeyCode::Char('k') | KeyCode::Up => scroll.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char('d') => scroll + page,
            KeyCode::PageUp | KeyCode::Char('u') => scroll.saturating_sub(page),
            KeyCode::Char('g') | KeyCode::Home => 0,
            KeyCode::Char('G') | KeyCode::End => max,
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.model.close_overlay(self.now);
                return true;
            }
            _ => return false,
        };
        if let Some(Overlay::Help { scroll: slot }) = self.model.overlays.top_mut() {
            *slot = next.min(max);
        }
        self.model.mark_dirty();
        true
    }

    fn modal_key(&mut self, key: KeyEvent, top: &Overlay) -> bool {
        let lang = self.model.lang;
        let _ = lang;
        let now = self.now;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match top {
            Overlay::Confirm(state) => match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let action = state.action.clone();
                    self.confirm_execute(action);
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.model.close_overlay(self.now);
                }
                _ => return false,
            },
            Overlay::Error { .. } => match key.code {
                KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('r') => {
                    self.model.close_overlay(self.now);
                }
                _ => return false,
            },
            Overlay::SessionEnded { .. } => match key.code {
                KeyCode::Enter => {
                    self.model.close_overlay(self.now);
                }
                _ => return false,
            },
            Overlay::Login(login) => match key.code {
                KeyCode::Char('1') => self.model.login_select_tab(0, now),
                KeyCode::Char('2') => self.model.login_select_tab(1, now),
                KeyCode::Char('3') => self.model.login_select_tab(2, now),
                KeyCode::Char('4') => self.model.login_select_tab(3, now),
                KeyCode::Char('m') if !ctrl => self.model.login_cycle_tab(1, now),
                KeyCode::Char('M') => self.model.login_cycle_tab(-1, now),
                KeyCode::Tab => self.model.login_cycle_tab(1, now),
                KeyCode::BackTab => self.model.login_cycle_tab(-1, now),
                KeyCode::Char('r') | KeyCode::Char('R') if !ctrl => self.model.login_start_qr(now),
                KeyCode::Enter | KeyCode::Char(' ') => self.model.login_start_qr(now),
                _ => {
                    let _ = login;
                    return false;
                }
            },
            Overlay::OnlineError(modal) => match key.code {
                KeyCode::Char('r') | KeyCode::Char('R') if !ctrl => self.online_error_retry(modal.clone()),
                KeyCode::Char('n') | KeyCode::Char('N') => self.online_error_next(),
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    fn online_error_retry(&mut self, modal: super::online::OnlineErrorModal) {
        let now = self.now;
        if matches!(self.model.overlays.top(), Some(Overlay::OnlineError(_))) {
            self.model.close_overlay(now);
        }
        if modal.needs_login {
            self.open_login_modal();
            return;
        }
        let target = modal
            .track_id
            .and_then(|tid| {
                self.model
                    .queue
                    .items
                    .iter()
                    .position(|entry| online::remote_song_id(&entry.track.path) == Some(tid))
            })
            .or_else(|| self.model.queue.queue_pos);
        if let Some(index) = target {
            if let Some(tid) = modal.track_id {
                if let Some(entry) = self.model.online.track_online.get_mut(&tid) {
                    entry.failure = None;
                    entry.progress = None;
                }
            }
            self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Play { index } });
            let msg = tr(self.model.lang, "正在重试…", "Retrying…");
            self.toast(NoticeKind::Info, msg);
        }
        self.model.mark_dirty();
    }

    fn online_error_next(&mut self) {
        let now = self.now;
        if matches!(self.model.overlays.top(), Some(Overlay::OnlineError(_))) {
            self.model.close_overlay(now);
        }
        self.send(RpcCommand::Next);
    }

    fn sheet_key(&mut self, key: KeyEvent, top: &Overlay) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let lang = self.model.lang;
        match top {
            Overlay::Queue => match key.code {
                KeyCode::Char('u') if ctrl => self.open_confirm(ConfirmAction::ClearQueue),
                KeyCode::Char('g') if ctrl => {
                    if let Some(pos) = self.model.queue.queue_pos {
                        self.model.queue_sel = pos;
                        let h = self.model.queue_height;
                        self.model.sync_queue_offset(h);
                        self.model.mark_dirty();
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => self.model.move_queue_sel(1),
                KeyCode::Char('k') | KeyCode::Up => self.model.move_queue_sel(-1),
                KeyCode::PageDown | KeyCode::Char('d') if !ctrl => {
                    let h = self.model.queue_height.max(1) as i32;
                    self.model.move_queue_sel(h);
                }
                KeyCode::PageUp | KeyCode::Char('u') if !ctrl => {
                    let h = self.model.queue_height.max(1) as i32;
                    self.model.move_queue_sel(-h);
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    self.model.queue_sel = 0;
                    let h = self.model.queue_height;
                    self.model.sync_queue_offset(h);
                    self.model.mark_dirty();
                }
                KeyCode::Char('G') | KeyCode::End => {
                    self.model.queue_sel = self.model.queue.items.len().saturating_sub(1);
                    let h = self.model.queue_height;
                    self.model.sync_queue_offset(h);
                    self.model.mark_dirty();
                }
                KeyCode::Enter => actions::queue_play_selected(&mut self.ctx()),
                KeyCode::Char('x') | KeyCode::Delete => {
                    let index = self.model.queue_sel;
                    self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Remove { index } });
                }
                KeyCode::Char('K') => self.queue_move(-1),
                KeyCode::Char('J') => self.queue_move(1),
                KeyCode::Char('e') if !ctrl => {
                    actions::queue_play_selected(&mut self.ctx());
                }
                KeyCode::Char('R') if !ctrl => {
                    let sel = self.model.queue_sel;
                    if let Some(entry) = self.model.queue.items.get(sel) {
                        if let Some(tid) = online::remote_song_id(&entry.track.path) {
                            let needs_login = self
                                .model
                                .online
                                .track_entry(tid)
                                .and_then(|t| t.failure.as_ref())
                                .map(|f| f.needs_login || f.code == "vip_required")
                                .unwrap_or(false);
                            if needs_login {
                                self.open_login_modal();
                            } else {
                                if let Some(t) = self.model.online.track_online.get_mut(&tid) {
                                    t.failure = None;
                                    t.progress = None;
                                }
                                self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Play { index: sel } });
                                self.toast(NoticeKind::Info, tr(lang, "正在重试…", "Retrying…"));
                            }
                        }
                    }
                }
                KeyCode::Char('i') if !ctrl => self.queue_open_remote_detail(),
                _ => return false,
            },
            Overlay::Menu { sel, .. } => {
                let total = MenuAction::ALL.len();
                let next = match key.code {
                    KeyCode::Char('j') | KeyCode::Down => (*sel + 1).min(total.saturating_sub(1)),
                    KeyCode::Char('k') | KeyCode::Up => sel.saturating_sub(1),
                    KeyCode::Char('g') | KeyCode::Home => 0,
                    KeyCode::Char('G') | KeyCode::End => total.saturating_sub(1),
                    KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('l') => {
                        let action = MenuAction::ALL[(*sel).min(total - 1)];
                        self.menu_activate(action);
                        return true;
                    }
                    _ => return false,
                };
                if let Some(Overlay::Menu { sel: slot, .. }) = self.model.overlays.top_mut() {
                    *slot = next;
                }
                self.model.mark_dirty();
            }
            Overlay::LyricsOptions { sel } => {
                let count = settings::lyrics_sheet_items(&*self.model)
                    .len()
                    .max(settings::LYRICS_SHEET_ROWS);
                let current = (*sel).min(count.saturating_sub(1));
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        let n = (current + 1).min(count.saturating_sub(1));
                        self.set_overlay_sel(n);
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        let n = current.saturating_sub(1);
                        self.set_overlay_sel(n);
                    }
                    KeyCode::Char('h') | KeyCode::Left => {
                        let cmd = settings::lyrics_sheet_adjust(self.model, current, -1);
                        self.apply_settings(cmd);
                    }
                    KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => {
                        let cmd = settings::lyrics_sheet_adjust(self.model, current, 0);
                        self.apply_settings(cmd);
                    }
                    _ => return false,
                }
                self.model.mark_dirty();
            }
            Overlay::SpectrumOptions { sel } => {
                let count = 8usize;
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        let n = (*sel + 1).min(count - 1);
                        self.set_overlay_sel(n);
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        let n = sel.saturating_sub(1);
                        self.set_overlay_sel(n);
                    }
                    KeyCode::Char('z') => {
                        let cmd = settings::cycle_spectrum_style(self.model, 1);
                        self.apply_settings(cmd);
                    }
                    KeyCode::Char('h') | KeyCode::Left => {
                        let cmd = settings::spectrum_sheet_adjust(self.model, *sel, -1);
                        self.apply_settings(cmd);
                    }
                    KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => {
                        let cmd = settings::spectrum_sheet_adjust(self.model, *sel, 0);
                        self.apply_settings(cmd);
                    }
                    _ => return false,
                }
                self.model.mark_dirty();
            }
            Overlay::Downloads { sel, .. } => return self.downloads_sheet_key(key, *sel),
            Overlay::PlaylistOpen { playlists, sel, .. } => match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    let n = (*sel + 1).min(playlists.len().saturating_sub(1));
                    self.playlist_select(n);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    let n = sel.saturating_sub(1);
                    self.playlist_select(n);
                }
                KeyCode::Enter => actions::playlist_play_selected(&mut self.ctx()),
                KeyCode::Char('x') | KeyCode::Delete => {
                    if let Some(pl) = playlists.get(*sel) {
                        let name = pl.name.clone();
                        self.open_confirm(ConfirmAction::DeletePlaylist(name));
                    }
                }
                KeyCode::Char('p') => {
                    let name = actions::default_playlist_name();
                    self.open_layer(Overlay::PlaylistSave { name, from_library: false, error: None, exists: false });
                }
                KeyCode::Char('d') if !ctrl => {
                    if let Some(Overlay::PlaylistOpen { detail_scroll, detail, .. }) = self.model.overlays.top_mut() {
                        let max = detail.as_ref().map(|d| d.entries.len().saturating_sub(1)).unwrap_or(0);
                        *detail_scroll = (*detail_scroll + 1).min(max);
                    }
                    self.model.mark_dirty();
                }
                KeyCode::Char('u') if !ctrl => {
                    if let Some(Overlay::PlaylistOpen { detail_scroll, .. }) = self.model.overlays.top_mut() {
                        *detail_scroll = detail_scroll.saturating_sub(1);
                    }
                    self.model.mark_dirty();
                }
                _ => return false,
            },
            _ => return false,
        }
        let _ = lang;
        true
    }

    fn set_overlay_sel(&mut self, n: usize) {
        self.update_overlay(|top| match top {
            Overlay::LyricsOptions { sel } | Overlay::SpectrumOptions { sel } => *sel = n,
            Overlay::Menu { sel, .. } => *sel = n,
            _ => {}
        });
    }

    fn queue_move(&mut self, delta: i32) {
        let from = self.model.queue_sel;
        let len = self.model.queue.items.len();
        if len < 2 {
            return;
        }
        let to = ((from as i32) + delta).clamp(0, len as i32 - 1) as usize;
        if to == from {
            return;
        }
        self.send(RpcCommand::Queue { action: crate::daemon::QueueAction::Move { from, to } });
        self.model.queue_sel = to;
        let h = self.model.queue_height;
        self.model.sync_queue_offset(h);
    }

    fn menu_activate(&mut self, action: MenuAction) {
        self.model.close_overlay(self.now);
        match action {
            MenuAction::Stage => self.run_action("stage"),
            MenuAction::Search => self.run_action("search"),
            MenuAction::Queue => self.run_action("queue_view"),
            MenuAction::Settings => self.run_action("cycle_view"),
            MenuAction::Help => self.run_action("help"),
            MenuAction::Palette => self.run_action("command_palette"),
            MenuAction::PlaylistOpen => self.run_action("playlist_open"),
            MenuAction::PlaylistSave => self.run_action("playlist_save"),
            MenuAction::OpenDir => self.run_action("open_dir"),
            MenuAction::Downloads => self.run_action("downloads"),
            MenuAction::LyricsOptions => self.run_action("lyrics_options"),
            MenuAction::SpectrumOptions => self.run_action("toggle_spectrum"),
            MenuAction::Login => self.open_login_modal(),
            MenuAction::SourceSwitch => self.run_action("source_switch"),
            MenuAction::Guide => self.run_action("terminal_guide"),
            MenuAction::Detach => self.run_action("detach"),
            MenuAction::Quit => self.run_action("quit"),
        }
    }

    fn playlist_select(&mut self, index: usize) {
        if let Some(Overlay::PlaylistOpen { sel, .. }) = self.model.overlays.top_mut() {
            *sel = index;
        }
        actions::playlist_refresh_detail(&mut self.ctx());
    }

    fn settings_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let section = self.model.settings.section;
        // In-page sub-views own the keyboard while open.
        if self.model.settings.bg_name.is_some() {
            self.bg_name_key(key);
            return true;
        }
        if self.model.settings.bg_delete.is_some() {
            self.bg_delete_key(key);
            return true;
        }
        if self.model.settings.bg_upload.is_some() {
            self.bg_upload_key(key);
            return true;
        }
        if self.model.settings.bg_library.is_some() {
            self.bg_library_key(key);
            return true;
        }
        match key.code {
            KeyCode::Esc => {
                self.pop_layer();
            }
            KeyCode::Char('s') if !ctrl => {
                self.model.close_overlay(self.now);
            }
            KeyCode::Char(c @ '1'..='7') if !ctrl => {
                let target = (c as u8 - b'1') as usize;
                settings::select_section(self.model, target);
                if target == 3 || target == 5 {
                    if self.model.online.loaded {
                        self.model.online_refresh_status();
                    } else {
                        self.model.online_ensure_status();
                    }
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if section == 6 {
                    let max = help_keymap_scroll_max(self.model, self.layout);
                    self.model.settings.scroll = (self.model.settings.scroll + 1).min(max);
                    self.model.mark_dirty();
                } else {
                    settings::move_row(self.model, 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if section == 6 {
                    self.model.settings.scroll = self.model.settings.scroll.saturating_sub(1);
                    self.model.mark_dirty();
                } else {
                    settings::move_row(self.model, -1);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                if section != 6 {
                    let cmd = settings::adjust(self.model, -1);
                    self.apply_settings(cmd);
                }
            }
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Tab => {
                if section != 6 {
                    let cmd = settings::adjust(self.model, 1);
                    self.apply_settings(cmd);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if section != 6 {
                    let cmd = settings::activate(self.model);
                    self.apply_settings(cmd);
                }
            }
            KeyCode::Char('z') if !ctrl => {
                let cmd = settings::cycle_spectrum_style(self.model, 1);
                self.apply_settings(cmd);
            }
            KeyCode::Char('b') if !ctrl => {
                let cmd = settings::cycle_spectrum_style(self.model, -1);
                self.apply_settings(cmd);
            }
            KeyCode::PageDown | KeyCode::Char('d') if !ctrl => {
                if section == 6 {
                    let max = help_keymap_scroll_max(self.model, self.layout);
                    self.model.settings.scroll = (self.model.settings.scroll + 6).min(max);
                    self.model.mark_dirty();
                } else {
                    settings::move_row(self.model, 5);
                }
            }
            KeyCode::PageUp | KeyCode::Char('u') if !ctrl => {
                if section == 6 {
                    self.model.settings.scroll = self.model.settings.scroll.saturating_sub(6);
                    self.model.mark_dirty();
                } else {
                    settings::move_row(self.model, -5);
                }
            }
            _ => return false,
        }
        true
    }

    // ---- text inputs -----------------------------------------------------

    fn overlay_text_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let Some(top) = self.model.overlays.top().cloned() else {
            return false;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match top {
            Overlay::FilePicker(_) => return self.picker_text_key(key),
            Overlay::Palette { mut query, sel, category, .. } => match key.code {
                KeyCode::Esc => {
                    self.model.close_overlay(now);
                }
                KeyCode::Enter => self.palette_activate(&query, sel, category),
                KeyCode::Backspace => {
                    query.pop();
                    self.reset_palette(query, 0, category);
                }
                KeyCode::Up => self.set_palette(query, sel.saturating_sub(1), category),
                KeyCode::Down => {
                    let last = self.palette_len(&query, category).saturating_sub(1);
                    self.set_palette(query, (sel + 1).min(last), category);
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    let count = palette::CATEGORIES.len();
                    let back = key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                    let next = if back { (category + count - 1) % count } else { (category + 1) % count };
                    self.reset_palette(query, 0, next);
                }
                KeyCode::Char('u') if ctrl => self.reset_palette(String::new(), 0, category),
                KeyCode::Char(c) if !ctrl => {
                    query.push(c);
                    self.reset_palette(query, 0, category);
                }
                _ => return false,
            },
            Overlay::PlaylistSave { mut name, from_library, exists, .. } => match key.code {
                KeyCode::Esc => {
                    self.model.close_overlay(now);
                }
                KeyCode::Enter => {
                    actions::playlist_save_submit(&mut self.ctx(), name.clone(), from_library, exists);
                    self.refresh_playlists();
                }
                KeyCode::Tab => self.update_overlay(|top| {
                    if let Overlay::PlaylistSave { from_library, error, .. } = top {
                        *from_library = !*from_library;
                        *error = None;
                    }
                }),
                KeyCode::Backspace => {
                    name.pop();
                    self.set_playlist_name(name);
                }
                KeyCode::Char('u') if ctrl => self.set_playlist_name(String::new()),
                KeyCode::Char(c) if !ctrl => {
                    name.push(c);
                    self.set_playlist_name(name);
                }
                _ => return false,
            },
            Overlay::OpenDir { mut input, candidates, sel, .. } => match key.code {
                KeyCode::Esc => {
                    self.model.close_overlay(now);
                }
                KeyCode::Enter => self.apply_open_dir_input(input),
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
                KeyCode::Char('u') if ctrl => self.set_open_dir_input(String::new()),
                KeyCode::Char(c) if !ctrl => {
                    input.push(c);
                    self.set_open_dir_input(input);
                }
                _ => return false,
            },
            Overlay::Login(mut login) => {
                let store = |slot: &mut Overlay, value: super::online::LoginState| {
                    if let Overlay::Login(state) = slot {
                        *state = value;
                    }
                };
                match key.code {
                    KeyCode::Esc => {
                        self.pop_layer();
                        return true;
                    }
                    KeyCode::Tab => self.model.login_focus_move(1),
                    KeyCode::BackTab => self.model.login_focus_move(-1),
                    KeyCode::Down => self.model.login_focus_move(1),
                    KeyCode::Up => self.model.login_focus_move(-1),
                    KeyCode::Enter => self.model.login_submit(now),
                    KeyCode::Char('s') | KeyCode::Char('S') if ctrl => self.model.login_send_sms(now),
                    KeyCode::Char('m') | KeyCode::Char('M') if ctrl => self.model.login_cycle_tab(1, now),
                    KeyCode::Char(c @ '1'..='4') if ctrl => {
                        self.model.login_select_tab((c as u8 - b'1') as usize, now);
                    }
                    KeyCode::Backspace => {
                        login.backspace();
                        login.error = None;
                        login.info = None;
                        if let Some(top) = self.model.overlays.top_mut() {
                            store(top, login);
                        }
                        self.model.mark_dirty();
                    }
                    KeyCode::Char('u') if ctrl => {
                        login.clear_field();
                        login.error = None;
                        if let Some(top) = self.model.overlays.top_mut() {
                            store(top, login);
                        }
                        self.model.mark_dirty();
                    }
                    KeyCode::Char(c) if !ctrl => {
                        login.push_char(c);
                        login.error = None;
                        login.info = None;
                        if let Some(top) = self.model.overlays.top_mut() {
                            store(top, login);
                        }
                        self.model.mark_dirty();
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn apply_open_dir_input(&mut self, input: String) {
        let paths: Vec<String> = input.split_whitespace().map(expand_tilde).collect();
        if paths.is_empty() {
            let message = tr(self.model.lang, "请输入至少一个目录", "enter at least one folder").to_string();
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

    fn picker_panel_rect(&self) -> Rect {
        let _ = self.layout.overlay_area();
        Rect::new(1, 1, self.layout.cols.saturating_sub(2), self.layout.rows.saturating_sub(2))
    }

    fn picker_visible_rows(&self) -> usize {
        let lang = self.model.lang;
        let rect = self.picker_panel_rect();
        match self.model.overlays.top() {
            Some(Overlay::FilePicker(state)) => file_picker::geometry(rect, state, lang).list.height.max(1) as usize,
            _ => 1,
        }
    }

    fn open_file_picker(&mut self, mode: PickerMode) {
        let lang = self.model.lang;
        let backgrounds = self.paths.backgrounds_dir();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let start = file_picker::initial_dir(mode, &backgrounds, &self.model.library.roots, self.model.file_picker_last_dir.as_deref(), home.as_deref());
        let quick = file_picker::quick_locations(lang, mode, &backgrounds, &self.model.library.roots, home.as_deref());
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
                    KeyCode::PageDown | KeyCode::Char('d') => state.move_sel(visible as i32, visible, lang),
                    KeyCode::PageUp | KeyCode::Char('u') => state.move_sel(-(visible as i32), visible, lang),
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

    fn picker_submit_path(&mut self) {
        let lang = self.model.lang;
        let Some((raw, cwd, mode)) = (match self.model.overlays.top() {
            Some(Overlay::FilePicker(state)) => Some((state.path.text.clone(), state.cwd.clone(), state.mode)),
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
        let Some(target) = file_picker::resolve_path_input(&raw, home.as_deref(), &cwd, &backgrounds) else {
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
                    let message = format!("{}{}", tr(lang, "路径不是文件夹：", "not a folder: "), target.display());
                    self.set_picker_error(message);
                    return;
                }
                let parent = target.parent().map(Path::to_path_buf).unwrap_or_else(|| cwd.clone());
                let canon_target = target.canonicalize().unwrap_or_else(|_| target.clone());
                let (ok, found) = match self.model.overlays.top_mut() {
                    Some(Overlay::FilePicker(state)) => {
                        state.filter.clear();
                        let ok = state.load_dir(&parent, lang, Some(&canon_target));
                        let found = ok && state.entries.get(state.sel).map(|entry| entry.path == canon_target || entry.path.canonicalize().ok().as_deref() == Some(canon_target.as_path())).unwrap_or(false);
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
                        let message = format!("{}{}", tr(lang, "未在文件夹中找到：", "not found in folder: "), target.display());
                        self.set_picker_error(message);
                    }
                }
            }
            _ => {
                let message = format!("{}{}", tr(lang, "路径不存在：", "path not found: "), target.display());
                self.set_picker_error(message);
            }
        }
        self.model.mark_dirty();
    }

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
            self.set_picker_error(tr(lang, "没有可选择的项目", "nothing to select").to_string());
            return;
        };
        // Background images are no longer imported through the Ctrl+O picker:
        // the settings page owns the background library, the mini upload picker
        // and the naming modal (so the file always lands in backgrounds/ with a
        // chosen name). Keep the message actionable if an Image picker is opened.
        let _ = entry;
        self.set_picker_error(
            tr(
                lang,
                "请在 设置 › 外观 › 正常背景图 / 舞台背景图 中选择或上传",
                "Pick or upload backdrops in Settings › Appearance",
            )
            .to_string(),
        );
    }

    fn confirm_library_folder(&mut self, cwd: PathBuf) {
        let lang = self.model.lang;
        let path = cwd.to_string_lossy().into_owned();
        match self.client.request(RpcCommand::SetLibraryRoots { paths: vec![path] }) {
            Ok(_) => {
                self.model.pending_library_refresh = true;
                self.model.file_picker_last_dir = Some(cwd);
                self.model.close_overlay(self.now);
                self.toast(NoticeKind::Info, tr(lang, "已更新曲库目录", "Library folders updated"));
            }
            Err(error) => {
                let message = error.message();
                self.set_picker_error(message);
            }
        }
    }

    // ---- backdrop preview, library, upload picker and naming ------------

    fn clear_settings_subviews(&mut self) {
        self.model.settings.bg_library = None;
        self.model.settings.bg_upload = None;
        self.model.settings.bg_name = None;
        self.model.settings.bg_delete = None;
    }

    fn settings_subview_open(&self) -> bool {
        matches!(self.model.overlays.top(), Some(Overlay::Settings))
            && (self.model.settings.bg_name.is_some()
                || self.model.settings.bg_delete.is_some()
                || self.model.settings.bg_upload.is_some()
                || self.model.settings.bg_library.is_some())
    }

    fn bg_preview_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        let now = self.now;
        let cmd = match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('s') => {
                settings::preview_exit(self.model, now);
                return;
            }
            KeyCode::Tab => settings::preview_action(self.model, settings::PreviewAction::ToggleSlot, now),
            KeyCode::Left => settings::preview_action(self.model, settings::PreviewAction::X(-1), now),
            KeyCode::Right => settings::preview_action(self.model, settings::PreviewAction::X(1), now),
            KeyCode::Up => settings::preview_action(self.model, settings::PreviewAction::Y(-1), now),
            KeyCode::Down => settings::preview_action(self.model, settings::PreviewAction::Y(1), now),
            KeyCode::Char('[') => settings::preview_action(self.model, settings::PreviewAction::Scale(-1), now),
            KeyCode::Char(']') => settings::preview_action(self.model, settings::PreviewAction::Scale(1), now),
            KeyCode::Char('f') | KeyCode::Char('F') => {
                settings::preview_action(self.model, settings::PreviewAction::FitNext, now)
            }
            KeyCode::Char('h') | KeyCode::Char('-') | KeyCode::Char('_') => {
                settings::preview_action(self.model, settings::PreviewAction::Dim(-1), now)
            }
            KeyCode::Char('l') | KeyCode::Char('+') | KeyCode::Char('=') => {
                settings::preview_action(self.model, settings::PreviewAction::Dim(1), now)
            }
            _ => SettingsCommand::None,
        };
        self.apply_settings(cmd);
    }

    fn bg_name_edit<F: FnOnce(&mut file_picker::LineEdit)>(&mut self, edit: F) {
        if let Some(state) = self.model.settings.bg_name.as_mut() {
            edit(&mut state.text);
            if state.error.is_some() {
                state.error = None;
                state.overwrite = false;
            }
        }
        self.model.mark_dirty();
    }

    fn bg_name_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => settings::cancel_bg_name(self.model),
            KeyCode::Enter => {
                let cmd = settings::bg_name_submit(self.model, self.paths);
                self.apply_settings(cmd);
            }
            KeyCode::Left => self.bg_name_edit(|edit| edit.left()),
            KeyCode::Right => self.bg_name_edit(|edit| edit.right()),
            KeyCode::Home => self.bg_name_edit(|edit| edit.home()),
            KeyCode::End => self.bg_name_edit(|edit| edit.end()),
            KeyCode::Backspace => self.bg_name_edit(|edit| edit.backspace()),
            KeyCode::Delete => self.bg_name_edit(|edit| edit.delete()),
            KeyCode::Char('u') if ctrl => self.bg_name_edit(|edit| edit.clear()),
            KeyCode::Char('a') if ctrl => self.bg_name_edit(|edit| edit.home()),
            KeyCode::Char('e') if ctrl => self.bg_name_edit(|edit| edit.end()),
            KeyCode::Char(c) if !ctrl => self.bg_name_edit(|edit| edit.insert_char(c)),
            _ => {}
        }
    }

    fn bg_delete_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.model.settings.bg_delete = None;
                self.model.mark_dirty();
            }
            KeyCode::Enter
            | KeyCode::Char('y')
            | KeyCode::Char('Y')
            | KeyCode::Char('d')
            | KeyCode::Char('D')
            | KeyCode::Delete => self.bg_delete_confirm(),
            _ => {}
        }
    }

    fn bg_delete_confirm(&mut self) {
        let Some(name) = self.model.settings.bg_delete.take() else {
            return;
        };
        let cmd = settings::bg_library_delete(self.model, self.paths, &name);
        self.apply_settings(cmd);
        self.model.mark_dirty();
    }

    fn bg_library_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }
        let lang = self.model.lang;
        match key.code {
            KeyCode::Esc => {
                self.model.settings.bg_library = None;
                self.model.settings.bg_delete = None;
                self.model.mark_dirty();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                settings::bg_library_move(self.model, 1);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                settings::bg_library_move(self.model, -1);
            }
            KeyCode::PageDown => {
                settings::bg_library_move(self.model, 6);
            }
            KeyCode::PageUp => {
                settings::bg_library_move(self.model, -6);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                settings::bg_library_set_sel(self.model, 0);
            }
            KeyCode::End | KeyCode::Char('G') => {
                let last = self
                    .model
                    .settings
                    .bg_library
                    .as_ref()
                    .map(|lib| lib.entries.len().saturating_sub(1))
                    .unwrap_or(0);
                settings::bg_library_set_sel(self.model, last);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let cmd = settings::bg_library_select(self.model);
                self.apply_settings(cmd);
            }
            KeyCode::Char('u') | KeyCode::Char('U') => self.open_bg_upload(),
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if !settings::begin_bg_rename(self.model) {
                    self.toast(
                        NoticeKind::Info,
                        tr(lang, "背景库里还没有图片 · 按 u 上传", "No images yet · press u to upload"),
                    );
                }
            }
            KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Delete => {
                let name = self
                    .model
                    .settings
                    .bg_library
                    .as_ref()
                    .and_then(|lib| lib.entries.get(lib.sel).cloned());
                match name {
                    Some(name) => {
                        self.model.settings.bg_delete = Some(name);
                        self.model.mark_dirty();
                    }
                    None => self.toast(
                        NoticeKind::Info,
                        tr(lang, "背景库里还没有图片 · 按 u 上传", "No images yet · press u to upload"),
                    ),
                }
            }
            _ => {}
        }
    }

    fn click_bg_library(&mut self, x: u16, y: u16, double: bool) {
        let Some(list) = settings_draw::library_list_rect(self.layout) else {
            return;
        };
        let Some(lib) = self.model.settings.bg_library.as_ref() else {
            return;
        };
        let total = lib.entries.len();
        if total == 0 || !inside(list, x, y) {
            return;
        }
        let visible = list.height as usize;
        let start = file_picker::selection_window(lib.scroll, lib.sel.min(total - 1), visible.max(1), total);
        let index = start + (y - list.y) as usize;
        if index >= total {
            return;
        }
        settings::bg_library_set_sel(self.model, index);
        if double {
            let cmd = settings::bg_library_select(self.model);
            self.apply_settings(cmd);
        }
    }

    fn open_bg_upload(&mut self) {
        let lang = self.model.lang;
        let backgrounds = self.paths.backgrounds_dir();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let start = file_picker::initial_dir(
            PickerMode::Image,
            &backgrounds,
            &self.model.library.roots,
            self.model.file_picker_last_dir.as_deref(),
            home.as_deref(),
        );
        let quick = file_picker::quick_locations(
            lang,
            PickerMode::Image,
            &backgrounds,
            &self.model.library.roots,
            home.as_deref(),
        );
        let state = FilePicker::new(PickerMode::Image, &start, lang).with_places(home, quick);
        self.model.settings.bg_upload = Some(state);
        self.model.mark_dirty();
    }

    fn bg_upload_visible_rows(&self) -> usize {
        let rect = settings_draw::upload_panel_rect(self.layout);
        match self.model.settings.bg_upload.as_ref() {
            Some(state) => {
                file_picker::mini_geometry(rect, state, self.model.lang)
                    .list
                    .height
                    .max(1) as usize
            }
            _ => 1,
        }
    }

    fn set_bg_upload_error(&mut self, message: String) {
        if let Some(state) = self.model.settings.bg_upload.as_mut() {
            state.error = Some(message);
        }
        self.model.mark_dirty();
    }

    fn bg_upload_activate(&mut self) {
        let lang = self.model.lang;
        let outcome = match self.model.settings.bg_upload.as_mut() {
            Some(state) => state.enter_or_confirm(lang),
            _ => return,
        };
        match outcome {
            PickerActivate::Confirm => self.bg_upload_confirm(),
            PickerActivate::Error(message) => self.set_bg_upload_error(message),
            PickerActivate::Entered => self.model.mark_dirty(),
        }
    }

    fn bg_upload_confirm(&mut self) {
        let lang = self.model.lang;
        let Some((mode, selected)) = self
            .model
            .settings
            .bg_upload
            .as_ref()
            .map(|state| (state.mode, state.selected().cloned()))
        else {
            return;
        };
        if mode != PickerMode::Image {
            return;
        }
        let Some(entry) = selected else {
            self.set_bg_upload_error(tr(lang, "没有可选择的项目", "nothing to select").to_string());
            return;
        };
        if entry.kind != EntryKind::Image {
            self.set_bg_upload_error(
                tr(lang, "仅支持 png / jpg / jpeg / webp 图片", "supported formats: png / jpg / jpeg / webp")
                    .to_string(),
            );
            return;
        }
        if settings::begin_bg_upload_name(self.model, &entry.path) {
            self.model.file_picker_last_dir = entry.path.parent().map(Path::to_path_buf);
        }
        self.model.mark_dirty();
    }

    fn bg_upload_key(&mut self, key: KeyEvent) {
        let lang = self.model.lang;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let uses_text = matches!(
            self.model.settings.bg_upload.as_ref().map(|state| state.input),
            Some(PickerInput::Path) | Some(PickerInput::Filter)
        );
        if uses_text {
            self.bg_upload_text_key(key);
            return;
        }
        let visible = self.bg_upload_visible_rows();
        let mut activate = false;
        let mut confirm = false;
        let mut close = false;
        {
            let Some(state) = self.model.settings.bg_upload.as_mut() else {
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
                    KeyCode::PageDown | KeyCode::Char('d') => state.move_sel(visible as i32, visible, lang),
                    KeyCode::PageUp | KeyCode::Char('u') => state.move_sel(-(visible as i32), visible, lang),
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
            self.bg_upload_activate();
        } else if confirm {
            self.bg_upload_confirm();
        } else if close {
            self.model.settings.bg_upload = None;
        }
        self.model.mark_dirty();
    }

    fn bg_upload_text_key(&mut self, key: KeyEvent) {
        let lang = self.model.lang;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut submit_path = false;
        {
            let Some(state) = self.model.settings.bg_upload.as_mut() else {
                return;
            };
            match state.input {
                PickerInput::None => return,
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
            self.bg_upload_submit_path();
        }
        self.model.mark_dirty();
    }

    fn bg_upload_submit_path(&mut self) {
        let lang = self.model.lang;
        let Some((raw, cwd)) = self
            .model
            .settings
            .bg_upload
            .as_ref()
            .map(|state| (state.path.text.clone(), state.cwd.clone()))
        else {
            return;
        };
        if raw.trim().is_empty() {
            self.set_bg_upload_error(tr(lang, "请输入路径", "enter a path").to_string());
            return;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let backgrounds = self.paths.backgrounds_dir();
        let Some(target) = file_picker::resolve_path_input(&raw, home.as_deref(), &cwd, &backgrounds) else {
            self.set_bg_upload_error(tr(lang, "请输入路径", "enter a path").to_string());
            return;
        };
        match std::fs::metadata(&target) {
            Ok(meta) if meta.is_dir() => {
                let ok = match self.model.settings.bg_upload.as_mut() {
                    Some(state) => {
                        state.filter.clear();
                        state.load_dir(&target, lang, None)
                    }
                    None => false,
                };
                if ok {
                    if let Some(state) = self.model.settings.bg_upload.as_mut() {
                        state.input = PickerInput::None;
                        state.path.clear();
                    }
                }
            }
            Ok(meta) if meta.is_file() => {
                if file_picker::is_image_path(&target) {
                    let parent = target.parent().map(Path::to_path_buf).unwrap_or_else(|| cwd.clone());
                    let canon_target = target.canonicalize().unwrap_or_else(|_| target.clone());
                    let (ok, found) = match self.model.settings.bg_upload.as_mut() {
                        Some(state) => {
                            state.filter.clear();
                            let ok = state.load_dir(&parent, lang, Some(&canon_target));
                            let found = ok
                                && state
                                    .entries
                                    .get(state.sel)
                                    .map(|entry| {
                                        entry.path == canon_target
                                            || entry.path.canonicalize().ok().as_deref() == Some(canon_target.as_path())
                                    })
                                    .unwrap_or(false);
                            (ok, found)
                        }
                        None => (false, false),
                    };
                    if ok && found {
                        if let Some(state) = self.model.settings.bg_upload.as_mut() {
                            state.input = PickerInput::None;
                            state.path.clear();
                        }
                        self.bg_upload_confirm();
                    } else if ok {
                        self.set_bg_upload_error(format!(
                            "{}{}",
                            tr(lang, "未在文件夹中找到：", "not found in folder: "),
                            target.display()
                        ));
                    }
                } else {
                    self.set_bg_upload_error(
                        tr(lang, "仅支持 png / jpg / jpeg / webp 图片", "supported formats: png / jpg / jpeg / webp")
                            .to_string(),
                    );
                }
            }
            _ => {
                self.set_bg_upload_error(format!(
                    "{}{}",
                    tr(lang, "路径不存在：", "path not found: "),
                    target.display()
                ));
            }
        }
        self.model.mark_dirty();
    }

    fn click_bg_upload(&mut self, x: u16, y: u16, double: bool) {
        let rect = settings_draw::upload_panel_rect(self.layout);
        let lang = self.model.lang;
        let hit = match self.model.settings.bg_upload.as_ref() {
            Some(state) => file_picker::hit_mini(rect, state, lang, x, y),
            None => PickerHit::Outside,
        };
        match hit {
            PickerHit::Outside => {}
            PickerHit::PathButton => {
                if let Some(state) = self.model.settings.bg_upload.as_mut() {
                    state.begin_path_input();
                }
                self.model.mark_dirty();
            }
            PickerHit::FilterInput => {
                if let Some(state) = self.model.settings.bg_upload.as_mut() {
                    if state.input == PickerInput::None {
                        state.begin_filter_input();
                    }
                }
                self.model.mark_dirty();
            }
            PickerHit::Sidebar(i) => {
                let target = self
                    .model
                    .settings
                    .bg_upload
                    .as_ref()
                    .and_then(|state| state.quick.get(i).map(|q| q.path.clone()));
                if let Some(target) = target {
                    if let Some(state) = self.model.settings.bg_upload.as_mut() {
                        state.load_dir(&target, lang, None);
                    }
                }
                self.model.mark_dirty();
            }
            PickerHit::Row(i) => {
                let visible = self.bg_upload_visible_rows();
                if let Some(state) = self.model.settings.bg_upload.as_mut() {
                    state.set_sel(i, visible, lang);
                }
                self.model.mark_dirty();
                if double {
                    self.bg_upload_confirm();
                }
            }
            PickerHit::PrimaryButton => self.bg_upload_confirm(),
            PickerHit::CancelButton => {
                self.model.settings.bg_upload = None;
                self.model.mark_dirty();
            }
            PickerHit::PathInput | PickerHit::Body => {}
        }
    }

    fn set_palette(&mut self, query: String, sel: usize, category: usize) {
        self.update_overlay(|top| {
            if let Overlay::Palette { query: q, sel: s, category: c, .. } = top {
                *q = query;
                *s = sel;
                *c = category;
            }
        });
    }

    fn reset_palette(&mut self, query: String, sel: usize, category: usize) {
        self.update_overlay(|top| {
            if let Overlay::Palette { query: q, sel: s, category: c, scroll } = top {
                *q = query;
                *s = sel;
                *c = category;
                *scroll = 0;
            }
        });
    }

    fn set_playlist_name(&mut self, name: String) {
        self.update_overlay(|top| {
            if let Overlay::PlaylistSave { name: slot, error, exists, .. } = top {
                *slot = name;
                *error = None;
                *exists = false;
            }
        });
    }

    fn set_open_dir_input(&mut self, input: String) {
        let candidates = actions::open_dir_candidates(&input, &self.model.library.roots);
        self.update_overlay(|top| {
            if let Overlay::OpenDir { input: slot, error, candidates: cand_slot, sel, scroll } = top {
                *slot = input;
                *error = None;
                *cand_slot = candidates;
                *sel = 0;
                *scroll = 0;
            }
        });
    }

    // ---- mouse -----------------------------------------------------------

    pub fn on_mouse(&mut self, mouse: MouseEvent) {
        if !self.model.cfg.ui.mouse {
            return;
        }
        // Press-and-hold backdrop preview: releasing the button exits.
        if self.model.bg_preview.active {
            if matches!(mouse.kind, MouseEventKind::Up(_)) {
                settings::preview_exit(self.model, self.now);
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll(-1, mouse.column, mouse.row),
            MouseEventKind::ScrollUp => self.scroll(1, mouse.column, mouse.row),
            MouseEventKind::Down(MouseButton::Left) => self.click(mouse.column, mouse.row),
            MouseEventKind::Drag(MouseButton::Left) => self.drag(mouse.column, mouse.row),
            MouseEventKind::Up(MouseButton::Left) => self.release(),
            _ => {}
        }
    }

    fn scroll(&mut self, delta: i32, _x: u16, _y: u16) {
        let now = self.now;
        if let Some(top) = self.model.overlays.top().cloned() {
            // Settings in-page sub-views scroll their own lists.
            if self.model.settings.bg_upload.is_some() {
                let lang = self.model.lang;
                let visible = self.bg_upload_visible_rows();
                if let Some(state) = self.model.settings.bg_upload.as_mut() {
                    state.move_sel(-delta, visible, lang);
                }
                self.model.mark_dirty();
                return;
            }
            if self.model.settings.bg_library.is_some() {
                settings::bg_library_move(self.model, -delta);
                return;
            }
            if self.model.settings.bg_name.is_some() || self.model.settings.bg_delete.is_some() {
                return;
            }
            let top_ref = top.clone();
            match top {
                Overlay::Palette { query, sel, category, scroll } => {
                    let len = self.palette_len(&query, category) as i32;
                    let max = (len - 1).max(0);
                    let next = (sel as i32 - delta).clamp(0, max) as usize;
                    let area = overlay_draw::palette_items_area(overlay_draw::modal_rect(self.model, self.layout, &top_ref));
                    let visible = area.height.max(1) as usize;
                    let start = overlay_draw::selection_window(scroll, next, visible, len.max(1) as usize);
                    if let Some(Overlay::Palette { sel: s, scroll: sc, .. }) = self.model.overlays.top_mut() {
                        *s = next;
                        *sc = start;
                    }
                    self.model.mark_dirty();
                }
                Overlay::FilePicker(_) => self.picker_move_sel(-delta),
                Overlay::OpenDir { sel, candidates, .. } => {
                    let next = (sel as i32 - delta).clamp(0, candidates.len().saturating_sub(1) as i32) as usize;
                    self.update_overlay(|top| if let Overlay::OpenDir { sel, .. } = top { *sel = next });
                }
                Overlay::Queue => self.model.move_queue_sel(-delta),
                Overlay::Menu { sel, .. } => {
                    let next = (sel as i32 - delta).clamp(0, MenuAction::ALL.len() as i32 - 1) as usize;
                    self.set_overlay_sel(next);
                }
                Overlay::LyricsOptions { sel } => {
                    let count = settings::lyrics_sheet_items(&*self.model)
                        .len()
                        .max(settings::LYRICS_SHEET_ROWS);
                    let next = (sel as i32 - delta).clamp(0, count.saturating_sub(1) as i32) as usize;
                    self.set_overlay_sel(next);
                }
                Overlay::SpectrumOptions { sel } => {
                    let next = (sel as i32 - delta).clamp(0, 7) as usize;
                    self.set_overlay_sel(next);
                }
                Overlay::PlaylistOpen { sel, playlists, .. } => {
                    let next = (sel as i32 - delta).clamp(0, playlists.len().saturating_sub(1) as i32) as usize;
                    self.playlist_select(next);
                }
                Overlay::Help { scroll } => {
                    let max = overlay_draw::help_max_scroll(self.model, self.layout);
                    let next = (scroll as i32 - delta).clamp(0, max as i32) as usize;
                    if let Some(Overlay::Help { scroll: s }) = self.model.overlays.top_mut() {
                        *s = next;
                    }
                    self.model.mark_dirty();
                }
                Overlay::Search { .. } => {
                    if self.model.source == Source::Online {
                        self.online_search_move(if delta > 0 { -1 } else { 1 });
                    } else if delta > 0 {
                        self.model.move_sel(-1);
                    } else {
                        self.model.move_sel(1);
                    }
                }
                Overlay::OnlineDetail => self.online_detail_move(if delta > 0 { -1 } else { 1 }),
                Overlay::Downloads { .. } => self.online_downloads_move(if delta > 0 { -1 } else { 1 }),
                Overlay::Settings => {
                    if self.model.settings.section == 6 {
                        let max = help_keymap_scroll_max(self.model, self.layout);
                        self.model.settings.scroll = (self.model.settings.scroll as i32 - delta).clamp(0, max as i32) as usize;
                        self.model.mark_dirty();
                    } else if delta > 0 { settings::move_row(self.model, -1); } else { settings::move_row(self.model, 1); }
                }
                _ => {}
            }
            let _ = now;
            return;
        }
        if self.model.stage_is_base() {
            return;
        }
        if delta > 0 {
            self.model.move_home_sel(-1);
        } else {
            self.model.move_home_sel(1);
        }
        self.sync_home_scroll();
        self.model.mark_dirty();
    }

    fn sync_home_scroll(&mut self) {
        let g = list_draw::geom(self.model, self.layout);
        let h = g.wall.height.max(1) as u16;
        let sel = self.model.home_sel();
        if sel < self.model.offset {
            self.model.offset = sel;
        }
        if sel >= self.model.offset + h as usize {
            self.model.offset = sel + 1 - h as usize;
        }
        let max = self.model.home_count().saturating_sub(h as usize);
        self.model.offset = self.model.offset.min(max);
    }

    fn drag(&mut self, x: u16, y: u16) {
        if self.model.dragging_progress {
            let _ = y;
            let rect = self.layout.transport_progress;
            let dur = self.model.duration_ms();
            if rect.width > 0 && dur > 0 {
                self.model.drag_seek = Some(progress_ms_at(rect, x.clamp(rect.x, rect.x + rect.width - 1), dur));
                self.model.mark_dirty();
            }
        } else if self.model.dragging_volume {
            let rect = self.model.volume_drag_rect.unwrap_or(self.layout.transport_volume);
            if rect.width > 0 {
                self.model.drag_volume = Some(volume_at_x(rect, x));
                self.model.mark_dirty();
            }
        } else if let Some((section, row)) = self.model.dragging_slider {
            self.drag_settings_slider(section, row, x);
        }
    }

    /// Live preview for a settings slider drag: update `model.cfg` only (no
    /// config write / RPC per pixel); release commits the final value.
    fn drag_settings_slider(&mut self, section: usize, row: usize, x: u16) {
        if !matches!(self.model.overlays.top(), Some(Overlay::Settings))
            || self.model.settings.section != section
        {
            self.clear_drag_preview();
            return;
        }
        let g = settings_draw::geom(self.model, self.layout);
        let Some((_, track)) = g.slider_tracks.iter().find(|(index, _)| *index == row).copied() else {
            return;
        };
        let ratio = track_ratio(track, x);
        if settings::slider_set_ratio(self.model, section, row, ratio) {
            self.model.drag_slider_changed = true;
            self.model.mark_dirty();
        }
    }

    fn begin_volume_drag(&mut self, x: u16) {
        let rect = self.layout.transport_volume;
        if rect.width == 0 {
            return;
        }
        self.clear_drag_preview();
        self.model.dragging_volume = true;
        self.model.drag_volume = Some(volume_at_x(rect, x));
        self.model.volume_drag_rect = Some(rect);
        self.model.mark_dirty();
    }

    /// Stage page volume widget drag: same preview/commit protocol as the
    /// transport bar, but mapped through the stage widget's own rect.
    fn begin_stage_volume_drag(&mut self, widget: Rect, x: u16) {
        if widget.width == 0 || widget.height == 0 {
            return;
        }
        self.clear_drag_preview();
        self.model.dragging_volume = true;
        self.model.drag_volume = Some(volume_at_x(widget, x));
        self.model.volume_drag_rect = Some(widget);
        self.model.mark_dirty();
    }

    fn release(&mut self) {
        if self.model.dragging_progress {
            self.model.dragging_progress = false;
            if let Some(ms) = self.model.drag_seek {
                actions::seek_absolute(&mut self.ctx(), ms);
            }
            self.model.mark_dirty();
        }
        if self.model.dragging_volume {
            self.model.dragging_volume = false;
            self.model.volume_drag_rect = None;
            if let Some(v) = self.model.drag_volume.take() {
                self.send(RpcCommand::Volume { value: VolumeSpec::set(v) });
                if let Some(status) = self.model.status.as_mut() {
                    status.volume = v;
                    status.muted = false;
                }
            }
            self.model.mark_dirty();
        }
        if let Some((section, row)) = self.model.dragging_slider.take() {
            let changed = self.model.drag_slider_changed;
            self.model.drag_slider_changed = false;
            if changed && matches!(self.model.overlays.top(), Some(Overlay::Settings)) {
                let cmd = settings::slider_commit(self.model, section, row);
                self.apply_settings(cmd);
            }
            self.model.mark_dirty();
        }
    }

    fn click(&mut self, x: u16, y: u16) {
        let now = self.now;
        // A missed mouse-Up never leaves a stale volume / slider drag preview
        // behind once a new press starts.
        self.clear_drag_preview();
        let double = match self.model.last_click {
            Some((at, lx, ly)) => lx == x && ly == y && now.saturating_duration_since(at) < Duration::from_millis(400),
            None => false,
        };
        self.model.last_click = Some((now, x, y));

        if let Some(top) = self.model.overlays.top().cloned() {
            self.click_layer(&top, x, y, double);
            return;
        }
        if self.model.stage_is_base() {
            return;
        }
        // ---- home room ---------------------------------------------------
        // Top bar.
        let hits = header_draw::hits(self.model, self.layout);
        if let Some(r) = hits.source_local {
            if inside(r, x, y) {
                self.model.source = Source::Local;
                self.model.mark_dirty();
                return;
            }
        }
        if let Some(r) = hits.source_online {
            if inside(r, x, y) {
                if self.model.source != Source::Online {
                    self.model.source = Source::Online;
                    self.model.online_bootstrap(now);
                }
                self.model.mark_dirty();
                return;
            }
        }
        if let Some(r) = hits.account {
            if inside(r, x, y) {
                self.open_login_modal();
                return;
            }
        }
        if let Some(r) = hits.search {
            if inside(r, x, y) {
                self.run_action("search");
                return;
            }
        }
        if let Some(r) = hits.menu {
            if inside(r, x, y) {
                self.run_action("menu");
                return;
            }
        }
        // Shelf tabs.
        for (rect, tab) in list_draw::tab_rects(self.model, self.layout) {
            if inside(rect, x, y) {
                match tab {
                    list_draw::HomeTab::Albums => { self.model.home_playlists = false; self.model.set_view(BrowseView::Albums); }
                    list_draw::HomeTab::Artists => { self.model.home_playlists = false; self.model.set_view(BrowseView::Artists); }
                    list_draw::HomeTab::Playlists => {
                        self.model.home_playlists = true;
                        self.model.home_playlist_sel = 0;
                        self.refresh_playlists();
                        self.model.mark_dirty();
                    }
                    list_draw::HomeTab::Folders => { self.model.home_playlists = false; self.model.set_view(BrowseView::Folders); }
                }
                return;
            }
        }
        // Transport bar.
        if inside(self.layout.transport, x, y) {
            for (rect, hit) in footer_draw::hits(self.model, self.layout) {
                if !inside(rect, x, y) {
                    continue;
                }
                match hit {
                    footer_draw::TransportHit::Prev => self.run_action("prev"),
                    footer_draw::TransportHit::PlayPause => self.run_action("play_pause"),
                    footer_draw::TransportHit::Next => self.run_action("next"),
                    footer_draw::TransportHit::Mode => self.run_action("cycle_mode"),
                    footer_draw::TransportHit::Volume => self.begin_volume_drag(x),
                    footer_draw::TransportHit::Cover => self.run_action("stage"),
                    footer_draw::TransportHit::Progress => {
                        if self.model.cfg.ui.progress_click_seek {
                            let dur = self.model.duration_ms();
                            let rect = self.layout.transport_progress;
                            self.model.dragging_progress = true;
                            self.model.drag_seek = Some(progress_ms_at(rect, x.clamp(rect.x, rect.x + rect.width.saturating_sub(1)), dur));
                            self.model.mark_dirty();
                        }
                    }
                }
                return;
            }
            return;
        }
        // Online home: banner, account strip, cards, tabs and playlist rows.
        if self.model.source == Source::Online {
            let g = list_draw::geom(self.model, self.layout);
            if self.model.banner.is_some()
                && y == g.top
                && x >= g.content_x
                && x < g.content_x + g.content_w.saturating_sub(10)
            {
                let now2 = self.now;
                self.model.online.status_loading = false;
                self.model.online_refresh_status();
                if self.model.online.logged_in() {
                    self.model.online_refresh_home(false, now2);
                }
                return;
            }
            let hits = list_draw::online_hit_rects(self.model, self.layout);
            for (rect, hit) in hits {
                if !inside(rect, x, y) {
                    continue;
                }
                match hit {
                    list_draw::OnlineHit::Login => self.open_login_modal(),
                    list_draw::OnlineHit::Tab(i) => self.online_select_tab(i),
                    list_draw::OnlineHit::Card(i) => self.online_card_click(i),
                    list_draw::OnlineHit::Row(i) => {
                        self.model.set_home_sel(i);
                        let _ = self.model.online_request_home_covers();
                        if double {
                            self.online_home_activate();
                        }
                        self.model.mark_dirty();
                    }
                }
                return;
            }
            if let Some(index) = list_draw::online_row_at(self.model, self.layout, y) {
                self.model.set_home_sel(index);
                let _ = self.model.online_request_home_covers();
                if double {
                    self.online_home_activate();
                }
                self.model.mark_dirty();
            }
            return;
        }
        // Wall / list.
        if self.model.wall_mode() {
            if let Some(index) = list_draw::card_at(self.model, self.layout, x, y) {
                self.model.set_home_sel(index);
                if double {
                    self.run_action("play_selected");
                }
                self.model.mark_dirty();
            }
            return;
        }
        if let Some(index) = list_draw::row_at(self.model, self.layout, x, y) {
            self.model.set_home_sel(index);
            self.sync_home_scroll();
            if double {
                self.run_action("play_selected");
            }
            self.model.mark_dirty();
        }
    }

    fn click_layer(&mut self, top: &Overlay, x: u16, y: u16, double: bool) {
        match top {
            Overlay::FilePicker(_) => {
                let rect = self.picker_panel_rect();
                let lang = self.model.lang;
                let hit = match self.model.overlays.top() {
                    Some(Overlay::FilePicker(state)) => file_picker::hit(rect, state, lang, x, y),
                    _ => PickerHit::Outside,
                };
                match hit {
                    PickerHit::Outside => {}
                    PickerHit::PathButton => {
                        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                            state.begin_path_input();
                        }
                        self.model.mark_dirty();
                    }
                    PickerHit::FilterInput => {
                        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                            if state.input == PickerInput::None {
                                state.begin_filter_input();
                            }
                        }
                        self.model.mark_dirty();
                    }
                    PickerHit::Sidebar(i) => {
                        if let Some(Overlay::FilePicker(state)) = self.model.overlays.top_mut() {
                            let target = state.quick.get(i).map(|q| q.path.clone());
                            if let Some(target) = target {
                                state.load_dir(&target, lang, None);
                            }
                        }
                        self.model.mark_dirty();
                    }
                    PickerHit::Row(i) => self.picker_click_row(i, double),
                    PickerHit::PrimaryButton => self.picker_confirm(),
                    PickerHit::CancelButton => {
                        self.model.close_overlay(self.now);
                    }
                    PickerHit::PathInput | PickerHit::Body => {}
                }
            }
            Overlay::Palette { query, sel: _, category, .. } => {
                let rect = overlay_draw::modal_rect(self.model, self.layout, top);
                for (chip, i) in overlay_draw::palette_category_rects(self.model, rect) {
                    if inside(chip, x, y) {
                        self.reset_palette(query.clone(), 0, i);
                        return;
                    }
                }
                let area = overlay_draw::palette_items_area(rect);
                let items = palette::build_items(self.model, &self.model.themes, &self.model.playlists);
                let filtered = palette::filter(&items, query, *category, 200);
                if let Some(index) = overlay_draw::list_index_at(area, y, 0, filtered.len(), false) {
                    if inside(area, x, y) {
                        if double {
                            self.palette_activate(query, index, *category);
                        } else {
                            self.set_palette(query.clone(), index, *category);
                        }
                    }
                }
            }
            Overlay::Confirm(state) => {
                let rect = overlay_draw::modal_rect(self.model, self.layout, top);
                let chips = overlay_draw::confirm_chips(self.model, &state.action);
                let rects = overlay_draw::chip_row(rect, &chips, rect.y + rect.height.saturating_sub(2), rect.x + 2, rect.x + rect.width.saturating_sub(2));
                if let Some(0) = overlay_draw::chip_at(&rects, x, y) {
                    let action = state.action.clone();
                    self.confirm_execute(action);
                } else if let Some(1) = overlay_draw::chip_at(&rects, x, y) {
                    self.model.close_overlay(self.now);
                }
            }
            Overlay::Error { .. } | Overlay::SessionEnded { .. } => {
                let rect = overlay_draw::modal_rect(self.model, self.layout, top);
                let y_chip = rect.y + rect.height.saturating_sub(2);
                if y == y_chip && x >= rect.x + 2 && x < rect.x + rect.width.saturating_sub(2) {
                    self.model.close_overlay(self.now);
                }
            }
            Overlay::Login(login) => {
                let now = self.now;
                let rect = overlay_draw::modal_rect(self.model, self.layout, top);
                for (tab, chip) in overlay_draw::login_tab_rects(self.model, rect) {
                    if inside(chip, x, y) {
                        self.model.login_select_tab(tab, now);
                        return;
                    }
                }
                for (action, chip) in overlay_draw::login_chip_rects(self.model, rect, login) {
                    if inside(chip, x, y) {
                        match action {
                            overlay_draw::LoginChip::Refresh => self.model.login_start_qr(now),
                            overlay_draw::LoginChip::Switch => self.model.login_cycle_tab(1, now),
                            overlay_draw::LoginChip::Cancel => self.pop_layer(),
                            overlay_draw::LoginChip::Submit => self.model.login_submit(now),
                            overlay_draw::LoginChip::SendCode => self.model.login_send_sms(now),
                        }
                        return;
                    }
                }
                if login.tab != 0 {
                    let content = overlay_draw::login_content_rect(self.model, rect);
                    if inside(content, x, y) {
                        let count = login.field_count().max(1);
                        let row_h = 3usize;
                        let rel = (y - content.y) as usize;
                        let field_index = (rel / row_h).min(count - 1);
                        if let Some(Overlay::Login(state)) = self.model.overlays.top_mut() {
                            state.focus = field_index;
                        }
                        self.model.mark_dirty();
                    }
                }
            }
            Overlay::OnlineDetail => self.click_online_detail(x, y, double),
            Overlay::OnlineError(modal) => self.click_online_error(modal, x, y),
            Overlay::PlaylistSave { .. } | Overlay::OpenDir { .. } => {}
            Overlay::Queue => {
                let rect = queue_draw::sheet_rect(self.model, self.layout);
                if x < rect.x {
                    self.model.close_overlay(self.now);
                    return;
                }
                if let Some(row) = queue_draw::item_row_at(self.model, self.layout, y, true) {
                    let index = self.model.queue_offset + row;
                    if index < self.model.queue.items.len() {
                        self.model.queue_sel = index;
                        self.model.mark_dirty();
                        if double {
                            actions::queue_play_selected(&mut self.ctx());
                        }
                    }
                }
            }
            Overlay::Menu { .. } => {
                let rect = queue_draw::sheet_rect(self.model, self.layout);
                if x < rect.x {
                    self.model.close_overlay(self.now);
                    return;
                }
                if let Some(row) = queue_draw::item_row_at(self.model, self.layout, y, false) {
                    let content = queue_draw::content_rect(rect);
                    let sel = self.menu_sel();
                    let visible = content.height as usize;
                    let offset = if sel >= visible { sel + 1 - visible } else { 0 };
                    let index = offset + row;
                    if index < MenuAction::ALL.len() {
                        self.set_overlay_sel(index);
                        if double {
                            self.menu_activate(MenuAction::ALL[index]);
                        }
                    }
                }
            }
            Overlay::LyricsOptions { sel } => {
                let rect = queue_draw::sheet_rect(self.model, self.layout);
                if x < rect.x {
                    self.model.close_overlay(self.now);
                    return;
                }
                let count = settings::lyrics_sheet_items(&*self.model)
                    .len()
                    .max(settings::LYRICS_SHEET_ROWS);
                let current = (*sel).min(count.saturating_sub(1));
                if let Some(row) = queue_draw::lyrics_option_row_at(self.model, self.layout, y, current) {
                    if row < count {
                        if row == current {
                            let cmd = settings::lyrics_sheet_adjust(self.model, row, 0);
                            self.apply_settings(cmd);
                        } else {
                            self.set_overlay_sel(row);
                        }
                    }
                }
            }
            Overlay::SpectrumOptions { sel } => {
                let rect = queue_draw::sheet_rect(self.model, self.layout);
                if x < rect.x {
                    self.model.close_overlay(self.now);
                    return;
                }
                let content = queue_draw::content_rect(rect);
                if inside(content, x, y) {
                    if let Some(row) = queue_draw::item_row_at(self.model, self.layout, y, false) {
                        let preview_h = content.height.min(6).max(2).min(content.height.saturating_sub(4).max(0));
                        let list_budget = content.height.saturating_sub(preview_h + 1) as usize;
                        if row < list_budget {
                            let first = if *sel >= list_budget && list_budget > 0 { *sel + 1 - list_budget } else { 0 };
                            let index = first + row;
                            if index < 8 {
                                if index == *sel {
                                    let cmd = settings::spectrum_sheet_adjust(self.model, index, 0);
                                    self.apply_settings(cmd);
                                } else {
                                    self.set_overlay_sel(index);
                                }
                            }
                        } else {
                            let cmd = settings::cycle_spectrum_style(self.model, 1);
                            self.apply_settings(cmd);
                        }
                    }
                }
            }
            Overlay::Downloads { .. } => {
                let rect = queue_draw::sheet_rect(self.model, self.layout);
                if x < rect.x {
                    self.model.close_overlay(self.now);
                    return;
                }
                if let Some(index) = queue_draw::downloads_row_at(self.model, self.layout, y) {
                    self.model.online.downloads_sel = index;
                    self.model.mark_dirty();
                    if double {
                        let phase = self.model.online.downloads.get(index).map(|d| d.phase.clone());
                        match phase {
                            Some(DownloadPhase::Failed { retryable: true, .. }) => {
                                self.model.online_retry_download_item(index, self.now);
                            }
                            Some(DownloadPhase::Failed { needs_login: true, .. }) => self.open_login_modal(),
                            _ => {}
                        }
                    }
                }
            }
            Overlay::PlaylistOpen { playlists, sel, .. } => {
                let rect = queue_draw::sheet_rect(self.model, self.layout);
                if x < rect.x {
                    self.model.close_overlay(self.now);
                    return;
                }
                let content = queue_draw::content_rect(rect);
                if let Some(row) = queue_draw::item_row_at(self.model, self.layout, y, true) {
                    let list_rows = ((content.height / 2).max(1) as usize).min(playlists.len());
                    if row < list_rows {
                        self.playlist_select(row);
                        if double {
                            actions::playlist_play_selected(&mut self.ctx());
                        }
                    }
                }
                let _ = sel;
            }
            Overlay::Settings => self.click_settings(x, y, double),
            Overlay::Search { scope, .. } => {
                if self.model.source == Source::Online {
                    self.click_online_search(x, y, double);
                    return;
                }
                let rect = overlay_draw::search_content_rect(self.layout);
                for (r, i) in overlay_draw::search_scope_rects(self.model, self.layout) {
                    if inside(r, x, y) {
                        let s = i;
                        let _ = scope;
                        if let Some(Overlay::Search { scope: slot, list, .. }) = self.model.overlays.top_mut() {
                            *slot = s;
                            *list = false;
                        }
                        let view = match s {
                            1 => BrowseView::All,
                            2 => BrowseView::Albums,
                            3 => BrowseView::Artists,
                            _ => BrowseView::All,
                        };
                        self.model.view = view;
                        self.model.drill.clear();
                        self.model.sel = 0;
                        self.model.offset = 0;
                        self.model.rebuild_rows();
                        return;
                    }
                }
                if inside(rect, x, y) {
                    let rel = (y - rect.y) as usize;
                    let offset = self.model.offset;
                    let index = offset + rel;
                    if index < self.model.rows.len() {
                        self.model.sel = index;
                        if double {
                            self.model.list_height = rect.height;
                            actions::play_selected(&mut self.ctx());
                            if !matches!(self.model.overlays.top(), Some(Overlay::Search { .. })) {
                            } else {
                                self.model.overlays.pop();
                                self.model.clear_filter();
                            }
                        }
                        self.model.mark_dirty();
                    }
                }
            }
            Overlay::Help { .. } | Overlay::Guide => {}
            Overlay::Stage => {
                for (rect, hit) in stage_draw::hits(self.model, self.layout) {
                    if !inside(rect, x, y) {
                        continue;
                    }
                    match hit {
                        stage_draw::StageHit::Volume => self.begin_stage_volume_drag(rect, x),
                        stage_draw::StageHit::Favorite => {
                            self.model.online_toggle_current_like(self.now);
                            self.model.mark_dirty();
                        }
                        stage_draw::StageHit::Quality => {
                            let current = OnlineQuality::parse_from_str(
                                self.model.cfg.providers.netease.quality.as_str(),
                            )
                            .unwrap_or(OnlineQuality::Hires);
                            let options = self
                                .model
                                .online
                                .quality_options(self.model.cfg.providers.netease.quality);
                            let pos = options.iter().position(|q| *q == current).unwrap_or(0);
                            let next = if options.is_empty() {
                                current
                            } else {
                                options[(pos + 1) % options.len()]
                            };
                            self.model.online_set_quality(next, self.now);
                            self.model.mark_dirty();
                        }
                    }
                    return;
                }
            }
        }
    }

    fn menu_sel(&self) -> usize {
        match self.model.overlays.top() {
            Some(Overlay::Menu { sel, .. }) => *sel,
            _ => 0,
        }
    }

    // ---- settings mouse --------------------------------------------------

    fn click_settings(&mut self, x: u16, y: u16, double: bool) {
        if self.model.settings.bg_name.is_some() {
            return;
        }
        if self.model.settings.bg_delete.is_some() {
            for (chip, index) in settings_draw::delete_chip_rects(self.model, self.layout) {
                if inside(chip, x, y) {
                    if index == 0 {
                        self.bg_delete_confirm();
                    } else {
                        self.model.settings.bg_delete = None;
                        self.model.mark_dirty();
                    }
                    return;
                }
            }
            return;
        }
        if self.model.settings.bg_upload.is_some() {
            self.click_bg_upload(x, y, double);
            return;
        }
        if self.model.settings.bg_library.is_some() {
            self.click_bg_library(x, y, double);
            return;
        }
        let g = settings_draw::geom(self.model, self.layout);
        for (rect, i) in g.sections.iter().chain(g.top_chips.iter()) {
            if inside(*rect, x, y) {
                settings::select_section(self.model, *i);
                return;
            }
        }
        for (vi, (rect, chips)) in g.rows.iter().enumerate() {
            let index = g.row_start + vi;
            if !inside(*rect, x, y) {
                continue;
            }
            // Appearance › 背景预览: press & hold on the row or a chip enters
            // the backdrop-only preview; mouse Up (or Esc/s/Enter) exits.
            if self.model.settings.section == 0 && index == 15 {
                let mut slot = self.model.settings.preview_slot.min(1);
                for (chip, ci) in chips {
                    if inside(*chip, x, y) {
                        slot = (*ci).min(1);
                    }
                }
                self.model.settings.row = index;
                self.model.settings.preview_slot = slot;
                settings::preview_enter(self.model, slot, true, self.now);
                return;
            }
            // Slider rows: clicking anywhere on the track jumps to that value
            // and starts a drag (preview only; release commits the write).
            let section = self.model.settings.section;
            let is_slider = settings::rows(self.model, section)
                .get(index)
                .map(|def| def.kind == settings::RowKind::Slider)
                .unwrap_or(false);
            if is_slider {
                let track = g
                    .slider_tracks
                    .iter()
                    .find(|(row_index, _)| *row_index == index)
                    .map(|(_, track)| *track);
                if let Some(track) = track {
                    if inside(track, x, y) {
                        self.model.settings.row = index;
                        self.model.dragging_slider = Some((section, index));
                        self.model.drag_slider_changed = false;
                        let ratio = track_ratio(track, x);
                        if settings::slider_set_ratio(self.model, section, index, ratio) {
                            self.model.drag_slider_changed = true;
                        }
                        self.model.mark_dirty();
                        return;
                    }
                }
            }
            for (chip, ci) in chips {
                if inside(*chip, x, y) {
                    let cmd = settings::select_chip(self.model, self.model.settings.section, index, *ci);
                    self.apply_settings(cmd);
                    return;
                }
            }
            // Click on the row label selects it; action rows (e.g. 正常背景图 /
            // 舞台背景图) open at once like a button.
            self.model.settings.row = index;
            let is_action = settings::rows(self.model, self.model.settings.section)
                .get(index)
                .map(|def| def.kind == settings::RowKind::Action)
                .unwrap_or(false);
            if is_action {
                let cmd = settings::activate(self.model);
                self.apply_settings(cmd);
                return;
            }
            self.model.mark_dirty();
            return;
        }
        if let Some(tray) = settings_draw::preview_tray(self.model, self.layout) {
            if inside(tray, x, y) {
                let cmd = settings::cycle_spectrum_style(self.model, 1);
                self.apply_settings(cmd);
            }
        }
    }
}

// ---- online UI interactions (UI-2) -----------------------------------------

impl<'a> Ui<'a> {
    /// Stage R: re-fetch online lyrics + cover for the current remote track.
    fn online_refresh_current_media(&mut self) {
        let lang = self.model.lang;
        let Some(id) = self.model.online.current_remote else {
            self.toast(NoticeKind::Info, tr(lang, "当前不是在线曲目", "Not an online track"));
            return;
        };
        let url = self.model.online.known_tracks.get(&id).and_then(|t| t.cover_url.clone());
        self.model.online_request_lyrics(id, true);
        self.model.online_request_cover(id, url, true);
        self.model.mark_dirty();
        self.toast(NoticeKind::Info, tr(lang, "正在刷新在线歌词与封面", "Refreshing online lyrics & cover"));
    }

    /// R / r refresh or retry for the active online home tab.
    fn online_refresh_active_tab(&mut self, now: Instant) {
        match self.model.online.home.tab {
            online::ONLINE_TAB_RECOMMENDED => {
                self.model.online_refresh_recommended(now);
            }
            online::ONLINE_TAB_DAILY | online::ONLINE_TAB_RADIO => {
                if self.model.online.logged_in() {
                    let kind = if self.model.online.home.tab == online::ONLINE_TAB_DAILY {
                        DetailKind::Daily
                    } else {
                        DetailKind::Radio
                    };
                    self.open_online_detail(kind);
                }
            }
            _ => {
                if self.model.online.logged_in() {
                    self.model.online_refresh_home(false, now);
                }
            }
        }
    }

    fn online_base_key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let now = self.now;
        match key.code {
            KeyCode::Char('r') if !ctrl => {
                let has_error = self.model.online.home.error.is_some()
                    || self.model.online.home.rec_error.is_some()
                    || self.model.online.status_error.is_some();
                if !has_error {
                    return false;
                }
                self.model.online.status_loading = false;
                self.model.online_refresh_status();
                self.online_refresh_active_tab(now);
                self.model.mark_dirty();
                true
            }
            KeyCode::Char('R') => {
                self.model.online.status_loading = false;
                self.model.online_refresh_status();
                self.online_refresh_active_tab(now);
                self.model.mark_dirty();
                true
            }
            _ => false,
        }
    }

    fn online_select_tab(&mut self, tab: usize) {
        let now = self.now;
        match tab {
            ONLINE_TAB_ALBUMS | ONLINE_TAB_ARTISTS => {
                let scope = if tab == ONLINE_TAB_ALBUMS { 1 } else { 2 };
                self.open_online_search_scope(scope);
            }
            ONLINE_TAB_MINE => {
                self.model.online_home_show_mine(now);
            }
            online::ONLINE_TAB_RECOMMENDED => {
                self.model.online_home_show_recommended(now);
            }
            online::ONLINE_TAB_DAILY | online::ONLINE_TAB_RADIO => {
                self.online_open_login_section(tab, false);
            }
            _ => {}
        }
    }

    fn online_card_click(&mut self, index: usize) {
        let now = self.now;
        match index {
            0 => self.online_open_login_section(online::ONLINE_TAB_DAILY, true),
            1 => self.online_open_login_section(online::ONLINE_TAB_RADIO, true),
            2 => self.model.online_home_show_mine(now),
            _ => {}
        }
    }

    // ---- online search page ---------------------------------------------

    fn online_visible_rows(&self) -> usize {
        (super::draw::online::detail_list_rect(self.layout).height / 2).max(1) as usize
    }

    fn online_search_visible_rows(&self) -> usize {
        let area = overlay_draw::search_content_rect(self.layout);
        (area.height / 2).max(1) as usize
    }

    fn online_search_move(&mut self, delta: i32) {
        let len = self.model.online.search.len();
        if len == 0 {
            return;
        }
        let next = (self.model.online.search.sel as i64 + delta as i64).clamp(0, len as i64 - 1) as usize;
        let visible = self.online_search_visible_rows();
        let s = &mut self.model.online.search;
        s.sel = next;
        if s.sel < s.view_offset {
            s.view_offset = s.sel;
        }
        if s.sel >= s.view_offset + visible {
            s.view_offset = s.sel + 1 - visible;
        }
        let at_end = self.model.online.search.sel + 1 >= self.model.online.search.len();
        if at_end {
            self.model.online_search_load_more();
        }
        self.model.mark_dirty();
    }

    fn online_set_search_focus(&mut self, list: bool) {
        if let Some(Overlay::Search { list: slot, .. }) = self.model.overlays.top_mut() {
            *slot = list;
        }
        self.model.mark_dirty();
    }

    fn online_toggle_search_source(&mut self) {
        self.toggle_search_source();
    }

    /// Search page Tab: switch between the local and online sources while
    /// carrying the query over (both directions share this helper).
    fn toggle_search_source(&mut self) {
        if self.model.source == Source::Local {
            let local_query = self.model.query.clone();
            self.model.toggle_source();
            self.model.online_bootstrap(self.now);
            let should_submit = {
                let s = &mut self.model.online.search;
                if s.query.trim().is_empty() && !local_query.trim().is_empty() {
                    s.query = local_query;
                }
                !s.query.trim().is_empty()
                    && (!s.submitted_once || s.submitted != s.query.trim())
                    && !s.loading
            };
            if should_submit {
                self.model.online_search_submit(self.now);
            }
        } else {
            self.model.toggle_source();
            let online_query = self.model.online.search.query.clone();
            // Local scope 0 = 全部; reset the view so the chip matches the rows.
            self.model.view = BrowseView::All;
            self.model.drill.clear();
            self.model.sel = 0;
            self.model.offset = 0;
            if self.model.query.trim().is_empty() && !online_query.trim().is_empty() {
                self.model.set_query(online_query);
            } else {
                self.model.rebuild_rows();
            }
        }
        let scope = if self.model.source == Source::Online {
            online::scope_for_search_kind(self.model.online.search.kind)
        } else {
            0
        };
        if let Some(Overlay::Search { scope: slot, list, .. }) = self.model.overlays.top_mut() {
            *slot = scope;
            *list = false;
        }
        self.model.mark_dirty();
    }

    fn online_search_scope_cycle(&mut self, dir: i32) {
        let now = self.now;
        let cur = online::scope_for_search_kind(self.model.online.search.kind) as i32;
        let next = (cur + dir).rem_euclid(4) as usize;
        let kind = online::search_kind_for_scope(next);
        self.model.online_search_set_kind(kind, now);
        if let Some(Overlay::Search { scope: slot, list, .. }) = self.model.overlays.top_mut() {
            *slot = next;
            *list = false;
        }
        self.model.mark_dirty();
    }

    fn online_search_enter(&mut self) {
        let now = self.now;
        let lang = self.model.lang;
        let Some(kind) = Some(self.model.online.search.kind) else { return };
        let s = &self.model.online.search;
        if s.is_empty() {
            if let Some(err) = &s.error {
                let err = err.clone();
                if err.needs_login {
                    self.open_login_modal();
                } else if err.not_enabled {
                    settings::select_section(self.model, 3);
                    self.model.online_ensure_status();
                    self.open_layer(Overlay::Settings);
                } else if err.retryable {
                    self.model.online_search_submit(now);
                }
            }
            return;
        }
        let sel = s.sel.min(s.len().saturating_sub(1));
        match kind {
            crate::daemon::OnlineSearchKind::Song => {
                let tracks = self.model.online.search.songs.clone();
                self.model.online_play_tracks(crate::daemon::OnlineQueueAction::Replace, tracks, Some(sel), now);
            }
            crate::daemon::OnlineSearchKind::Album => {
                let album = self.model.online.search.albums.get(sel).cloned();
                if let Some(album) = album {
                    self.open_online_detail(DetailKind::Album { id: album.id });
                }
            }
            crate::daemon::OnlineSearchKind::Artist => {
                let artist = self.model.online.search.artists.get(sel).cloned();
                if let Some(artist) = artist {
                    self.open_online_detail(DetailKind::Artist { id: artist.id });
                }
            }
            crate::daemon::OnlineSearchKind::Playlist => {
                let pl = self.model.online.search.playlists.get(sel).cloned();
                if let Some(pl) = pl {
                    self.open_online_detail(DetailKind::Playlist { id: pl.id });
                }
            }
        }
        let _ = lang;
    }

    fn online_search_info(&mut self) {
        let lang = self.model.lang;
        let now = self.now;
        let s = &self.model.online.search;
        let sel = s.sel.min(s.len().saturating_sub(1));
        match s.kind {
            crate::daemon::OnlineSearchKind::Song => {
                let track = s.songs.get(sel).cloned();
                let Some(track) = track else { return };
                if let Some(album) = track.album.clone().filter(|a| a.id > 0) {
                    self.open_online_detail(DetailKind::Album { id: album.id });
                } else if let Some(artist) = track.artists.iter().find(|a| a.id > 0).cloned() {
                    self.open_online_detail(DetailKind::Artist { id: artist.id });
                } else {
                    self.toast(NoticeKind::Info, tr(lang, "这首歌没有更多详情", "No further details for this track"));
                }
            }
            _ => {
                let _ = now;
                self.online_search_enter();
            }
        }
    }

    fn online_search_queue_selected(&mut self, next: bool) {
        let lang = self.model.lang;
        let now = self.now;
        let s = &self.model.online.search;
        if s.kind != crate::daemon::OnlineSearchKind::Song {
            self.toast(NoticeKind::Info, tr(lang, "结果不是歌曲 · 先进入详情再入队", "Not a song · open its detail to queue"));
            return;
        }
        let sel = s.sel.min(s.len().saturating_sub(1));
        if let Some(track) = s.songs.get(sel).cloned() {
            self.model.online_queue_track(&track, next, now);
        }
    }

    fn online_search_key(&mut self, key: KeyEvent, list: bool) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let now = self.now;
        if !list {
            match key.code {
                KeyCode::Enter => {
                    self.model.online_search_submit(now);
                    self.online_set_search_focus(true);
                }
                KeyCode::Down => self.online_set_search_focus(true),
                KeyCode::Up => self.online_set_search_focus(true),
                // Tab = source switch; Ctrl+B / ←/→ cycle the search scope.
                KeyCode::Tab | KeyCode::BackTab => self.online_toggle_search_source(),
                KeyCode::Char('b') | KeyCode::Char('B') if ctrl => self.online_search_scope_cycle(1),
                KeyCode::Left => self.online_search_scope_cycle(-1),
                KeyCode::Right => self.online_search_scope_cycle(1),
                KeyCode::Backspace => {
                    self.model.online.search.query.pop();
                    self.model.mark_dirty();
                }
                KeyCode::Char('u') if ctrl => {
                    let kind = self.model.online.search.kind;
                    self.model.online_search_clear();
                    self.model.online.search.kind = kind;
                    self.model.mark_dirty();
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.model.online.search.query.push(c);
                    self.model.mark_dirty();
                }
                _ => return false,
            }
            true
        } else {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => self.online_search_move(1),
                KeyCode::Char('k') | KeyCode::Up => self.online_search_move(-1),
                KeyCode::PageDown => self.online_search_move(8),
                KeyCode::PageUp => self.online_search_move(-8),
                KeyCode::Char('g') | KeyCode::Home => {
                    self.model.online.search.sel = 0;
                    self.model.online.search.view_offset = 0;
                    self.model.mark_dirty();
                }
                KeyCode::Char('G') | KeyCode::End => {
                    let len = self.model.online.search.len();
                    self.model.online.search.sel = len.saturating_sub(1);
                    let visible = self.online_search_visible_rows();
                    self.model.online.search.view_offset = len.saturating_sub(visible);
                    self.model.online_search_load_more();
                    self.model.mark_dirty();
                }
                KeyCode::Enter => self.online_search_enter(),
                KeyCode::Char('e') if !ctrl => self.online_search_queue_selected(true),
                KeyCode::Char('a') if !ctrl => self.online_search_queue_selected(false),
                KeyCode::Char('i') if !ctrl => self.online_search_info(),
                KeyCode::Char('L') => self.model.online_search_load_more(),
                KeyCode::Char('r') if !ctrl => {
                    if self.model.online.search.submitted_once || !self.model.online.search.query.trim().is_empty() {
                        self.model.online_search_submit(now);
                    }
                }
                KeyCode::Char('/') => self.online_set_search_focus(false),
                KeyCode::Char('d') if !ctrl => self.online_search_move(8),
                KeyCode::Char('u') if !ctrl => self.online_search_move(-8),
                KeyCode::Tab | KeyCode::BackTab => self.online_toggle_search_source(),
                KeyCode::Char('b') | KeyCode::Char('B') if ctrl => self.online_search_scope_cycle(1),
                KeyCode::Left => self.online_search_scope_cycle(-1),
                KeyCode::Right => self.online_search_scope_cycle(1),
                _ => return false,
            }
            true
        }
    }

    fn click_online_search(&mut self, x: u16, y: u16, double: bool) {
        let now = self.now;
        for (rect, source) in overlay_draw::online_search_source_rects(self.model, self.layout) {
            if inside(rect, x, y) {
                let want_online = source == Source::Online;
                if (self.model.source == Source::Online) != want_online {
                    self.online_toggle_search_source();
                }
                return;
            }
        }
        for (rect, scope) in overlay_draw::online_search_scope_rects(self.model, self.layout) {
            if inside(rect, x, y) {
                let kind = online::search_kind_for_scope(scope);
                self.model.online_search_set_kind(kind, now);
                if let Some(Overlay::Search { scope: slot, list, .. }) = self.model.overlays.top_mut() {
                    *slot = scope;
                    *list = false;
                }
                self.model.mark_dirty();
                return;
            }
        }
        let area = overlay_draw::search_content_rect(self.layout);
        if inside(area, x, y) {
            let row = ((y - area.y) / 2) as usize;
            let index = self.model.online.search.view_offset + row;
            if index < self.model.online.search.len() {
                self.model.online.search.sel = index;
                self.online_set_search_focus(true);
                if double {
                    self.online_search_enter();
                } else {
                    self.model.mark_dirty();
                }
            } else if self.model.online.search.has_more {
                self.model.online_search_load_more();
            }
        }
    }

    // ---- detail page -----------------------------------------------------

    fn online_detail_move(&mut self, delta: i32) {
        let Some(detail) = self.model.online.detail.as_ref() else { return };
        let len = detail.rows_len();
        if len == 0 {
            return;
        }
        let next = (detail.sel as i64 + delta as i64).clamp(0, len as i64 - 1) as usize;
        let visible = self.online_visible_rows();
        let d = self.model.online.detail.as_mut().expect("detail");
        d.sel = next;
        if d.sel < d.view_offset {
            d.view_offset = d.sel;
        }
        if d.sel >= d.view_offset + visible {
            d.view_offset = d.sel + 1 - visible;
        }
        let d = self.model.online.detail.as_ref().expect("detail");
        let at_end = d.sel + 1 >= d.rows_len();
        if at_end {
            self.model.online_detail_load_more();
        }
        self.model.mark_dirty();
    }

    fn online_detail_set_sel(&mut self, index: usize) {
        let visible = self.online_visible_rows();
        let Some(detail) = self.model.online.detail.as_mut() else { return };
        let len = detail.rows_len();
        detail.sel = index.min(len.saturating_sub(1));
        if detail.sel < detail.view_offset {
            detail.view_offset = detail.sel;
        }
        if detail.sel >= detail.view_offset + visible {
            detail.view_offset = detail.sel + 1 - visible;
        }
        self.model.mark_dirty();
    }

    fn online_detail_enter(&mut self) {
        let now = self.now;
        if self.model.online.detail.as_ref().map(|d| d.loading).unwrap_or(true) {
            return;
        }
        let err = self.model.online.detail.as_ref().and_then(|d| if d.rows_len() == 0 { d.error.clone() } else { None });
        if let Some(err) = err {
            if err.needs_login {
                self.open_login_modal();
            } else if err.retryable || err.not_enabled {
                if err.not_enabled {
                    settings::select_section(self.model, 3);
                    self.open_layer(Overlay::Settings);
                } else {
                    self.model.online_detail_reload(now);
                }
            }
            return;
        }
        let Some(detail) = self.model.online.detail.as_ref() else { return };
        if detail.on_albums_page() {
            if let Some(album) = detail.selected_album().cloned() {
                self.open_online_detail(DetailKind::Album { id: album.id });
            }
            return;
        }
        let sel = detail.sel;
        let tracks = detail.tracks.clone();
        if tracks.is_empty() {
            return;
        }
        self.model.online_play_tracks(crate::daemon::OnlineQueueAction::Replace, tracks, Some(sel), now);
    }

    fn online_detail_play_all(&mut self) {
        let now = self.now;
        let lang = self.model.lang;
        let Some(detail) = self.model.online.detail.as_ref() else { return };
        let tracks = detail.tracks.clone();
        if tracks.is_empty() {
            self.toast(NoticeKind::Info, tr(lang, "没有可播放的曲目", "Nothing to play"));
            return;
        }
        self.model.online_play_tracks(crate::daemon::OnlineQueueAction::Replace, tracks, Some(0), now);
    }

    fn online_detail_queue_all(&mut self) {
        let now = self.now;
        let Some(detail) = self.model.online.detail.as_ref() else { return };
        let tracks = detail.tracks.clone();
        if tracks.is_empty() {
            return;
        }
        self.model.online_play_tracks(crate::daemon::OnlineQueueAction::Append, tracks, None, now);
    }

    fn online_detail_queue_selected(&mut self, next: bool) {
        let now = self.now;
        let Some(detail) = self.model.online.detail.as_ref() else { return };
        let Some(track) = detail.selected_track().cloned() else { return };
        self.model.online_queue_track(&track, next, now);
    }

    fn online_detail_download_all(&mut self) {
        let lang = self.model.lang;
        if let Some(action) = self.model.online_detail_download_all_action() {
            self.open_confirm(action);
        } else {
            self.toast(NoticeKind::Info, tr(lang, "没有可下载的曲目", "Nothing to download"));
        }
    }

    fn online_detail_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let now = self.now;
        let is_artist = self.model.online.detail.as_ref().map(|d| d.kind.is_artist()).unwrap_or(false);
        let rows = self.model.online.detail.as_ref().map(|d| d.rows_len()).unwrap_or(0);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.online_detail_move(1),
            KeyCode::Char('k') | KeyCode::Up => self.online_detail_move(-1),
            KeyCode::PageDown | KeyCode::Char('d') if !ctrl => self.online_detail_move(self.online_visible_rows() as i32),
            KeyCode::PageUp | KeyCode::Char('u') if !ctrl => self.online_detail_move(-(self.online_visible_rows() as i32)),
            KeyCode::Char('g') | KeyCode::Home => self.online_detail_set_sel(0),
            KeyCode::Char('G') | KeyCode::End => self.online_detail_set_sel(rows.saturating_sub(1)),
            KeyCode::Enter => self.online_detail_enter(),
            KeyCode::Char('i') if !ctrl => self.online_detail_enter(),
            KeyCode::Char('P') => self.online_detail_play_all(),
            KeyCode::Char('A') => self.online_detail_queue_all(),
            KeyCode::Char('e') if !ctrl => self.online_detail_queue_selected(true),
            KeyCode::Char('a') if !ctrl => self.online_detail_queue_selected(false),
            KeyCode::Char('D') => self.online_detail_download_all(),
            KeyCode::Char('L') => self.model.online_detail_load_more(),
            KeyCode::Tab if is_artist => self.model.online_detail_toggle_sub_page(),
            KeyCode::Char('r') if !ctrl => {
                if self.model.online.detail.as_ref().map(|d| d.error.is_some()).unwrap_or(false) {
                    self.model.online_detail_reload(now);
                }
            }
            KeyCode::Char('R') => self.model.online_detail_reload(now),
            _ => {}
        }
    }

    fn click_online_detail(&mut self, x: u16, y: u16, double: bool) {
        for (rect, action) in super::draw::online::detail_action_rects(self.model, self.layout) {
            if !inside(rect, x, y) {
                continue;
            }
            match action {
                super::draw::online::DetailAction::PlayAll => self.online_detail_play_all(),
                super::draw::online::DetailAction::QueueAll => self.online_detail_queue_all(),
                super::draw::online::DetailAction::DownloadAll => self.online_detail_download_all(),
                super::draw::online::DetailAction::ToggleAlbums => self.model.online_detail_toggle_sub_page(),
            }
            return;
        }
        let area = super::draw::online::detail_list_rect(self.layout);
        if inside(area, x, y) {
            let row = ((y - area.y) / 2) as usize;
            let Some(detail) = self.model.online.detail.as_mut() else { return };
            let index = detail.view_offset + row;
            if index < detail.rows_len() {
                detail.sel = index;
                self.model.mark_dirty();
                if double {
                    self.online_detail_enter();
                }
            }
        }
    }

    fn click_online_error(&mut self, modal: &super::online::OnlineErrorModal, x: u16, y: u16) {
        let top = Overlay::OnlineError(modal.clone());
        let rect = overlay_draw::modal_rect(self.model, self.layout, &top);
        for (rect, chip) in overlay_draw::online_error_chip_rects(self.model, rect, modal) {
            if inside(rect, x, y) {
                match chip {
                    overlay_draw::ErrorChip::Retry => self.online_error_retry(modal.clone()),
                    overlay_draw::ErrorChip::Next => self.online_error_next(),
                    overlay_draw::ErrorChip::Close => {
                        self.model.close_overlay(self.now);
                    }
                }
                return;
            }
        }
    }

    /// Queue sheet `i`: open the selected remote entry's album / artist detail
    /// (or fall back to an online search for its title).
    fn queue_open_remote_detail(&mut self) {
        let lang = self.model.lang;
        let Some(entry) = self.model.queue.items.get(self.model.queue_sel).cloned() else { return };
        let Some(tid) = online::remote_song_id(&entry.track.path) else {
            self.toast(NoticeKind::Info, tr(lang, "本地曲目：在首页按 Enter 下钻", "Local track: open its album from home"));
            return;
        };
        if let Some(track) = self.model.online.known_tracks.get(&tid).cloned() {
            if let Some(album) = track.album.clone().filter(|a| a.id > 0) {
                self.open_online_detail(DetailKind::Album { id: album.id });
                return;
            }
            if let Some(artist) = track.artists.iter().find(|a| a.id > 0).cloned() {
                self.open_online_detail(DetailKind::Artist { id: artist.id });
                return;
            }
        }
        // Fallback: anonymous online search for the title.
        self.model.source = Source::Online;
        self.model.online_ensure_status();
        let gen = self.model.online.new_generation();
        {
            let s = &mut self.model.online.search;
            s.generation = gen;
            s.query = entry.track.title.clone();
            s.submitted = entry.track.title.clone();
            s.submitted_once = true;
            s.loading = true;
            s.error = None;
            s.kind = crate::daemon::OnlineSearchKind::Song;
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
        self.model.online.enqueue(OnlineOp::Search {
            query: entry.track.title.clone(),
            kind: crate::daemon::OnlineSearchKind::Song,
            offset: 0,
            generation: gen,
        });
        self.open_layer(Overlay::Search { scope: 0, list: true });
    }

    // ---- downloads & cache sheet ----------------------------------------

    fn online_downloads_move(&mut self, delta: i32) {
        let len = self.model.online.downloads.len();
        if len == 0 {
            return;
        }
        let next = (self.model.online.downloads_sel as i64 + delta as i64).clamp(0, len as i64 - 1) as usize;
        self.model.online.downloads_sel = next;
        self.model.mark_dirty();
    }

    fn downloads_sheet_key(&mut self, key: KeyEvent, _sel: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let lang = self.model.lang;
        let now = self.now;
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.online_downloads_move(1);
                true
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.online_downloads_move(-1);
                true
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.model.online.downloads_sel = 0;
                self.model.mark_dirty();
                true
            }
            KeyCode::Char('G') | KeyCode::End => {
                let len = self.model.online.downloads.len();
                self.model.online.downloads_sel = len.saturating_sub(1);
                self.model.mark_dirty();
                true
            }
            KeyCode::Char('r') if !ctrl => {
                self.model.online_retry_failed_downloads(now);
                true
            }
            KeyCode::Char('c') if !ctrl => {
                self.open_confirm(ConfirmAction::CleanCache);
                true
            }
            KeyCode::Char('C') => {
                self.open_confirm(ConfirmAction::CleanDownloads);
                true
            }
            KeyCode::Char('o') if !ctrl => {
                let dir = if self.model.online.cache_directory.is_empty() {
                    let d = self.model.cfg.providers.netease.cache.directory.clone();
                    if d.is_empty() { "~/Music/ymp/cache".to_string() } else { d }
                } else {
                    self.model.online.cache_directory.clone()
                };
                self.toast(NoticeKind::Info, &format!("{}: {dir}", tr(lang, "缓存目录", "Cache folder")));
                true
            }
            KeyCode::Char('O') => {
                let dir = if self.model.online.download_directory.is_empty() {
                    let d = self.model.cfg.providers.netease.download.directory.clone();
                    if d.is_empty() { "~/Music/ymp/downloads".to_string() } else { d }
                } else {
                    self.model.online.download_directory.clone()
                };
                self.toast(NoticeKind::Info, &format!("{}: {dir}", tr(lang, "下载目录", "Downloads folder")));
                true
            }
            KeyCode::Enter => {
                let sel = self.model.online.downloads_sel;
                let phase = self.model.online.downloads.get(sel).map(|d| d.phase.clone());
                match phase {
                    Some(DownloadPhase::Failed { retryable: true, .. }) => {
                        self.model.online_retry_download_item(sel, now);
                    }
                    Some(DownloadPhase::Failed { needs_login: true, .. }) => self.open_login_modal(),
                    Some(DownloadPhase::Done { path, .. }) => {
                        self.toast(NoticeKind::Info, &path);
                    }
                    _ => {}
                }
                true
            }
            _ => false,
        }
    }
}


/// Normalise a user-supplied path: trim, strip paired quotes/backticks and decode `file://` URLs.
pub(super) fn normalize_background_input(raw: &str) -> String {
    fn strip(mut text: &str) -> &str {
        text = text.trim();
        loop {
            let mut chars = text.chars();
            let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else { break };
            let paired = matches!((first, last), ('"', '"') | ('\'', '\'') | ('\u{201c}', '\u{201d}') | ('\u{2018}', '\u{2019}') | ('\u{300c}', '\u{300d}'));
            if !paired { break; }
            let start = first.len_utf8();
            let end = text.len().saturating_sub(last.len_utf8());
            if start > end { break; }
            text = text[start..end].trim();
        }
        text
    }
    let unquoted = strip(raw);
    let decoded = if let Some(rest) = unquoted.strip_prefix("file://") {
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        let mut out = String::new();
        let bytes = path.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let (Some(hi), Some(lo)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16)) {
                    out.push((hi * 16 + lo) as u8 as char);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i] as char);
            i += 1;
        }
        out
    } else {
        unquoted.to_string()
    };
    strip(&decoded).trim().to_string()
}

/// Pick between two owned strings (app-local convenience).
fn tr_owned_dl(lang: Lang, cn: &str, en: &str) -> String {
    match lang {
        Lang::Cn => cn.to_string(),
        Lang::En => en.to_string(),
    }
}

fn paste_single_line(text: &str) -> String {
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

fn search_visible_rows(model: &Model, layout: &Layout) -> u16 {
    let _ = model;
    overlay_draw::search_content_rect(layout).height
}

fn help_keymap_scroll_max(model: &Model, layout: &Layout) -> usize {
    let _ = layout;
    // Section 6 rows: groups + entries + blank lines, drawn in settings content.
    let groups = super::help::build(model);
    let mut count = 0usize;
    for group in &groups {
        count += 1;
        count += group.entries.iter().filter(|e| e.bound).count();
        count += 1;
    }
    count.saturating_sub(12)
}

/// Terminal image layer target for the mini upload picker's Kitty preview.
///
/// Only the in-settings upload picker (top layer, no naming/delete modal open,
/// no backdrop-only preview) with an image selected and a preview image
/// rectangle on a Kitty backend asks for a preview; every other state returns
/// None so any previously placed image is deleted by the next sync.
pub(crate) fn picker_preview_want(
    model: &Model,
    layout: &Layout,
    kitty: bool,
) -> Option<PickerPreviewWant> {
    if !kitty || model.bg_preview.active {
        return None;
    }
    if !matches!(model.overlays.top(), Some(Overlay::Settings)) {
        return None;
    }
    if model.settings.bg_name.is_some() || model.settings.bg_delete.is_some() {
        return None;
    }
    let state = model.settings.bg_upload.as_ref()?;
    if !state.selected_is_image() {
        return None;
    }
    let source = state
        .preview
        .as_ref()
        .filter(|info| info.kind == EntryKind::Image)
        .map(|info| info.path.clone())
        .or_else(|| state.selected().map(|entry| entry.path.clone()))?;
    let rect = settings_draw::upload_panel_rect(layout);
    let geom = file_picker::mini_geometry(rect, state, model.lang);
    let image_rect = file_picker::preview_image_rect(&geom)?;
    Some(PickerPreviewWant {
        source,
        rect: image_rect,
    })
}

/// Terminal image layer target for the transport bar's mini cover.
///
/// The real cover is only wanted while the transport bar is actually visible
/// (home and right sheets; hidden by full pages, modals and the backdrop-only
/// preview). Missing artwork leaves the placeholder painted by the footer.
pub(crate) fn mini_cover_want(model: &Model, layout: &Layout) -> MiniCoverWant {
    let rect = if model.bg_preview.active || !model.transport_visible() {
        None
    } else {
        let cover = layout.transport_cover;
        if cover.width > 0 && cover.height > 0 {
            Some(cover)
        } else {
            None
        }
    };
    MiniCoverWant {
        source: model.cover_ref(),
        rect,
    }
}

/// Terminal image layer target for the home cover wall's crisp Kitty artwork.
///
/// Wanted only while the home wall is actually visible: no backdrop-only
/// preview, no full page (Stage / Settings / detail pages) and no modal. When
/// the top layer is a right sheet, tiles hidden underneath the sheet are
/// dropped so the z=0 art never paints over sheet text; tiles left of the
/// sheet stay.
pub(crate) fn home_art_want(model: &Model, layout: &Layout) -> Option<HomeArtWant> {
    if layout.size == SizeClass::TooSmall
        || model.bg_preview.active
        || model.overlays.has_full_page()
        || model.overlays.has_modal()
    {
        return None;
    }
    let mut tiles = list_draw::home_art_tiles(model, layout);
    if !model.overlays.is_empty() {
        let sheet = queue_draw::sheet_rect(model, layout);
        tiles.retain(|tile| {
            let overlap = tile.rect.intersection(sheet);
            overlap.width == 0 || overlap.height == 0
        });
    }
    if tiles.is_empty() {
        None
    } else {
        Some(HomeArtWant { tiles })
    }
}

impl App {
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
        if self.model.online_wants_fast_tick() {
            wait = wait.min(Duration::from_millis(40));
        }
        if self.model.bg_preview.active {
            if let Some(until) = self.model.bg_preview.hint_until {
                wait = wait.min(until.saturating_duration_since(now) + Duration::from_millis(1));
            }
        }
        let budget = self.frame_budget();
        let since = now.saturating_duration_since(self.last_frame);
        if since < budget {
            wait = wait.min(budget - since);
        }
        wait.max(Duration::from_millis(1))
    }

    fn frame_budget(&self) -> Duration {
        let fps = match self.model.cfg.ui.effective_animations() {
            crate::config::AnimationMode::Lite => 12.min(self.model.cfg.ui.max_fps.max(1)),
            _ => self.model.cfg.ui.max_fps.max(1),
        } as u64;
        Duration::from_millis(1000 / fps.max(1))
    }

    fn needs_redraw(&self, now: Instant) -> bool {
        if self.model.anim.is_active(now) {
            return true;
        }
        if self.model.anim.enabled && !self.model.spectrum.is_quiet() {
            return true;
        }
        if matches!(self.cover.state(), CoverState::Loading { .. }) {
            return true;
        }
        self.model.is_playing() && now.saturating_duration_since(self.last_frame) >= Duration::from_millis(PROGRESS_TICK_MS)
    }

    fn layer_opts(&self) -> LayoutOpts {
        LayoutOpts {
            stage_base: self.model.stage_is_base(),
            stage_show_cover: self.model.stage_cover && self.model.cfg.graphics.cover,
            stage_show_spectrum: self.model.show_spectrum,
        }
    }

    fn cover_want(&self, _now: Instant) -> CoverWant {
        let hidden = self.model.bg_preview.active || (self.cover.needs_overlay_hiding() && {
            match self.model.overlays.top() {
                Some(Overlay::Stage) => false,
                Some(Overlay::Queue) | Some(Overlay::Menu { .. }) | Some(Overlay::Downloads { .. }) | Some(Overlay::LyricsOptions { .. }) | Some(Overlay::SpectrumOptions { .. }) | Some(Overlay::PlaylistOpen { .. }) => {
                    if let Some(cover) = self.layout.cover {
                        queue_draw::sheet_rect(&self.model, &self.layout).x < cover.x + cover.width
                    } else {
                        false
                    }
                }
                Some(_) => self.model.overlays.has_modal() || self.model.overlays.items().iter().any(|o| o.kind() == OverlayKind::FullPage),
                None => false,
            }
        });
        CoverWant { source: self.model.cover_ref(), rect: self.layout.cover, hidden }
    }

    fn frame(&mut self, now: Instant) -> io::Result<()> {
        let size = self.terminal.size()?;
        let opts = self.layer_opts();
        let layout = Layout::compute(size.width, size.height, self.model.cfg.graphics.spectrum_rows, opts);
        self.layout = layout;
        if self.model.stage_is_base() {
            // Fetch the liked-song snapshot once per signed-in online session
            // (deduplicated inside; never blocks the frame).
            self.model.online_ensure_liked_state();
        }
        if self.model.anim.enabled {
            let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
            self.model.visual_phase = (self.model.visual_phase + dt * 1.6) % 1000.0;
        }
        self.last_tick = now;

        // Dual background slots (normal / stage): resolve once per plan
        // change; explicit imported theme background images win, otherwise
        // the active W5 preset is rendered into backgrounds/.kitty.
        let bg_spec = if matches!(self.cover.graphics.proto, Protocol::Kitty) {
            let backgrounds = self.paths.backgrounds_dir();
            let plan = backdrop::plan_for_in(
                &self.model,
                size.width,
                size.height,
                self.cover.graphics.cell_w,
                self.cover.graphics.cell_h,
                &backgrounds,
            );
            let (spec, bg_warning, _) = self.backdrop.resolve(
                &self.paths.background_cache_dir(),
                self.model.palette.tokens(),
                &plan,
                self.model.background.as_ref(),
                self.model.lang,
            );
            if let Some(warning) = bg_warning {
                self.model.push_toast(NoticeKind::Warning, &warning, now);
            }
            spec
        } else {
            None
        };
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
        if (self.model.dirty || state_changed || self.needs_redraw(now)) && since >= self.frame_budget() {
            let layout = self.layout.clone();
            {
                let App { model, cover, terminal, .. } = &mut *self;
                terminal.draw(|frame| draw::draw(frame, model, &layout, cover, now))?;
            }
            self.model.dirty = false;
            self.last_frame = now;
        }

        let want = self.cover_want(now);
        let sync = self.cover.sync(&mut self.out, &want, now)?;
        if let Some(error) = sync.error {
            self.model.push_toast(NoticeKind::Warning, error, now);
        }
        let bg_sync = self.background.sync(&mut self.out, bg_want.as_ref(), now)?;
        if let Some(notice) = bg_sync.notice {
            self.model.push_toast(NoticeKind::Warning, notice, now);
        }
        let picker_kitty = self.cover.graphics.proto == Protocol::Kitty;
        let picker_want = picker_preview_want(&self.model, &self.layout, picker_kitty);
        let picker_sync = self
            .picker_preview
            .sync(&mut self.out, picker_want.as_ref(), now)?;
        if let Some(error) = picker_sync.error {
            self.model.push_toast(NoticeKind::Warning, error, now);
        }
        let mini_want = mini_cover_want(&self.model, &self.layout);
        let mini_sync = self.mini_cover.sync(&mut self.out, &mini_want, now)?;
        if let Some(error) = mini_sync.error {
            self.model.push_toast(NoticeKind::Warning, error, now);
        }
        let home_want = home_art_want(&self.model, &self.layout);
        let _ = self.home_art.sync(&mut self.out, home_want.as_ref(), now)?;
        self.last_cover_state = Some(self.cover.state().clone());
        self.out.flush()?;
        Ok(())
    }

    /// Forward queued online ops to the worker thread and apply its results.
    /// Never blocks: a slow request simply stays pending until a later tick.
    fn pump_online(&mut self, now: Instant) {
        let jobs: Vec<super::online::OnlineRequest> = self.model.online.outbox.drain(..).collect();
        if !jobs.is_empty() {
            if let Some(worker) = self.online_worker.as_ref() {
                for job in jobs {
                    let sent = worker.submit(OnlineJob {
                        id: job.id,
                        command: job.op.command(),
                        timeout_secs: job.timeout_secs,
                    });
                    if !sent {
                        self.model.apply_online_result(
                            job.id,
                            Err(ClientError::Protocol("online worker stopped".to_string())),
                            now,
                        );
                    }
                }
            }
        }
        let mut results = Vec::new();
        if let Some(worker) = self.online_worker.as_ref() {
            while let Some(result) = worker.try_recv() {
                results.push(result);
            }
        }
        for result in results {
            self.model.apply_online_result(result.id, result.result, now);
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.model.bg_preview.active {
            if let Some(until) = self.model.bg_preview.hint_until {
                if now >= until && self.model.bg_preview.hint.is_some() {
                    self.model.bg_preview.hint = None;
                    self.model.bg_preview.hint_until = None;
                    self.model.mark_dirty();
                }
            }
        }
        if let Some(marker) = self.model.guide_marker.clone() {
            if !self.model.overlays.items().iter().any(|overlay| matches!(overlay, Overlay::Guide)) {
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
        self.model.online_tick(now);
        self.pump_online(now);
        // If the first home frame was covered by the install guide, surface the
        // one-shot non-Kitty backdrop hint once the home room is visible (M-7).
        if self.model.overlays.is_empty() {
            self.model.maybe_notify_bg_skip(false, now);
        }
    }

    fn dispatch_key(&mut self, key: KeyEvent, now: Instant) {
        let App { model, layout, cover, client, paths, depth, no_color, .. } = self;
        let layout: &Layout = layout;
        let mut ui = Ui::new(model, layout, cover, client, paths, *depth, *no_color, now);
        ui.on_key(key);
    }

    fn dispatch_mouse(&mut self, mouse: MouseEvent, now: Instant) {
        let App { model, layout, cover, client, paths, depth, no_color, .. } = self;
        let layout: &Layout = layout;
        let mut ui = Ui::new(model, layout, cover, client, paths, *depth, *no_color, now);
        ui.on_mouse(mouse);
    }

    fn dispatch_paste(&mut self, text: String, now: Instant) {
        let App { model, layout, cover, client, paths, depth, no_color, .. } = self;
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
                        // Cell pixel size is probed once at launch (caps never
                        // changes at runtime), so the picker preview engine's
                        // fixed cell size stays valid; forward to the layers
                        // that track it explicitly.
                        let (cell_w, cell_h) = (self.model.caps.cell_w, self.model.caps.cell_h);
                        self.cover.on_resize(cell_w, cell_h);
                        self.mini_cover.on_resize(cell_w, cell_h);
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
