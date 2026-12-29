//! Full-window pages (help, search, guide, file picker), centred modals
//! (palette, confirm, login, error, save queue) and toasts.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use super::{bold, clear_fill, fill, put_center, put_right, put_text, rule, text, Row};
use super::super::file_picker::PickerInput;
use super::super::help;
use super::super::layout::{Layout, SizeClass};
use super::super::model::{Model, Row as ModelRow};
use super::super::online::{self, LoginState, QrGrid, QrPhase};
use super::super::overlay::{ConfirmAction, Overlay};
use super::super::palette;
use super::super::strings::tr;
use crate::theme::TokenId;

// ---- geometry shared with the controller -----------------------------------

pub fn modal_rect(model: &Model, layout: &Layout, overlay: &Overlay) -> Rect {
    let size = layout.size;
    let lang = model.lang;
    match overlay {
        Overlay::Palette { .. } => {
            let w = size.palette_width(layout.cols);
            let h = (layout.rows.saturating_sub(4)).clamp(10, 24).min(layout.rows);
            layout.centered(w, h)
        }
        Overlay::Login(login) => login_modal_rect(login, layout),
        Overlay::OnlineError(modal) => {
            let w = size.dialog_width(layout.cols);
            let inner = w.saturating_sub(4) as usize;
            let mut lines = 0usize;
            if let Some(t) = &modal.track_line {
                lines += text::wrap(t, inner).len().max(1);
            }
            lines += text::wrap(&modal.reason, inner).len().max(1);
            lines += text::wrap(&modal.reminder, inner).len().max(1);
            layout.centered(w, (lines + 7).min(layout.rows as usize) as u16)
        }
        Overlay::PlaylistSave { .. } => {
            let w = size.dialog_width(layout.cols).min(64);
            layout.centered(w, 9)
        }
        Overlay::OpenDir { .. } => {
            let w = size.dialog_width(layout.cols).min(66);
            layout.centered(w, (layout.rows - 2).min(14))
        }
        Overlay::Error { message, .. } => {
            let w = size.dialog_width(layout.cols);
            let lines = text::wrap(message, w.saturating_sub(4) as usize).len() as u16;
            layout.centered(w, (lines + 7).min(layout.rows))
        }
        Overlay::Confirm(state) => {
            let w = size.dialog_width(layout.cols);
            let mut lines = 0u16;
            for line in &state.body {
                lines += text::wrap(line, w.saturating_sub(4) as usize).len().max(1) as u16;
            }
            layout.centered(w, (lines + 7).min(layout.rows))
        }
        Overlay::SessionEnded { message, .. } => {
            let w = size.dialog_width(layout.cols);
            let lines = text::wrap(message, w.saturating_sub(4) as usize).len() as u16;
            layout.centered(w, (lines + 7).min(layout.rows))
        }
        _ => layout.centered(size.dialog_width(layout.cols), 8),
    }
    .clamp_to(layout.full, lang)
}


// ---- login modal geometry (shared with the controller) ---------------------

/// Vertical chrome tiers of the login modal. Tiers shrink the title / rule /
/// footer rows only when the exact QR block needs the room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginChrome {
    /// Title, rule, tabs, blank row, chips row (content `y+5`, bottom 2).
    Full,
    /// Title, rule, tabs, chips row (content `y+4`, bottom 2).
    Dense,
    /// Title, tabs, chips row (content `y+3`, bottom 2).
    Compact,
    /// Title + tabs on one row, no chip row (content `y+2`, bottom 1).
    Tight,
}

impl LoginChrome {
    /// Rows from the panel's top border to the first content row.
    pub fn content_top(self) -> u16 {
        match self {
            LoginChrome::Full => 5,
            LoginChrome::Dense => 4,
            LoginChrome::Compact => 3,
            LoginChrome::Tight => 2,
        }
    }

    /// Rows reserved below the content (chips row + bottom border, or border).
    pub fn bottom_rows(self) -> u16 {
        if self.shows_chips() {
            2
        } else {
            1
        }
    }

    pub fn shows_chips(self) -> bool {
        !matches!(self, LoginChrome::Tight)
    }

    pub fn draws_rule(self) -> bool {
        matches!(self, LoginChrome::Full | LoginChrome::Dense)
    }

    fn tabs_y(self, rect: Rect) -> u16 {
        match self {
            LoginChrome::Tight => rect.y + 1,
            LoginChrome::Compact => rect.y + 2,
            LoginChrome::Full | LoginChrome::Dense => rect.y + 3,
        }
    }
}

/// Columns between the QR block and the explanatory text column.
pub const LOGIN_QR_GAP: u16 = 2;
/// Comfortable explanatory text width (the longest CN note is 31 columns).
pub const LOGIN_QR_TEXT_W: u16 = 31;
/// Narrowest text column still worth showing beside a QR block.
pub const LOGIN_QR_TEXT_MIN: u16 = 16;
/// Narrowest modal that can carry the title and all four tab chips on one row.
const LOGIN_TIGHT_MIN_W: u16 = 76;

/// Title line of the login modal (prefix bar included).
pub fn login_title(lang: crate::i18n::Lang) -> String {
    format!("▍{}", tr(lang, "登录 · 网易云音乐", "Sign in · NetEase Music"))
}

/// Phases that keep showing the code: Expired/Done keep the last matrix so the
/// QR never flickers away; Expired adds a "press r to refresh" note beside it.
pub fn login_qr_visible(login: &LoginState) -> bool {
    matches!(
        login.qr_phase,
        QrPhase::WaitingScan | QrPhase::WaitingConfirm | QrPhase::Expired | QrPhase::Done
    )
}

/// Matrix to render on the QR tab, if any.
pub fn login_active_qr(login: &LoginState) -> Option<&QrGrid> {
    if login.tab != 0 {
        return None;
    }
    login.qr_grid.as_ref().filter(|g| !g.is_empty() && login_qr_visible(login))
}

/// Resolved exact-QR fit inside a login modal rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginQrFit {
    pub chrome: LoginChrome,
    pub quiet: usize,
    pub qr_cols: u16,
    pub qr_rows: u16,
}

fn login_qr_size(grid: &QrGrid, quiet: usize) -> (u16, u16) {
    let (cols, rows) = online::qr_exact_size(grid, quiet);
    (cols as u16, rows as u16)
}

fn login_qr_candidate(
    grid: &QrGrid,
    chrome: LoginChrome,
    quiet: usize,
    width: u16,
    height: u16,
) -> Option<LoginQrFit> {
    let (qr_cols, qr_rows) = login_qr_size(grid, quiet);
    let needed_h = chrome.content_top() + qr_rows + chrome.bottom_rows();
    if needed_h > height {
        return None;
    }
    // Outer borders + content padding + QR + gap + a readable text column.
    if width < qr_cols + LOGIN_QR_GAP + LOGIN_QR_TEXT_MIN + 4 {
        return None;
    }
    if chrome == LoginChrome::Tight && width < LOGIN_TIGHT_MIN_W {
        return None;
    }
    Some(LoginQrFit { chrome, quiet, qr_cols, qr_rows })
}

/// Best exact QR fit inside `rect`: most complete chrome first, then the
/// preferred 4-module quiet zone before the 2-module minimum. `None` means the
/// terminal cannot hold the complete code + quiet zone + readable chrome, so
/// the QR tab shows the too-small hint instead of a clipped code.
pub fn fit_login_qr(login: &LoginState, rect: Rect) -> Option<LoginQrFit> {
    let grid = login_active_qr(login)?;
    for chrome in [LoginChrome::Full, LoginChrome::Dense, LoginChrome::Compact, LoginChrome::Tight] {
        for quiet in [online::QR_QUIET_PREFERRED, online::QR_QUIET_MIN] {
            if let Some(fit) = login_qr_candidate(grid, chrome, quiet, rect.width, rect.height) {
                return Some(fit);
            }
        }
    }
    None
}

/// Size and centre the login modal around a complete exact QR code when one is
/// displayed; otherwise keep the breakpoint default table.
fn login_modal_rect(login: &LoginState, layout: &Layout) -> Rect {
    let size = layout.size;
    if let Some(grid) = login_active_qr(login) {
        for chrome in [LoginChrome::Full, LoginChrome::Dense, LoginChrome::Compact, LoginChrome::Tight] {
            for quiet in [online::QR_QUIET_PREFERRED, online::QR_QUIET_MIN] {
                let (qr_cols, qr_rows) = login_qr_size(grid, quiet);
                let h = chrome.content_top() + qr_rows + chrome.bottom_rows();
                if h > layout.rows {
                    continue;
                }
                let want_w = (qr_cols + LOGIN_QR_GAP + LOGIN_QR_TEXT_W + 4).max(size.login_width(layout.cols));
                let w = want_w.min(layout.cols);
                if login_qr_candidate(grid, chrome, quiet, w, h).is_some() {
                    let x = (layout.cols - w) / 2;
                    let y = (layout.rows - h) / 2;
                    return Rect::new(x, y, w, h);
                }
            }
        }
    }
    let w = size.login_width(layout.cols);
    let h = match size {
        SizeClass::L => 28,
        SizeClass::M => layout.rows.saturating_sub(2).min(27),
        SizeClass::S => 22,
        SizeClass::C => 18,
        _ => layout.rows,
    };
    layout.centered(w, h.min(layout.rows))
}

fn base_login_chrome(rect: Rect) -> LoginChrome {
    // Previous geometry: content starts at y+5 above 14 rows, y+4 at or below.
    if rect.height <= 14 {
        LoginChrome::Dense
    } else {
        LoginChrome::Full
    }
}

/// Chrome tier for a specific login state inside `rect`: the QR fit tier when
/// a complete code is shown, otherwise the breakpoint default.
pub fn login_chrome_for(login: &LoginState, rect: Rect) -> LoginChrome {
    match fit_login_qr(login, rect) {
        Some(fit) => fit.chrome,
        None => base_login_chrome(rect),
    }
}

/// Chrome tier actually used to draw the login modal in `rect`.
pub fn login_chrome(model: &Model, rect: Rect) -> LoginChrome {
    match model.overlays.top() {
        Some(Overlay::Login(login)) => login_chrome_for(login, rect),
        _ => base_login_chrome(rect),
    }
}

trait ClampRect {
    fn clamp_to(self, area: Rect, lang: crate::i18n::Lang) -> Rect;
}

impl ClampRect for Rect {
    fn clamp_to(self, area: Rect, _lang: crate::i18n::Lang) -> Rect {
        let width = self.width.min(area.width).max(1);
        let height = self.height.min(area.height).max(1);
        let x = self.x.min(area.x + area.width.saturating_sub(width));
        let y = self.y.min(area.y + area.height.saturating_sub(height));
        Rect::new(x, y, width, height)
    }
}

pub fn palette_items_area(rect: Rect) -> Rect {
    if rect.width < 6 || rect.height < 8 {
        return Rect::default();
    }
    Rect::new(rect.x + 2, rect.y + 5, rect.width - 4, rect.height - 7)
}

pub fn palette_category_rects(model: &Model, rect: Rect) -> Vec<(Rect, usize)> {
    let mut out = Vec::new();
    if rect.width < 8 {
        return out;
    }
    let y = rect.y + 3;
    let mut x = rect.x + 2;
    let end = rect.x + rect.width - 2;
    for i in 0..5 {
        let piece = format!(" {} ", palette::category_label(i, model.lang));
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, y, w, 1), i));
        x += w + 1;
    }
    out
}

pub fn selection_window(scroll: usize, selected: usize, visible: usize, total: usize) -> usize {
    if visible == 0 || total == 0 {
        return 0;
    }
    let mut start = scroll.min(total.saturating_sub(1));
    if selected < start {
        start = selected;
    }
    if selected >= start + visible {
        start = selected + 1 - visible;
    }
    start.min(total.saturating_sub(visible))
}

/// Row index inside a one-line modal list under `(x, y)`.
pub fn list_index_at(area: Rect, y: u16, scroll: usize, total: usize, two_line: bool) -> Option<usize> {
    if area.width == 0 || y < area.y || y >= area.y + area.height {
        return None;
    }
    let row = ((y - area.y) / if two_line { 2 } else { 1 }) as usize;
    let index = scroll + row;
    if index < total {
        Some(index)
    } else {
        None
    }
}

/// Chip labels of a confirm dialog: primary first.
pub fn confirm_chips(model: &Model, action: &ConfirmAction) -> Vec<String> {
    let lang = model.lang;
    match action {
        ConfirmAction::ClearQueue => vec![
            tr(lang, "Enter 清空", "Enter clear").to_string(),
            tr(lang, "Esc 取消", "Esc cancel").to_string(),
        ],
        ConfirmAction::DeletePlaylist(_) => vec![
            tr(lang, "Enter 删除", "Enter delete").to_string(),
            tr(lang, "Esc 取消", "Esc cancel").to_string(),
        ],
        ConfirmAction::CleanDownloads => vec![
            tr(lang, "Enter 清理", "Enter clean").to_string(),
            tr(lang, "Esc 取消", "Esc cancel").to_string(),
        ],
        ConfirmAction::CleanCache => vec![
            tr(lang, "Enter 清理", "Enter clean").to_string(),
            tr(lang, "Esc 取消", "Esc cancel").to_string(),
        ],
        ConfirmAction::DownloadAll { .. } => vec![
            tr(lang, "Enter 下载", "Enter download").to_string(),
            tr(lang, "Esc 取消", "Esc cancel").to_string(),
        ],
    }
}

pub fn chip_row(_rect: Rect, labels: &[String], y: u16, x_start: u16, end_x: u16) -> Vec<(Rect, usize)> {
    let mut out = Vec::new();
    let mut x = x_start;
    for (i, label) in labels.iter().enumerate() {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end_x {
            break;
        }
        out.push((Rect::new(x, y, w, 1), i));
        x += w + 1;
    }
    out
}

pub fn chip_at(rects: &[(Rect, usize)], x: u16, y: u16) -> Option<usize> {
    rects
        .iter()
        .find(|(r, _)| x >= r.x && x < r.x + r.width && y == r.y)
        .map(|(_, i)| *i)
}

// ---- full-window pages -----------------------------------------------------

pub fn draw_page(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, overlay: &Overlay) {
    let layout = ctx.layout;
    let pal = &model.palette;
    // Opaque page surface (design §2.2: one continuous bg.base sheet).
    clear_fill(buf, layout.full, pal.pair(TokenId::TextPrimary, TokenId::BgBase));
    match overlay {
        Overlay::Settings => super::settings::draw(buf, model, ctx),
        Overlay::Help { scroll } => draw_help(buf, model, ctx, *scroll),
        Overlay::Search { scope, list } => {
            if model.source == crate::tui::model::Source::Online {
                super::online::draw_online_search(buf, model, ctx, *scope, *list)
            } else {
                draw_search(buf, model, ctx, *scope, *list)
            }
        }
        Overlay::OnlineDetail => super::online::draw_online_detail(buf, model, ctx),
        Overlay::Guide => draw_guide(buf, model, ctx),
        Overlay::FilePicker(state) => draw_picker(buf, model, ctx, state),
        _ => {}
    }
}

fn page_header(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, title: &str, subtitle: &str, right: &str) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let badge = format!("{} {}/{} · Esc {}", tr(model.lang, "层", "Layer"), model.layer_number(), model.layer_total(), tr(model.lang, "返回", "back"));
    super::playing_bar(buf, model, ctx, layout.cols, &badge);
    if layout.rows < 3 {
        return;
    }
    let pad = layout.size.pad();
    let x0 = pad;
    let w = layout.cols.saturating_sub(pad * 2);
    let used = put_text(buf, x0, 1, w, title, bold(pal.fg(TokenId::TextPrimary)));
    if !subtitle.is_empty() && x0 + used + 2 < layout.cols.saturating_sub(pad) {
        put_text(buf, x0 + used + 2, 1, layout.cols.saturating_sub(pad).saturating_sub(x0 + used + 2), subtitle, pal.fg(TokenId::TextMuted));
    }
    if !right.is_empty() {
        let rw = text::width(right).min((layout.cols / 2) as usize) as u16;
        put_right(buf, layout.cols.saturating_sub(pad), 1, rw, right, pal.fg(TokenId::TextMuted));
    }
    rule(buf, Rect::new(pad, 2, w, 1), pal.fg(TokenId::BorderSubtle), "─");
}

fn page_footer(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, hint: &str, left_note: Option<&str>) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let pad = layout.size.pad();
    let w = layout.cols.saturating_sub(pad * 2);
    let fy = layout.rows.saturating_sub(2);
    rule(buf, Rect::new(pad, fy, w, 1), pal.fg(TokenId::BorderSubtle), "─");
    let y = layout.rows.saturating_sub(1);
    if let Some(note) = left_note {
        put_text(buf, pad, y, w / 2, note, pal.fg(TokenId::TextMuted));
        let hw = text::width(hint).min((w as usize).saturating_sub((w / 2) as usize + 1)) as u16;
        put_right(buf, layout.cols.saturating_sub(pad), y, hw, hint, pal.fg(TokenId::HintLabel));
    } else {
        put_text(buf, pad, y, w, hint, pal.fg(TokenId::HintLabel));
    }
}

// ---- help -------------------------------------------------------------------

pub fn help_visible_rows(layout: &Layout) -> usize {
    // rows 3..rows-2 are content.
    layout.rows.saturating_sub(5).max(1) as usize
}

fn help_rows(model: &Model, groups: &[help::HelpGroup]) -> Vec<(bool, String, String)> {
    let lang = model.lang;
    let mut rows: Vec<(bool, String, String)> = Vec::new();
    // No blank spacer rows: at 132×44 the left column (Playback + Stage +
    // Layers, 39 rows incl. groups) then fits the 39 visible rows exactly, so
    // the menu/downloads hotkeys are never buried below the fold (L-6).
    for group in groups {
        rows.push((true, group.title.to_string(), String::new()));
        for entry in &group.entries {
            rows.push((false, entry.keys.clone(), entry.label.to_string()));
        }
    }
    let _ = lang;
    rows
}

pub fn help_max_scroll(model: &Model, layout: &Layout) -> usize {
    let groups = help::build(model);
    let visible = help_visible_rows(layout);
    if layout.size.help_columns() {
        let left = help_rows(model, &groups[..3]);
        let right = help_rows(model, &groups[3..]);
        left.len().max(right.len()).saturating_sub(visible)
    } else {
        help_rows(model, &groups).len().saturating_sub(visible)
    }
}

fn draw_help(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, scroll: usize) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let subtitle = tr(lang, "键位表动态生成 · 中英双语", "Generated from the live key map");
    let right = tr(lang, "键位 v0.0.3", "keys v0.0.3");
    page_header(buf, model, ctx, tr(lang, "帮助 · 键位", "Help · keys"), subtitle, right);
    let groups = help::build(model);
    let pad = layout.size.pad();
    let top = 3u16;
    let bottom = layout.rows.saturating_sub(2);
    if bottom <= top {
        return;
    }
    let visible = (bottom - top) as usize;
    let scroll = scroll.min(help_max_scroll(model, layout));
    let draw_column = |buf: &mut Buffer, rows: &[(bool, String, String)], x: u16, width: u16| {
        let mut y = top;
        for (is_group, keys, label) in rows.iter().skip(scroll).take(visible) {
            if y >= bottom {
                break;
            }
            if *is_group {
                put_text(buf, x, y, width, &format!("▍{keys}"), bold(pal.fg(TokenId::AccentSecondary)));
            } else if !keys.is_empty() || !label.is_empty() {
                let kw = text::width(keys).min(14) as u16;
                put_text(buf, x + 1, y, 14, keys, bold(pal.fg(TokenId::HintKey)));
                if width > 16 {
                    put_text(buf, x + 1 + kw.max(14) + 1, y, width.saturating_sub(kw.max(14) + 2), label, pal.fg(TokenId::TextSecondary));
                }
            }
            y += 1;
        }
    };
    if layout.size.help_columns() {
        let inner_w = layout.cols.saturating_sub(pad * 2);
        let gap = 4u16;
        let col_w = inner_w.saturating_sub(gap) / 2;
        let left = help_rows(model, &groups[..3]);
        draw_column(buf, &left, pad, col_w);
        let right_rows = help_rows(model, &groups[3..]);
        draw_column(buf, &right_rows, pad + col_w + gap, col_w);
    } else {
        let rows = help_rows(model, &groups);
        draw_column(buf, &rows, pad, layout.cols.saturating_sub(pad * 2));
    }
    // Footer hint: keep it untruncated. The config path only shares the row
    // with the full hint on wide terminals; mid widths show the hint alone and
    // small terminals use a shorter hint without a dangling separator (L-6).
    let note = format!("{}: ~/.config/ym/ymp/config.toml", tr(lang, "配置", "Config"));
    if layout.cols >= 100 {
        let hint = tr(lang, "j/k 滚动 · ? 关闭 · Ctrl+K 命令面板 · s 设置", "j/k scroll · ? close · Ctrl+K palette · s settings");
        page_footer(buf, model, ctx, hint, Some(&note));
    } else if layout.cols >= 68 {
        let hint = tr(lang, "j/k 滚动 · ? 关闭 · Ctrl+K 命令面板 · s 设置", "j/k scroll · ? close · Ctrl+K palette · s settings");
        page_footer(buf, model, ctx, hint, None);
    } else {
        let hint = tr(lang, "j/k 滚动 · ? 关闭 · Ctrl+K 命令", "j/k scroll · ? close · Ctrl+K cmd");
        page_footer(buf, model, ctx, hint, None);
    }
}

// ---- search -----------------------------------------------------------------

pub fn search_content_rect(layout: &Layout) -> Rect {
    let pad = layout.size.pad();
    let top = 4u16;
    let bottom = layout.rows.saturating_sub(2);
    Rect::new(pad, top, layout.cols.saturating_sub(pad * 2), bottom.saturating_sub(top))
}

pub fn search_scope_rects(model: &Model, layout: &Layout) -> Vec<(Rect, usize)> {
    let pad = layout.size.pad();
    let y = 3; // rule row is 3? keep chips on row 2
    let _ = y;
    let mut out = Vec::new();
    let scopes = [
        tr(model.lang, "全部", "All"),
        tr(model.lang, "曲目", "Tracks"),
        tr(model.lang, "专辑", "Albums"),
        tr(model.lang, "艺术家", "Artists"),
    ];
    let mut x = pad;
    for (i, label) in scopes.iter().enumerate() {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > layout.cols.saturating_sub(pad) {
            break;
        }
        out.push((Rect::new(x, 2, w, 1), i));
        x += w + 1;
    }
    out
}

fn draw_search(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, scope: usize, list_focus: bool) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let badge = format!("{} {}/{} · Esc {}", tr(lang, "层", "Layer"), model.layer_number(), model.layer_total(), tr(lang, "关闭", "close"));
    super::playing_bar(buf, model, ctx, layout.cols, &badge);
    let pad = layout.size.pad();
    let w = layout.cols.saturating_sub(pad * 2);
    // Input row.
    let y = 1;
    put_text(buf, pad, y, w, ">", bold(pal.fg(TokenId::AccentPrimary)));
    let cursor = if model.searching && !list_focus { "▌" } else { "" };
    if model.query.is_empty() {
        put_text(buf, pad + 2, y, w.saturating_sub(2), tr(lang, "输入关键词搜索本地曲库…", "Type to search your library…"), pal.fg(TokenId::TextMuted));
    } else {
        let shown = format!("{}{}", model.query, cursor);
        put_text(buf, pad + 2, y, w.saturating_sub(2), &shown, bold(pal.fg(TokenId::TextPrimary)));
    }
    let count = model.rows.len();
    let count_text = format!("{} {}", count, tr(lang, "项", "results"));
    put_right(buf, layout.cols.saturating_sub(pad), y, text::width(&count_text) as u16, &count_text, pal.fg(TokenId::TextMuted));
    // Scope chips (row 2).
    for (rect, i) in search_scope_rects(model, layout) {
        let label = match i {
            0 => tr(lang, "全部", "All"),
            1 => tr(lang, "曲目", "Tracks"),
            2 => tr(lang, "专辑", "Albums"),
            _ => tr(lang, "艺术家", "Artists"),
        };
        let piece = format!(" {label} ");
        let style = if i == scope {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        put_text(buf, rect.x, rect.y, rect.width, &piece, style);
    }
    rule(buf, Rect::new(pad, 3, w, 1), pal.fg(TokenId::BorderSubtle), "─");
    // Results.
    let area = search_content_rect(layout);
    let hint = tr(lang, "Enter 播放 · ↓ 选结果 · e 下一首 · a 入队尾 · Tab 来源 · Ctrl+B 范围 · Esc 关闭", "Enter play · ↓ results · e next · a queue · Tab source · Ctrl+B scope · Esc close");
    if model.source == crate::tui::model::Source::Online {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "在线搜索需先登录网易云", "Sign in to NetEase to search online"), pal.fg(TokenId::TextMuted));
        page_footer(buf, model, ctx, hint, None);
        return;
    }
    if model.rows.is_empty() && model.query.trim().is_empty() && model.library.tracks.is_empty() {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "曲库是空的 · Ctrl+O 选择文件夹", "Library is empty · Ctrl+O to add a folder"), pal.fg(TokenId::TextMuted));
        page_footer(buf, model, ctx, hint, None);
        return;
    }
    if model.rows.is_empty() {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "没有找到匹配的曲目", "No matching results"), bold(pal.fg(TokenId::TextPrimary)));
        if area.height > 2 {
            put_center(buf, area, area.y + area.height / 2 + 1, tr(lang, "换个关键词试试 · Ctrl+B 切换范围", "Try another keyword · Ctrl+B switches scope"), pal.fg(TokenId::TextMuted));
        }
        page_footer(buf, model, ctx, hint, None);
        return;
    }
    let height = area.height as usize;
    let offset = model.offset.min(model.rows.len().saturating_sub(1));
    for row in 0..height {
        let index = offset + row;
        let Some(item) = model.rows.get(index) else {
            break;
        };
        let y = area.y + row as u16;
        let is_sel = index == model.sel;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgBase)
        };
        fill(buf, Rect::new(area.x, y, area.width, 1), base);
        put_text(buf, area.x, y, 2, if is_sel { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
        let mut x = area.x + 2;
        let (title, meta, right) = match item {
            ModelRow::Track(i) => {
                let t = &model.snapshot.tracks[*i];
                (
                    t.display_title(),
                    format!("{} · {}", t.artist, t.album),
                    super::fmt_time_config(t.duration_ms, model.cfg.ui.time_format),
                )
            }
            ModelRow::Group(g) => (
                g.title.clone(),
                if g.subtitle.is_empty() { format!("{} {}", g.track_indices.len(), tr(lang, "首", "tracks")) } else { g.subtitle.clone() },
                format!("{} {}", g.track_indices.len(), tr(lang, "首", "tracks")),
            ),
        };
        let rw = text::width(&right) as u16;
        let right_x = area.x + area.width - rw;
        put_text(buf, right_x, y, rw, &right, pal.fg(TokenId::TextMuted));
        let tw_ = put_text(buf, x, y, right_x.saturating_sub(x + 1), &title, bold(base));
        x += tw_ + 2;
        if x < right_x.saturating_sub(2) {
            put_text(buf, x, y, right_x.saturating_sub(1 + x), &meta, pal.fg(TokenId::TextSecondary));
        }
    }
    page_footer(buf, model, ctx, hint, None);
}

// ---- terminal guide ---------------------------------------------------------

fn draw_guide(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    page_header(buf, model, ctx, tr(lang, "终端安装引导", "Terminal guide"), tr(lang, "让封面显示为图像", "Show artwork as images"), &format!("{} {}/{}", tr(lang, "层", "Layer"), model.layer_number(), model.layer_total()));
    let pad = layout.size.pad();
    let w = layout.cols.saturating_sub(pad * 2);
    let mut y = 4u16;
    let entries = [
        ("Kitty", "brew install --cask kitty", "https://sw.kovidgoyal.net/kitty/"),
        ("Ghostty", "brew install --cask ghostty", "https://ghostty.org/"),
        ("WezTerm", "brew install --cask wezterm", "https://wezterm.org/"),
    ];
    for (name, cmd, url) in entries {
        if y + 3 >= layout.rows.saturating_sub(2) {
            break;
        }
        put_text(buf, pad, y, w, &format!("▍{name}"), bold(pal.fg(TokenId::AccentSecondary)));
        put_text(buf, pad + 2, y + 1, w.saturating_sub(2), cmd, pal.fg(TokenId::TextPrimary));
        put_text(buf, pad + 2, y + 2, w.saturating_sub(2), url, pal.fg(TokenId::TextMuted));
        y += 4;
    }
    if y < layout.rows.saturating_sub(3) {
        put_text(buf, pad, y, w, tr(lang, "tmux / SSH：请开启终端图形直通；不可用时封面自动降级为半块字符", "tmux / SSH: enable graphics passthrough; otherwise artwork falls back to half-block characters"), pal.fg(TokenId::TextSecondary));
        y += 2;
    }
    if y < layout.rows.saturating_sub(2) {
        let chips = [tr(lang, "Enter 继续", "Enter continue"), tr(lang, "Esc 退出引导", "Esc dismiss")];
        let mut x = pad;
        for (i, label) in chips.iter().enumerate() {
            let piece = format!(" {label} ");
            let style = if i == 0 { pal.tag(TokenId::AccentPrimary) } else { pal.pair(TokenId::TextSecondary, TokenId::BgSurface) };
            let used = put_text(buf, x, y, w.saturating_sub(x - pad), &piece, style);
            x += used + 1;
        }
    }
    let hint = tr(lang, "Enter 继续使用 ymp · Esc 退出", "Enter continues to ymp · Esc exits");
    page_footer(buf, model, ctx, hint, None);
}

// ---- file picker (reuses the yazi-style renderer) --------------------------

fn draw_picker(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, state: &super::super::file_picker::FilePicker) {
    let layout = ctx.layout;
    let lang = model.lang;
    let badge = format!("{} {}/{} · Esc {}", tr(lang, "层", "Layer"), model.layer_number(), model.layer_total(), tr(lang, "关闭", "close"));
    super::playing_bar(buf, model, ctx, layout.cols, &badge);
    let title = match state.mode {
        super::super::file_picker::PickerMode::Image => tr(lang, "选择背景图片", "Choose background image"),
        super::super::file_picker::PickerMode::Folder => tr(lang, "选择曲库文件夹", "Choose library folder"),
    };
    if layout.rows < 5 || layout.cols < 20 {
        return;
    }
    let rect = Rect::new(1, 1, layout.cols.saturating_sub(2), layout.rows.saturating_sub(2));
    let _ = panel(buf, model, rect, title);
    super::file_picker::draw(buf, model, rect, state);
    let _ = PickerInput::None;
}

/// Opaque bordered panel used by the file picker (kept from the old shell).
pub(super) fn panel(buf: &mut Buffer, model: &Model, rect: Rect, title: &str) -> Rect {
    let pal = &model.palette;
    clear_fill(buf, rect, pal.pair(TokenId::TextPrimary, TokenId::BgElevated));
    if rect.width < 4 || rect.height < 3 {
        return rect;
    }
    let border = pal.fg(TokenId::BorderStrong);
    let inner_w = rect.width - 2;
    let top = Row::new()
        .text("╭", border, 1)
        .text(&"─".repeat(inner_w as usize), border, inner_w as usize)
        .text("╮", border, 1)
        .finish(rect.width as usize);
    super::put(buf, Rect::new(rect.x, rect.y, rect.width, 1), top);
    let bottom = Row::new()
        .text("╰", border, 1)
        .text(&"─".repeat(inner_w as usize), border, inner_w as usize)
        .text("╯", border, 1)
        .finish(rect.width as usize);
    super::put(buf, Rect::new(rect.x, rect.y + rect.height - 1, rect.width, 1), bottom);
    // Title row inside the border.
    put_text(buf, rect.x + 1, rect.y + 1, rect.width.saturating_sub(2), title, bold(pal.fg(TokenId::TextPrimary)));
    Rect::new(rect.x + 1, rect.y + 2, rect.width - 2, rect.height - 3)
}

// ---- modals -----------------------------------------------------------------

/// 1-cell protection ring around a modal panel. The dimmed underlay keeps its
/// glyphs, so a wide glyph head sitting right before a border column would make
/// ratatui's diff treat that border cell as the glyph's continuation and skip
/// it (the H-1 swallowed border). Narrow every wide head in the ring to a space
/// while keeping its style, so the dimmed backdrop stays continuous; narrow
/// glyphs outside the panel are left untouched.
fn protect_modal_halo(buf: &mut Buffer, rect: Rect) {
    let area = *buf.area();
    if area.width == 0 || area.height == 0 || rect.width == 0 || rect.height == 0 {
        return;
    }
    let x0 = rect.x.saturating_sub(1);
    let y0 = rect.y.saturating_sub(1);
    let x1 = rect.x.saturating_add(rect.width).min(area.right() - 1);
    let y1 = rect.y.saturating_add(rect.height).min(area.bottom() - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let inside = x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
            if inside {
                // clear_fill(panel) already replaced every glyph inside the rect.
                continue;
            }
            let cell = &mut buf[(x, y)];
            if text::width(cell.symbol()) > 1 {
                cell.set_symbol(" ");
            }
        }
    }
}

/// Paint the modal scrim and opaque panel frame; returns the panel rectangle.
pub(super) fn prepare_modal(buf: &mut Buffer, model: &Model, layout: &Layout, overlay: &Overlay) -> Rect {
    let pal = &model.palette;
    // Sheet-style scrim: keep the underlay glyphs and only dim them, so the room
    // behind the modal stays visible and readable (no black full-window wipe).
    // With a Kitty negative-z backdrop active keep cells transparent (DIM only)
    // so the image stays visible; otherwise tint the backdrop like the sheet.
    let scrim = if model.background_image_active {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        pal.bg(TokenId::BgScrim).add_modifier(Modifier::DIM)
    };
    fill(buf, layout.full, scrim);
    let rect = modal_rect(model, layout, overlay);
    // Opaque panel + thin border.
    clear_fill(buf, rect, pal.pair(TokenId::TextPrimary, TokenId::BgBase));
    protect_modal_halo(buf, rect);
    let border = pal.fg(TokenId::BorderStrong);
    let inner_w = rect.width.saturating_sub(2);
    let top = Row::new().text("╭", border, 1).text(&"─".repeat(inner_w as usize), border, inner_w as usize).text("╮", border, 1).finish(rect.width as usize);
    super::put(buf, Rect::new(rect.x, rect.y, rect.width, 1), top);
    let bottom = Row::new().text("╰", border, 1).text(&"─".repeat(inner_w as usize), border, inner_w as usize).text("╯", border, 1).finish(rect.width as usize);
    super::put(buf, Rect::new(rect.x, rect.y + rect.height - 1, rect.width, 1), bottom);
    for y in (rect.y + 1)..(rect.y + rect.height - 1) {
        put_text(buf, rect.x, y, 1, "│", border);
        put_text(buf, rect.x + rect.width - 1, y, 1, "│", border);
    }
    rect
}

pub fn draw_modal(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, overlay: &Overlay) {
    let layout = ctx.layout;
    let lang = model.lang;
    let rect = prepare_modal(buf, model, layout, overlay);
    if rect.width < 12 || rect.height < 6 {
        return;
    }
    match overlay {
        Overlay::Palette { query, sel, category, scroll } => {
            draw_palette_body(buf, model, rect, query, *sel, *category, *scroll)
        }
        Overlay::Confirm(state) => draw_confirm(buf, model, rect, state),
        Overlay::Login(login) => super::online::draw_login_modal(buf, model, rect, login),
        Overlay::OnlineError(modal) => draw_online_error(buf, model, rect, modal),
        Overlay::Error { title, message } => draw_error(buf, model, rect, title, message, tr(lang, "Esc 关闭", "Esc close")),
        Overlay::SessionEnded { message, .. } => draw_error(buf, model, rect, tr(lang, "会话已结束", "Session ended"), message, tr(lang, "Esc 关闭", "Esc close")),
        Overlay::PlaylistSave { name, error, exists, .. } => draw_save(buf, model, rect, name, error.as_deref(), *exists),
        Overlay::OpenDir { input, error, candidates, sel, .. } => draw_open_dir(buf, model, rect, input, error.as_deref(), candidates, *sel),
        _ => {}
    }
}

fn modal_title(buf: &mut Buffer, model: &Model, rect: Rect, title: &str, right: &str) {
    let pal = &model.palette;
    let y = rect.y + 1;
    put_text(buf, rect.x + 2, y, rect.width.saturating_sub(4), &format!("▍{title}"), bold(pal.fg(TokenId::TextPrimary)));
    if !right.is_empty() {
        let rw = text::width(right).min(rect.width.saturating_sub(4) as usize / 2) as u16;
        put_right(buf, rect.x + rect.width - 2, y, rw, right, pal.fg(TokenId::TextMuted));
    }
    rule(buf, Rect::new(rect.x + 2, y + 1, rect.width.saturating_sub(4), 1), pal.fg(TokenId::BorderSubtle), "─");
}

fn draw_dialog_chips(buf: &mut Buffer, model: &Model, rect: Rect, labels: &[String]) {
    let pal = &model.palette;
    let rects = chip_row(rect, labels, rect.y + rect.height - 2, rect.x + 2, rect.x + rect.width - 2);
    for (r, i) in rects {
        let label = &labels[i];
        let piece = format!(" {label} ");
        let style = if i == 0 { pal.tag(TokenId::AccentPrimary) } else { pal.pair(TokenId::TextSecondary, TokenId::BgSurface) };
        put_text(buf, r.x, r.y, r.width, &piece, style);
    }
}

fn draw_confirm(buf: &mut Buffer, model: &Model, rect: Rect, state: &super::super::overlay::ConfirmState) {
    let pal = &model.palette;
    let lang = model.lang;
    modal_title(buf, model, rect, &state.title, tr(lang, "Esc 取消", "Esc cancel"));
    let mut y = rect.y + 3;
    let w = rect.width.saturating_sub(4);
    for line in &state.body {
        for piece in text::wrap(line, w as usize) {
            if y >= rect.y + rect.height - 2 {
                break;
            }
            put_text(buf, rect.x + 2, y, w, &piece, pal.fg(TokenId::TextSecondary));
            y += 1;
        }
    }
    let chips = confirm_chips(model, &state.action);
    draw_dialog_chips(buf, model, rect, &chips);
}

fn draw_error(buf: &mut Buffer, model: &Model, rect: Rect, title: &str, message: &str, close: &str) {
    let pal = &model.palette;
    modal_title(buf, model, rect, title, close);
    let mut y = rect.y + 3;
    let w = rect.width.saturating_sub(4);
    for piece in text::wrap(message, w as usize) {
        if y >= rect.y + rect.height - 2 {
            break;
        }
        put_text(buf, rect.x + 2, y, w, &piece, pal.fg(TokenId::TextSecondary));
        y += 1;
    }
    let chips = vec![close.to_string()];
    draw_dialog_chips(buf, model, rect, &chips);
}

fn draw_save(buf: &mut Buffer, model: &Model, rect: Rect, name: &str, error: Option<&str>, exists: bool) {
    let pal = &model.palette;
    let lang = model.lang;
    modal_title(buf, model, rect, tr(lang, "保存队列", "Save queue"), tr(lang, "Esc 取消", "Esc cancel"));
    let w = rect.width.saturating_sub(6);
    let y = rect.y + 3;
    put_text(buf, rect.x + 2, y, 8, tr(lang, "名称", "Name"), pal.fg(TokenId::TextMuted));
    put_text(buf, rect.x + 2, y + 1, w, &format!("{name}▌"), bold(pal.fg(TokenId::TextPrimary)));
    let note = if let Some(err) = error {
        (err.to_string(), pal.fg(TokenId::StateDanger))
    } else if exists {
        (tr(lang, "已有同名播放列表 · 再按 Enter 覆盖", "A playlist with this name exists · Enter overwrites").to_string(), pal.fg(TokenId::StateWarning))
    } else {
        (tr(lang, "允许 A-Z a-z 0-9 . _ -", "Allowed: A-Z a-z 0-9 . _ -").to_string(), pal.fg(TokenId::TextMuted))
    };
    put_text(buf, rect.x + 2, y + 2, w, &note.0, note.1);
    let chips = vec![tr(lang, "Enter 保存", "Enter save").to_string(), tr(lang, "Esc 取消", "Esc cancel").to_string()];
    draw_dialog_chips(buf, model, rect, &chips);
}

fn draw_open_dir(
    buf: &mut Buffer,
    model: &Model,
    rect: Rect,
    input: &str,
    error: Option<&str>,
    candidates: &[String],
    sel: usize,
) {
    let pal = &model.palette;
    let lang = model.lang;
    modal_title(buf, model, rect, tr(lang, "选择曲库文件夹", "Choose library folder"), tr(lang, "Esc 取消", "Esc cancel"));
    let w = rect.width.saturating_sub(4);
    put_text(buf, rect.x + 2, rect.y + 3, w, &format!("{input}▌"), bold(pal.fg(TokenId::TextPrimary)));
    if let Some(err) = error {
        put_text(buf, rect.x + 2, rect.y + 4, w, err, pal.fg(TokenId::StateDanger));
    }
    let mut y = rect.y + 5;
    for (i, cand) in candidates.iter().enumerate() {
        if y >= rect.y + rect.height - 2 {
            break;
        }
        let is_sel = i == sel;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgBase)
        };
        fill(buf, Rect::new(rect.x + 2, y, w, 1), base);
        put_text(buf, rect.x + 2, y, w, cand, base);
        y += 1;
    }
    let chips = vec![tr(lang, "Enter 确认", "Enter apply").to_string(), tr(lang, "Esc 取消", "Esc cancel").to_string()];
    draw_dialog_chips(buf, model, rect, &chips);
}

// ---- online geometry helpers shared with the controller -------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginChip {
    Refresh,
    Switch,
    Cancel,
    Submit,
    SendCode,
}

pub fn login_tab_full(lang: crate::i18n::Lang, tab: usize) -> &'static str {
    let i = tab.min(3);
    tr(lang, online::LOGIN_TAB_CN[i], online::LOGIN_TAB_EN[i])
}

pub fn login_tab_short(lang: crate::i18n::Lang, tab: usize) -> &'static str {
    match (lang, tab.min(3)) {
        (crate::i18n::Lang::Cn, 0) => "扫码",
        (crate::i18n::Lang::Cn, 1) => "邮箱",
        (crate::i18n::Lang::Cn, 2) => "短信",
        (crate::i18n::Lang::Cn, _) => "Cookie",
        (crate::i18n::Lang::En, 0) => "QR",
        (crate::i18n::Lang::En, 1) => "Email",
        (crate::i18n::Lang::En, 2) => "SMS",
        (crate::i18n::Lang::En, _) => "Cookie",
    }
}

/// Tab chip rectangles for a given chrome tier (used by the renderer so the
/// drawn tabs always match the chrome picked for the layer being painted).
pub fn login_tab_rects_for(lang: crate::i18n::Lang, rect: Rect, chrome: LoginChrome) -> Vec<(usize, Rect)> {
    let compact = rect.width < 52;
    let y = chrome.tabs_y(rect);
    let mut x = match chrome {
        // Tight: the title shares this row, tabs follow the title with a gap.
        LoginChrome::Tight => rect.x + 2 + text::width(&login_title(lang)) as u16 + 2,
        _ => rect.x + 2,
    };
    let end = rect.x + rect.width.saturating_sub(2);
    let mut out = Vec::new();
    for tab in 0..4 {
        let label = if compact { login_tab_short(lang, tab) } else { login_tab_full(lang, tab) };
        let piece = format!(" {} {label} ", tab + 1);
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((tab, Rect::new(x, y, w, 1)));
        x += w + 1;
    }
    out
}

pub fn login_tab_rects(model: &Model, rect: Rect) -> Vec<(usize, Rect)> {
    let chrome = login_chrome(model, rect);
    login_tab_rects_for(model.lang, rect, chrome)
}

/// Content rectangle for a given chrome tier.
pub fn login_content_rect_for(rect: Rect, chrome: LoginChrome) -> Rect {
    let top = rect.y + chrome.content_top();
    let bottom = rect.y + rect.height.saturating_sub(chrome.bottom_rows());
    Rect::new(rect.x + 2, top, rect.width.saturating_sub(4), bottom.saturating_sub(top))
}

pub fn login_content_rect(model: &Model, rect: Rect) -> Rect {
    login_content_rect_for(rect, login_chrome(model, rect))
}

fn tr_owned_local(lang: crate::i18n::Lang, cn: String, en: String) -> String {
    match lang {
        crate::i18n::Lang::Cn => cn,
        crate::i18n::Lang::En => en,
    }
}

pub fn login_chips(model: &Model, login: &LoginState) -> Vec<(LoginChip, String)> {
    let lang = model.lang;
    let esc = tr(lang, "Esc 取消", "Esc cancel").to_string();
    match login.tab {
        0 => {
            let refresh = match login.qr_phase {
                QrPhase::Idle => tr(lang, "r 获取二维码", "r get code").to_string(),
                _ => tr(lang, "r 刷新", "r refresh").to_string(),
            };
            vec![
                (LoginChip::Refresh, refresh),
                (LoginChip::Switch, tr(lang, "m 切换方式", "m switch way").to_string()),
                (LoginChip::Cancel, esc),
            ]
        }
        1 => vec![
            (LoginChip::Submit, tr(lang, "Enter 登录", "Enter sign in").to_string()),
            (LoginChip::Switch, tr(lang, "Tab 换栏", "Tab field").to_string()),
            (LoginChip::Cancel, esc),
        ],
        2 => {
            let send = match login.cooldown_remaining(std::time::Instant::now()) {
                Some(left) => tr_owned_local(lang, format!("Ctrl+S 重发（{left}s）"), format!("Ctrl+S resend ({left}s)")),
                None => tr(lang, "Ctrl+S 发送验证码", "Ctrl+S send code").to_string(),
            };
            vec![
                (LoginChip::SendCode, send),
                (LoginChip::Submit, tr(lang, "Enter 登录", "Enter sign in").to_string()),
                (LoginChip::Cancel, esc),
            ]
        }
        _ => vec![
            (LoginChip::Submit, tr(lang, "Enter 导入", "Enter import").to_string()),
            (LoginChip::Cancel, esc),
        ],
    }
}

/// Compact chip labels for narrow modals (C / XS): the countdown stays in the
/// field line, so the send chip just reads Ctrl+S and Esc 取消 always fits.
pub fn login_chips_for_width(model: &Model, login: &LoginState, width: u16) -> Vec<(LoginChip, String)> {
    if width >= 52 || login.tab != 2 {
        return login_chips(model, login);
    }
    let lang = model.lang;
    let esc = tr(lang, "Esc 取消", "Esc cancel").to_string();
    vec![
        (LoginChip::SendCode, "Ctrl+S".to_string()),
        (LoginChip::Submit, tr(lang, "Enter 登录", "Enter sign in").to_string()),
        (LoginChip::Cancel, esc),
    ]
}

pub fn login_chip_rects_with(_model: &Model, rect: Rect, labels: &[(LoginChip, String)]) -> Vec<(LoginChip, Rect)> {
    let y = rect.y + rect.height.saturating_sub(2);
    let mut x = rect.x + 2;
    let end = rect.x + rect.width.saturating_sub(2);
    let mut out = Vec::new();
    for (action, label) in labels {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((*action, Rect::new(x, y, w, 1)));
        x += w + 1;
    }
    out
}

pub fn login_chip_rects(model: &Model, rect: Rect, login: &LoginState) -> Vec<(LoginChip, Rect)> {
    if login_chrome(model, rect) == LoginChrome::Tight {
        // Tight QR layout has no footer chip row; m / r / Esc still work.
        return Vec::new();
    }
    let labels = login_chips_for_width(model, login, rect.width);
    login_chip_rects_with(model, rect, &labels)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorChip {
    Retry,
    Next,
    Close,
}

pub fn online_error_chips(model: &Model, modal: &online::OnlineErrorModal) -> Vec<(ErrorChip, String)> {
    let lang = model.lang;
    let primary = if modal.needs_login {
        tr(lang, "r 去登录", "r sign in")
    } else {
        tr(lang, "r 重试", "r retry")
    };
    vec![
        (ErrorChip::Retry, primary.to_string()),
        (ErrorChip::Next, tr(lang, "n 下一首", "n next").to_string()),
        (ErrorChip::Close, tr(lang, "Esc 关闭", "Esc close").to_string()),
    ]
}

pub fn online_error_chip_rects(model: &Model, rect: Rect, modal: &online::OnlineErrorModal) -> Vec<(Rect, ErrorChip)> {
    let labels = online_error_chips(model, modal);
    let y = rect.y + rect.height.saturating_sub(2);
    let mut x = rect.x + 2;
    let end = rect.x + rect.width.saturating_sub(2);
    let mut out = Vec::new();
    for (chip, label) in labels {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, y, w, 1), chip));
        x += w + 1;
    }
    out
}

fn draw_online_error(buf: &mut Buffer, model: &Model, rect: Rect, modal: &online::OnlineErrorModal) {
    let pal = &model.palette;
    let lang = model.lang;
    modal_title(buf, model, rect, &modal.title, tr(lang, "Esc 关闭", "Esc close"));
    let mut y = rect.y + 3;
    let w = rect.width.saturating_sub(4);
    let bottom = rect.y + rect.height.saturating_sub(2);
    if let Some(line) = &modal.track_line {
        for piece in text::wrap(line, w as usize) {
            if y >= bottom {
                break;
            }
            put_text(buf, rect.x + 2, y, w, &piece, bold(pal.fg(TokenId::TextPrimary)));
            y += 1;
        }
    }
    for piece in text::wrap(&modal.reason, w as usize) {
        if y >= bottom {
            break;
        }
        put_text(buf, rect.x + 2, y, w, &piece, pal.fg(TokenId::TextSecondary));
        y += 1;
    }
    for piece in text::wrap(&modal.reminder, w as usize) {
        if y >= bottom {
            break;
        }
        put_text(buf, rect.x + 2, y, w, &piece, pal.fg(TokenId::TextMuted));
        y += 1;
    }
    let labels = online_error_chips(model, modal);
    for (r, chip) in online_error_chip_rects(model, rect, modal) {
        let label = labels.iter().find(|(c, _)| *c == chip).map(|(_, l)| l.clone()).unwrap_or_default();
        let style = if chip == ErrorChip::Retry {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        put_text(buf, r.x, r.y, r.width, &format!(" {label} "), style);
    }
}

pub fn online_search_source_rects(model: &Model, layout: &Layout) -> Vec<(Rect, crate::tui::model::Source)> {
    let pad = layout.size.pad();
    let y = 2;
    let end = layout.cols.saturating_sub(pad);
    let mut x = pad;
    let mut out = Vec::new();
    for (label, source) in [
        (tr(model.lang, "本地", "Local"), crate::tui::model::Source::Local),
        (tr(model.lang, "网易云", "NetEase"), crate::tui::model::Source::Online),
    ] {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, y, w, 1), source));
        x += w + 1;
    }
    out
}

pub fn online_search_scope_rects(model: &Model, layout: &Layout) -> Vec<(Rect, usize)> {
    let pad = layout.size.pad();
    let y = 2;
    let end = layout.cols.saturating_sub(pad);
    let source_rects = online_search_source_rects(model, layout);
    let mut x = source_rects.last().map(|(r, _)| r.x + r.width + 2).unwrap_or(pad);
    let mut out = Vec::new();
    let labels = [
        tr(model.lang, "歌曲", "Songs"),
        tr(model.lang, "专辑", "Albums"),
        tr(model.lang, "艺术家", "Artists"),
        tr(model.lang, "歌单", "Playlists"),
    ];
    for (i, label) in labels.iter().enumerate() {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, y, w, 1), i));
        x += w + 1;
    }
    out
}

fn draw_palette_body(buf: &mut Buffer, model: &Model, rect: Rect, query: &str, sel: usize, category: usize, scroll: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let w = rect.width.saturating_sub(4);
    // Input row.
    let y = rect.y + 2;
    put_text(buf, rect.x + 2, y, 1, ">", bold(pal.fg(TokenId::AccentPrimary)));
    if query.is_empty() {
        put_text(buf, rect.x + 4, y, w.saturating_sub(2), tr(lang, "输入命令、曲目、歌单或主题…", "Type a command, track, playlist or theme…"), pal.fg(TokenId::TextMuted));
    } else {
        put_text(buf, rect.x + 4, y, w.saturating_sub(2), &format!("{query}▌"), bold(pal.fg(TokenId::TextPrimary)));
    }
    // Category chips.
    for (chip, i) in palette_category_rects(model, rect) {
        let piece = format!(" {} ", palette::category_label(i, lang));
        let style = if i == category { pal.tag(TokenId::AccentPrimary) } else { pal.pair(TokenId::TextSecondary, TokenId::BgSurface) };
        put_text(buf, chip.x, chip.y, chip.width, &piece, style);
    }
    rule(buf, Rect::new(rect.x + 2, rect.y + 4, rect.width.saturating_sub(4), 1), pal.fg(TokenId::BorderSubtle), "─");
    let items = palette::build_items(model, &model.themes, &model.playlists);
    let filtered = palette::filter(&items, query, category, 200);
    let area = palette_items_area(rect);
    if area.width == 0 || area.height == 0 {
        return;
    }
    if filtered.is_empty() {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "没有匹配项", "No matches"), pal.fg(TokenId::TextMuted));
        return;
    }
    let visible = area.height as usize;
    let start = selection_window(scroll, sel, visible, filtered.len());
    for row in 0..visible {
        let Some(&item_index) = filtered.get(start + row) else {
            break;
        };
        let item = &items[item_index];
        let is_sel = start + row == sel;
        let yy = area.y + row as u16;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgBase)
        };
        fill(buf, Rect::new(area.x, yy, area.width, 1), base);
        let tag = match item.kind {
            palette::PaletteKind::Action => (tr(lang, "动作", "Act"), TokenId::AccentSecondary),
            palette::PaletteKind::Track | palette::PaletteKind::Album => (tr(lang, "曲目", "Track"), TokenId::AccentTertiary),
            palette::PaletteKind::Playlist => (tr(lang, "歌单", "List"), TokenId::StateSuccess),
            palette::PaletteKind::Theme => (tr(lang, "主题", "Theme"), TokenId::StateInfo),
        };
        let mut x = area.x;
        let tag_text = format!(" {} ", tag.0);
        x += put_text(buf, x, yy, area.width, &tag_text, palette_tag(pal, tag.1));
        x += 1;
        let kw = text::width(&item.key_hint) as u16;
        let right_x = area.x + area.width - kw;
        if kw > 0 {
            put_text(buf, right_x, yy, kw, &item.key_hint, pal.fg(TokenId::TextMuted));
        }
        let max = right_x.saturating_sub(x + 1);
        let used = put_text(buf, x, yy, max, &item.title, bold(base));
        if max > used + 2 && !item.subtitle.is_empty() {
            put_text(buf, x + used + 2, yy, max - used - 2, &item.subtitle, pal.fg(TokenId::TextSecondary));
        }
    }
    let hint_y = rect.y + rect.height - 2;
    let hint = tr(lang, "Enter 执行 · Tab 分类 · ↑↓ 选择 · Esc 关闭", "Enter run · Tab category · ↑↓ select · Esc close");
    put_text(buf, rect.x + 2, hint_y, rect.width.saturating_sub(4), hint, pal.fg(TokenId::TextMuted));
}

fn palette_tag(pal: &super::super::style::Palette, token: TokenId) -> Style {
    pal.tag(token)
}

// ---- toast -------------------------------------------------------------------

pub fn draw_toast(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    // Toasts are anchored at rows-2; a modal panel can extend to the last row
    // (80x24 Tight QR login) or end on rows-2 (borders), so a toast would cover
    // the QR's last rows or cut the panel border. Modals carry their own
    // messages/errors, so suppress toasts while any modal is on the stack.
    if model.overlays.has_modal() {
        return;
    }
    let Some(toast) = model.active_toast(ctx.now) else {
        return;
    };
    let layout = ctx.layout;
    let pal = &model.palette;
    let cols = layout.cols;
    if cols < 12 {
        return;
    }
    let max_w = cols.saturating_sub(4);
    let width = (text::width(&toast.message) as u16 + 4).clamp(12, max_w);
    let x = (cols - width) / 2;
    let y = if model.transport_visible() {
        layout.transport.y.saturating_sub(1)
    } else {
        layout.rows.saturating_sub(2)
    }
    .min(layout.rows.saturating_sub(1));
    let rect = Rect::new(x, y, width, 1);
    clear_fill(buf, rect, pal.pair(TokenId::TextPrimary, TokenId::BgElevated));
    let bar_token = match toast.kind {
        crate::daemon::NoticeKind::Error => TokenId::StateDanger,
        crate::daemon::NoticeKind::Warning => TokenId::StateWarning,
        _ => TokenId::AccentSecondary,
    };
    put_text(buf, x, y, 1, "▌", pal.fg(bar_token));
    put_text(buf, x + 2, y, width.saturating_sub(3), &toast.message, pale_text(pal));
}

fn pale_text(pal: &super::super::style::Palette) -> Style {
    pal.fg(TokenId::TextPrimary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::i18n::Lang;
    use crate::theme::{self, ColorDepth};
    use crate::tui::input::KeyMap;
    use crate::tui::layout::LayoutOpts;
    use crate::tui::model::ModelInit;
    use crate::tui::overlay::ConfirmState;
    use crate::tui::style::{Glyphs, Palette};
    use ratatui::style::Color;
    use std::time::Instant;

    fn test_model(lang: Lang) -> Model {
        let cfg = Config::default();
        let resolved = theme::resolve(&cfg.theme, &cfg.theme_auto_dark, &cfg.theme_auto_light, true, None);
        let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
        let glyphs = Glyphs::resolve(cfg.ui.icons, true);
        let keymap = KeyMap::from_config(&cfg);
        let bands = cfg.graphics.spectrum_bands as usize;
        let animations = cfg.ui.effective_animations() != crate::config::AnimationMode::Off;
        Model::new(ModelInit {
            cfg,
            lang,
            session: "test".into(),
            palette,
            glyphs,
            keymap,
            theme_name: resolved.name,
            theme_source: resolved.source,
            theme_warnings: resolved.warnings,
            animations,
            spectrum_bands: bands,
            themes: vec!["midnight".into(), "amber".into()],
            caps: crate::term::Caps::default(),
            background: None,
        })
    }

    fn layout_for(cols: u16, rows: u16) -> Layout {
        Layout::compute(cols, rows, 16, LayoutOpts::default())
    }

    fn qr_grid_from_payload(url: &str) -> QrGrid {
        let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M).expect("qr code");
        let width = code.width();
        let modules = code
            .to_colors()
            .into_iter()
            .map(|c| c == qrcode::types::Color::Dark)
            .collect();
        QrGrid { width, height: width, modules }
    }

    #[test]
    fn qr_fit_picks_quiet_zone_and_chrome_per_terminal_size() {
        let mut login = LoginState::new();
        login.qr_phase = QrPhase::WaitingScan;
        login.qr_grid = Some(online::demo_qr_grid());
        let mut model = test_model(Lang::Cn);
        model.open_overlay(Overlay::Login(login.clone()), Instant::now());
        for (cols, rows, chrome, quiet) in [
            (132u16, 44u16, LoginChrome::Full, 4usize),
            (110, 30, LoginChrome::Full, 4),
            (80, 24, LoginChrome::Compact, 2),
        ] {
            let layout = layout_for(cols, rows);
            let overlay = Overlay::Login(login.clone());
            let rect = modal_rect(&model, &layout, &overlay);
            let fit = fit_login_qr(&login, rect).unwrap_or_else(|| panic!("{cols}x{rows}: QR must fit"));
            assert_eq!((fit.chrome, fit.quiet), (chrome, quiet), "{cols}x{rows}");
            let (qr_cols, qr_rows) = online::qr_exact_size(login.qr_grid.as_ref().unwrap(), quiet);
            assert_eq!((fit.qr_cols as usize, fit.qr_rows as usize), (qr_cols, qr_rows), "{cols}x{rows}");
            let content = login_content_rect(&model, rect);
            // QR + 2-column gap + readable text stay strictly inside content, never borders.
            assert!(content.x + fit.qr_cols + LOGIN_QR_GAP + LOGIN_QR_TEXT_MIN <= content.x + content.width);
            assert!(content.y + fit.qr_rows <= content.y + content.height);
            assert!(content.x > rect.x && content.x + fit.qr_cols < rect.x + rect.width - 1);
            assert!(content.y > rect.y && content.y + fit.qr_rows <= rect.y + rect.height - 1);
        }
        // Too small for the complete code + quiet zone + readable chrome.
        for (cols, rows) in [(60u16, 20u16), (46, 12), (50, 24), (40, 30)] {
            let layout = layout_for(cols, rows);
            let overlay = Overlay::Login(login.clone());
            let rect = modal_rect(&model, &layout, &overlay);
            assert!(fit_login_qr(&login, rect).is_none(), "{cols}x{rows}: no partial/tiny QR");
        }
    }

    #[test]
    fn qr_fit_respects_tab_and_phase() {
        // No overlay pushed: modal_rect/fit_login_qr only need palette + size.
        let model = test_model(Lang::Cn);
        let layout = layout_for(132, 44);
        for phase in [QrPhase::WaitingScan, QrPhase::WaitingConfirm, QrPhase::Expired, QrPhase::Done] {
            let mut login = LoginState::new();
            login.qr_grid = Some(online::demo_qr_grid());
            login.qr_phase = phase;
            let overlay = Overlay::Login(login.clone());
            let rect = modal_rect(&model, &layout, &overlay);
            assert!(fit_login_qr(&login, rect).is_some(), "{phase:?} keeps showing the code");
        }
        for phase in [QrPhase::Idle, QrPhase::Loading, QrPhase::Error] {
            let mut login = LoginState::new();
            // A stale matrix must not be drawn in non-visible phases.
            login.qr_grid = Some(online::demo_qr_grid());
            login.qr_phase = phase;
            let overlay = Overlay::Login(login.clone());
            let rect = modal_rect(&model, &layout, &overlay);
            assert!(fit_login_qr(&login, rect).is_none(), "{phase:?} draws no code");
        }
        for tab in 1..4usize {
            let mut login = LoginState::new();
            login.tab = tab;
            login.qr_grid = Some(online::demo_qr_grid());
            login.qr_phase = QrPhase::WaitingScan;
            let overlay = Overlay::Login(login.clone());
            let rect = modal_rect(&model, &layout, &overlay);
            assert!(fit_login_qr(&login, rect).is_none(), "tab {tab} is not the QR tab");
            // Non-QR tabs keep the breakpoint table (74x28 at 132x44).
            assert_eq!((rect.width, rect.height), (74, 28), "tab {tab}");
        }
    }

    #[test]
    fn real_37_module_qr_uses_tight_chrome_at_80x24() {
        let grid = qr_grid_from_payload(
            "https://music.163.com/login?codekey=9e19c5d0-1234-4abc-9def-0123456789ab",
        );
        assert_eq!((grid.width, grid.height), (37, 37), "NetEase-style URL encodes to a 37x37 matrix");
        let mut login = LoginState::new();
        login.qr_phase = QrPhase::WaitingScan;
        login.qr_grid = Some(grid);
        let model = test_model(Lang::Cn);
        // 80x24: only the Tight tier (title + tabs on one row, no chip row) fits.
        let rect = modal_rect(&model, &layout_for(80, 24), &Overlay::Login(login.clone()));
        let fit = fit_login_qr(&login, rect).expect("37-module code fits 80x24");
        assert_eq!((fit.chrome, fit.quiet), (LoginChrome::Tight, 2));
        assert_eq!((fit.qr_cols, fit.qr_rows), (41, 21));
        assert_eq!(rect, Rect::new(1, 0, 78, 24));
        // 132x44 and 110x30 keep the full chrome and the preferred quiet zone.
        for (cols, rows) in [(132u16, 44u16), (110, 30)] {
            let rect = modal_rect(&model, &layout_for(cols, rows), &Overlay::Login(login.clone()));
            let fit = fit_login_qr(&login, rect).expect("fits");
            assert_eq!((fit.chrome, fit.quiet), (LoginChrome::Full, 4), "{cols}x{rows}");
            assert!(rect.height <= rows && rect.width <= cols, "{cols}x{rows}: inside terminal");
        }
        // 60x20 cannot hold 21 QR rows + borders + tabs: hint instead.
        let rect = modal_rect(&model, &layout_for(60, 20), &Overlay::Login(login.clone()));
        assert!(fit_login_qr(&login, rect).is_none());
    }

    #[test]
    fn tight_login_geometry_keeps_title_tabs_and_content_inside_panel() {
        let grid = qr_grid_from_payload(
            "https://music.163.com/login?codekey=9e19c5d0-1234-4abc-9def-0123456789ab",
        );
        let mut login = LoginState::new();
        login.qr_phase = QrPhase::WaitingScan;
        login.qr_grid = Some(grid);
        let mut model = test_model(Lang::Cn);
        model.open_overlay(Overlay::Login(login.clone()), Instant::now());
        let layout = layout_for(80, 24);
        let overlay = model.overlays.top().unwrap().clone();
        let rect = modal_rect(&model, &layout, &overlay);
        assert_eq!(login_chrome(&model, rect), LoginChrome::Tight);
        let content = login_content_rect(&model, rect);
        assert_eq!(content, Rect::new(rect.x + 2, rect.y + 2, 74, 21));
        assert_eq!(content.y + content.height, rect.y + rect.height - 1);
        let title_w = text::width(&login_title(model.lang)) as u16;
        let tabs = login_tab_rects(&model, rect);
        assert_eq!(tabs.len(), 4, "all four login tabs remain available");
        for (tab, chip) in tabs {
            assert_eq!(chip.y, rect.y + 1, "tab {tab} shares the title row");
            assert!(chip.x >= rect.x + 2 + title_w + 1, "tab {tab} does not overlap the title");
            assert!(chip.x + chip.width <= rect.x + rect.width - 1, "tab {tab} stays inside the border");
        }
        assert!(login_chip_rects(&model, rect, &login).is_empty(), "Tight has no chip row");
    }

    #[test]
    fn non_qr_login_geometry_stays_on_the_breakpoint_table() {
        let mut login = LoginState::new();
        login.tab = 1;
        let mut model = test_model(Lang::Cn);
        model.open_overlay(Overlay::Login(login), Instant::now());
        let overlay = model.overlays.top().unwrap().clone();
        // 60x20 -> C class: default table 56x18, Full chrome (content y+5 .. h-2).
        let layout = layout_for(60, 20);
        let rect = modal_rect(&model, &layout, &overlay);
        assert_eq!(rect, layout.centered(56, 18));
        let content = login_content_rect(&model, rect);
        assert_eq!(content, Rect::new(rect.x + 2, rect.y + 5, rect.width - 4, rect.height - 7));
        for (_, chip) in login_tab_rects(&model, rect) {
            assert_eq!(chip.y, rect.y + 3);
        }
        // 46x12 -> XS class: default table 44x10, Dense chrome (content y+4 .. h-2).
        let layout = layout_for(46, 12);
        let rect = modal_rect(&model, &layout, &overlay);
        assert_eq!(rect, layout.centered(44, 10));
        let content = login_content_rect(&model, rect);
        assert_eq!(content, Rect::new(rect.x + 2, rect.y + 4, rect.width - 4, rect.height - 6));
    }

    #[test]
    fn prepare_modal_keeps_dimmed_underlay_and_protects_borders_from_wide_glyphs() {
        let (cols, rows) = (100u16, 30u16);
        let model = test_model(Lang::Cn);
        let layout = layout_for(cols, rows);
        let overlay = Overlay::Palette { query: String::new(), sel: 0, category: 0, scroll: 0 };
        let rect = modal_rect(&model, &layout, &overlay);
        assert_eq!((rect.x, rect.y), (12, 3));
        let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
        for y in 0..rows {
            for x in 0..cols {
                buf[(x, y)].set_symbol(".");
            }
        }
        buf[(0, 0)].set_symbol("A");
        buf[(cols - 1, rows - 1)].set_symbol("B");
        // Wide CJK headers placed right before the left border column, on the
        // corner rows and on interior rows (the H-1 swallowing scenario).
        for offset in [0u16, 1, 3, rect.height - 1] {
            buf.set_stringn(rect.x - 1, rect.y + offset, "汉", 2, Style::default());
        }
        // A wide char well outside the 1-cell halo must stay untouched.
        buf.set_stringn(1, rect.y + 3, "中", 2, Style::default());
        let far_symbol = buf[(1, rect.y + 3)].symbol().to_string();

        let got = prepare_modal(&mut buf, &model, &layout, &overlay);
        assert_eq!(got, rect);

        // Borders complete, and every wide head in the left halo was narrowed so
        // ratatui's diff can no longer skip the border cell.
        assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭");
        assert_eq!(buf[(rect.x + rect.width - 1, rect.y)].symbol(), "╮");
        assert_eq!(buf[(rect.x, rect.y + rect.height - 1)].symbol(), "╰");
        assert_eq!(buf[(rect.x + rect.width - 1, rect.y + rect.height - 1)].symbol(), "╯");
        for offset in [0u16, 1, 3, rect.height - 1] {
            let y = rect.y + offset;
            let halo = &buf[(rect.x - 1, y)];
            assert_eq!(halo.symbol(), " ", "wide head before the left border must be cleared (row +{offset})");
            assert_eq!(text::width(halo.symbol()), 1, "halo cell must be narrow (row +{offset})");
            let want = if offset == 0 { "╭" } else if offset == rect.height - 1 { "╰" } else { "│" };
            assert_eq!(buf[(rect.x, y)].symbol(), want, "left border cell (row +{offset})");
        }
        for y in rect.y..(rect.y + rect.height) {
            let want = if y == rect.y {
                "╮"
            } else if y == rect.y + rect.height - 1 {
                "╯"
            } else {
                "│"
            };
            assert_eq!(buf[(rect.x + rect.width - 1, y)].symbol(), want, "right border at y={y}");
        }
        for x in (rect.x + 1)..(rect.x + rect.width - 1) {
            assert_eq!(buf[(x, rect.y)].symbol(), "─", "top border gap at x={x}");
            assert_eq!(buf[(x, rect.y + rect.height - 1)].symbol(), "─", "bottom border gap at x={x}");
        }
        // Narrow underlay glyphs and wide glyphs outside the halo survive; the
        // scrim only dims them instead of wiping the window.
        assert_eq!(buf[(0, 0)].symbol(), "A");
        assert_eq!(buf[(cols - 1, rows - 1)].symbol(), "B");
        assert_eq!(buf[(1, rect.y + 3)].symbol(), far_symbol);
        assert!(buf[(0, 0)].modifier.contains(Modifier::DIM), "underlay must be dimmed");
        let scrim_bg = model.palette.color(TokenId::BgScrim).expect("scrim colour");
        assert_eq!(buf[(0, 0)].bg, scrim_bg);
        assert_eq!(buf[(5, 5)].symbol(), ".", "underlay far from the panel keeps its glyphs");
        // Panel interior is an opaque blank surface, not the dimmed scrim.
        let panel_bg = model.palette.color(TokenId::BgBase).expect("base colour");
        assert_eq!(buf[(rect.x + 1, rect.y + 1)].symbol(), " ");
        assert_eq!(buf[(rect.x + 1, rect.y + 1)].bg, panel_bg);
        assert!(!buf[(rect.x + 1, rect.y + 1)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn prepare_modal_keeps_kitty_backdrop_cells_transparent() {
        let (cols, rows) = (80u16, 24u16);
        let mut model = test_model(Lang::Cn);
        model.background_image_active = true;
        let layout = layout_for(cols, rows);
        let overlay = Overlay::Confirm(ConfirmState {
            title: "清空队列".into(),
            body: vec!["清空后当前播放会停止，此操作不可撤销。".into()],
            action: ConfirmAction::ClearQueue,
        });
        let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
        buf[(0, 0)].set_symbol("R");
        let rect = prepare_modal(&mut buf, &model, &layout, &overlay);
        // With a Kitty negative-z backdrop active the scrim must not paint an
        // opaque bg over the image, but still dims the surviving glyph.
        assert_eq!(buf[(0, 0)].symbol(), "R");
        assert_eq!(buf[(0, 0)].bg, Color::Reset);
        assert!(buf[(0, 0)].modifier.contains(Modifier::DIM));
        // The panel itself is still solid.
        let panel_bg = model.palette.color(TokenId::BgBase).expect("base colour");
        assert_eq!(buf[(rect.x + 1, rect.y + 1)].symbol(), " ");
        assert_eq!(buf[(rect.x + 1, rect.y + 1)].bg, panel_bg);
        assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭");
    }

    #[test]
    fn toast_is_suppressed_while_a_modal_is_open() {
        let (cols, rows) = (80u16, 24u16);
        let mut model = test_model(Lang::Cn);
        let layout = layout_for(cols, rows);
        let cover = crate::tui::cover::CoverEngine::new(
            crate::graphics::Protocol::Off,
            16,
            32,
            &model.cfg.graphics,
            &crate::term::Caps::default(),
        );
        let now = Instant::now();
        model.push_toast(crate::daemon::NoticeKind::Info, "保存成功", now);
        let ctx = super::super::DrawCtx { layout: &layout, cover: &cover, now };
        let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
        draw_toast(&mut buf, &model, &ctx);
        let painted: String = (0..rows)
            .flat_map(|y| (0..cols).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect::<Vec<_>>()
            .join("");
        assert!(painted.contains("保"), "toast should paint when no modal is open");

        // Push any modal (the login QR case in particular): the toast at rows-2
        // must not overwrite the modal's bottom rows / border.
        model.open_overlay(Overlay::Login(LoginState::new()), now);
        let mut buf2 = Buffer::empty(Rect::new(0, 0, cols, rows));
        draw_toast(&mut buf2, &model, &ctx);
        for y in 0..rows {
            for x in 0..cols {
                assert_eq!(buf2[(x, y)].symbol(), " ", "toast leaked onto modal cell ({x},{y})");
            }
        }
    }

    #[test]
    fn login_title_hint_never_overlaps_in_xs_english() {
        let mut login = LoginState::new();
        login.qr_phase = QrPhase::WaitingScan;
        let model = test_model(Lang::En);

        let compact_row = |cols: u16, rows: u16| -> String {
            let layout = layout_for(cols, rows);
            let rect = modal_rect(&model, &layout, &Overlay::Login(login.clone()));
            let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
            crate::tui::draw::online::draw_login_modal(&mut buf, &model, rect, &login);
            let y = rect.y + 1;
            (rect.x + 2..rect.x + rect.width - 2)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect()
        };

        // 46x12 (XS, 44-col modal): full title survives, the "4 ways · m switch"
        // hint is dropped instead of overwriting "Music".
        let xs = compact_row(46, 12);
        assert!(xs.contains("Signin·NetEaseMusic"), "full title missing: {xs:?}");
        assert!(!xs.contains("4ways"), "hint overlapped the title: {xs:?}");

        // 110x30 has room for both.
        let full = compact_row(110, 30);
        assert!(full.contains("Signin·NetEaseMusic"), "full title missing: {full:?}");
        assert!(full.contains("4ways·mswitch"), "hint missing on wide window: {full:?}");
    }
}
