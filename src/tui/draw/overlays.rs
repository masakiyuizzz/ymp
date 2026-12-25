//! Overlay rendering (design §4.12-§4.19, §6.7).
//!
//! Layer order inside this module: dimmed backdrop (never an opaque full-body
//! fill), overlays (bottom to top), toast. Panels paint an opaque `bg.elevated`
//! background before writing any glyph so text stays readable and Kitty
//! negative-z cover art is covered by the panel itself; the surrounding UI
//! stays visible underneath (only dimmed).

use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::Frame;

use crate::config::ToastPosition;
use crate::daemon::NoticeKind;
use crate::theme::TokenId;

use super::super::help;
use super::super::layout::Layout;
use super::super::model::Model;
use super::super::overlay::{
    drawer_rect, intersects, menu_rect, modal_rect, palette_rect, playlist_rect, save_modal_rect,
    with_margin, DrawerKind, MenuAction, Overlay,
};
use super::super::palette as palette_model;
use super::super::strings::tr;
use super::super::text;
use super::{bold, clear, fill, put, queue, stage, DrawCtx, Row};

// ---- geometry -------------------------------------------------------------

/// Rectangle one overlay occupies inside the body area.
pub fn rect_for(overlay: &Overlay, area: Rect) -> Rect {
    match overlay {
        Overlay::PlaylistOpen { .. } => playlist_rect(area),
        Overlay::Palette { .. } => palette_rect(area),
        Overlay::PlaylistSave { .. } => save_modal_rect(area),
        Overlay::Drawer { .. } => drawer_rect(area),
        Overlay::Menu { .. } => menu_rect(area),
        _ => modal_rect(area),
    }
}

/// Content rectangle of a panel below its border and title row.
pub fn modal_content_rect(rect: Rect) -> Rect {
    Rect::new(
        rect.x.saturating_add(1),
        rect.y.saturating_add(2),
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(3),
    )
}

/// Command-palette item list area (below the query and category rows).
pub fn palette_items_area(rect: Rect) -> Rect {
    let content = modal_content_rect(rect);
    Rect::new(
        content.x,
        content.y.saturating_add(2),
        content.width,
        content.height.saturating_sub(2),
    )
}

/// Clickable category tab rectangles inside the command palette: one padded
/// ` label ` target per category, shared by drawing and mouse hit-testing.
pub fn palette_category_rects(model: &Model, rect: Rect) -> Vec<(Rect, usize)> {
    let content = modal_content_rect(rect);
    if content.width == 0 || content.height < 2 {
        return Vec::new();
    }
    let y = content.y.saturating_add(1);
    let end = content.x + content.width;
    let mut x = content.x;
    let mut out = Vec::new();
    for index in 0..palette_model::CATEGORIES.len() {
        if x >= end {
            break;
        }
        let label = palette_model::category_label(index, model.lang);
        let width = (text::width(label) as u16 + 2).min(end - x).max(1);
        out.push((Rect::new(x, y, width, 1), index));
        x = x.saturating_add(width).saturating_add(1);
    }
    out
}

/// Row rectangles of the quick menu for a given scroll position.
pub fn menu_row_rects(rect: Rect, scroll: usize, sel: usize, total: usize) -> Vec<(Rect, usize)> {
    let content = modal_content_rect(rect);
    let visible = content.height as usize;
    if visible == 0 || content.width == 0 || total == 0 {
        return Vec::new();
    }
    let start = selection_window(scroll, sel, visible, total);
    let mut out = Vec::new();
    for offset in 0..visible {
        let index = start + offset;
        if index >= total {
            break;
        }
        let y = content.y + offset as u16;
        out.push((Rect::new(content.x, y, content.width, 1), index));
    }
    out
}

/// First visible index of a scrolling selection list. `scroll` is the stored
/// window top; it only moves when the selection leaves the visible window, so
/// clicking a row never shifts the window under the pointer (important for
/// double-clicks). Shared by drawing and click hit-testing.
pub fn selection_window(scroll: usize, selected: usize, visible: usize, total: usize) -> usize {
    if total == 0 || visible == 0 {
        return 0;
    }
    let selected = selected.min(total - 1);
    let max_start = total.saturating_sub(visible);
    let mut start = scroll.min(max_start);
    if selected < start {
        start = selected;
    }
    if selected >= start + visible {
        start = selected + 1 - visible;
    }
    start.min(max_start)
}

/// Playlist popover split: (content, left list, right detail, hint row).
pub fn playlist_geometry(rect: Rect) -> (Rect, Rect, Rect, Rect) {
    let content = modal_content_rect(rect);
    let body_h = content.height.saturating_sub(1);
    let left_w = (content.width / 3)
        .clamp(12, 28)
        .min(content.width.saturating_sub(4));
    let left = Rect::new(content.x, content.y, left_w, body_h);
    let right = Rect::new(
        content.x.saturating_add(left_w).saturating_add(1),
        content.y,
        content.width.saturating_sub(left_w.saturating_add(1)),
        body_h,
    );
    let hint = Rect::new(
        content.x,
        content.y.saturating_add(body_h),
        content.width,
        if content.height > 0 { 1 } else { 0 },
    );
    (content, left, right, hint)
}

/// Fixed rows of the `open_dir` modal: input, hint, error, then candidates.
pub fn open_dir_candidates_area(rect: Rect) -> Rect {
    let content = modal_content_rect(rect);
    // Rows: [0] input, [1..h-2] candidates, [h-2] error, [h-1] hint buttons.
    let top = content.y.saturating_add(1);
    let bottom = content
        .y
        .saturating_add(content.height.saturating_sub(2));
    let height = bottom.saturating_sub(top);
    Rect::new(content.x, top, content.width, height)
}

/// Second content row of `PlaylistSave` (the source checkbox).
pub fn playlist_save_checkbox_rect(rect: Rect) -> Rect {
    let content = modal_content_rect(rect);
    Rect::new(
        content.x,
        content.y.saturating_add(1),
        content.width,
        if content.height > 1 { 1 } else { 0 },
    )
}

/// Cover rectangle used by the narrow-tier cover drawer.
pub fn drawer_cover_rect(area: Rect) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let width = 32.min(area.width.saturating_sub(2)).max(1);
    let height = 16.min(area.height.saturating_sub(2)).max(1);
    Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + 1.min(area.height.saturating_sub(1)),
        width,
        height,
    )
}

fn shift(rect: Rect, offset: u16, area: Rect) -> Rect {
    if offset == 0 || rect.height == 0 || area.height == 0 {
        return rect;
    }
    let bottom = area.y + area.height;
    let wanted = rect.y.saturating_add(offset);
    let latest = bottom.saturating_sub(rect.height).max(area.y);
    Rect::new(rect.x, wanted.min(latest).max(area.y), rect.width, rect.height)
}

/// Where an overlay is actually painted this frame (animation offset applied).
pub fn placed_rect(model: &Model, overlay: &Overlay, area: Rect, now: Instant) -> Rect {
    let offset = model.anim.overlay_offset(now);
    shift(rect_for(overlay, area), offset, area)
}

fn toast_rect(model: &Model, area: Rect, now: Instant) -> Option<Rect> {
    model.active_toast(now)?;
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let width = 64.min(area.width).max(1);
    let offset = model.anim.toast_offset(now).min(area.height.saturating_sub(1));
    let y = match model.cfg.ui.toast_position {
        ToastPosition::Top => area.y + offset,
        ToastPosition::Bottom => area.y + area.height.saturating_sub(1) - offset,
    };
    Some(Rect::new(area.x + (area.width - width) / 2, y, width, 1))
}

/// Every rectangle an overlay or the toast covers this frame.
pub fn blocking_rects(model: &Model, layout: &Layout, now: Instant) -> Vec<Rect> {
    let area = layout.overlay_area();
    let mut out: Vec<Rect> = Vec::new();
    if area.width == 0 || area.height == 0 {
        return out;
    }
    for overlay in model.overlays.items() {
        out.push(placed_rect(model, overlay, area, now));
    }
    if let Some(rect) = toast_rect(model, area, now) {
        out.push(rect);
    }
    out
}

/// Plan B / C: the image sits above the text layer, so it must be removed
/// whenever an overlay or the toast intersects the cover rectangle
/// (design §6.6).
pub fn hides_cover(model: &Model, layout: &Layout, now: Instant) -> bool {
    let Some(cover) = layout.cover else {
        return false;
    };
    let grown = with_margin(cover);
    blocking_rects(model, layout, now)
        .iter()
        .any(|rect| intersects(grown, *rect))
}

// ---- hint buttons ---------------------------------------------------------

/// Actions reachable by clicking the modal's hint bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayButton {
    Save,
    ToggleSource,
    Cancel,
    Apply,
    Play,
    Delete,
    Close,
    Quit,
}

/// One clickable hint-bar button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintButton {
    pub rect: Rect,
    pub label: String,
    pub action: OverlayButton,
    pub token: TokenId,
}

fn playlist_open_specs(model: &Model, confirm_delete: bool) -> Vec<(String, OverlayButton, TokenId)> {
    let lang = model.lang;
    if confirm_delete {
        vec![
            (
                tr(lang, "再按一次删除键确认删除", "press delete again to confirm").to_string(),
                OverlayButton::Delete,
                TokenId::StateDanger,
            ),
            (
                tr(lang, "[esc] 取消", "[esc] cancel").to_string(),
                OverlayButton::Cancel,
                TokenId::HintKey,
            ),
        ]
    } else {
        vec![
            (
                tr(lang, "[enter] 播放", "[enter] play").to_string(),
                OverlayButton::Play,
                TokenId::HintKey,
            ),
            (
                tr(lang, "[delete] 删除", "[delete] remove").to_string(),
                OverlayButton::Delete,
                TokenId::HintKey,
            ),
            (
                tr(lang, "[esc] 关闭", "[esc] close").to_string(),
                OverlayButton::Cancel,
                TokenId::HintKey,
            ),
        ]
    }
}

fn hint_specs(model: &Model, overlay: &Overlay) -> Vec<(String, OverlayButton, TokenId)> {
    let lang = model.lang;
    match overlay {
        Overlay::PlaylistSave { .. } => vec![
            (
                tr(lang, "[enter] 保存", "[enter] save").to_string(),
                OverlayButton::Save,
                TokenId::HintKey,
            ),
            (
                tr(lang, "[tab] 切换来源", "[tab] source").to_string(),
                OverlayButton::ToggleSource,
                TokenId::HintKey,
            ),
            (
                tr(lang, "[esc] 取消", "[esc] cancel").to_string(),
                OverlayButton::Cancel,
                TokenId::HintKey,
            ),
        ],
        Overlay::OpenDir { .. } => vec![
            (
                tr(lang, "[enter] 应用", "[enter] apply").to_string(),
                OverlayButton::Apply,
                TokenId::HintKey,
            ),
            (
                tr(lang, "[esc] 取消", "[esc] cancel").to_string(),
                OverlayButton::Cancel,
                TokenId::HintKey,
            ),
        ],
        Overlay::Error { .. } => vec![(
            tr(lang, "[enter] / [esc] 关闭", "[enter] / [esc] close").to_string(),
            OverlayButton::Close,
            TokenId::HintKey,
        )],
        Overlay::SessionEnded { .. } => vec![(
            tr(lang, "[q] / [enter] 退出", "[q] / [enter] quit").to_string(),
            OverlayButton::Quit,
            TokenId::HintKey,
        )],
        Overlay::PlaylistOpen { confirm_delete, .. } => {
            playlist_open_specs(model, *confirm_delete)
        }
        _ => Vec::new(),
    }
}

/// Bottom content row reserved for hint buttons.
pub fn hint_row_rect(rect: Rect) -> Rect {
    let content = modal_content_rect(rect);
    if content.height == 0 || content.width == 0 {
        return Rect::default();
    }
    Rect::new(content.x, content.y + content.height - 1, content.width, 1)
}

fn layout_hint_buttons(row: Rect, specs: &[(String, OverlayButton, TokenId)]) -> Vec<HintButton> {
    let mut out: Vec<HintButton> = Vec::new();
    if row.width == 0 || row.height == 0 {
        return out;
    }
    let end = row.x + row.width;
    let mut x = row.x;
    for (label, action, token) in specs {
        if x >= end {
            break;
        }
        let full = text::width(label) as u16;
        let width = full.min(end - x);
        out.push(HintButton {
            rect: Rect::new(x, row.y, width, 1),
            label: label.clone(),
            action: *action,
            token: *token,
        });
        x = x.saturating_add(full).saturating_add(3);
    }
    out
}

/// Clickable hint-bar buttons for an overlay (used by mouse routing and tests).
pub fn hint_buttons(model: &Model, overlay: &Overlay, rect: Rect) -> Vec<HintButton> {
    let specs = hint_specs(model, overlay);
    layout_hint_buttons(hint_row_rect(rect), &specs)
}

fn render_hint_specs(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    specs: &[(String, OverlayButton, TokenId)],
) {
    let row = hint_row_rect(rect);
    if row.width == 0 || row.height == 0 || specs.is_empty() {
        return;
    }
    let buttons = layout_hint_buttons(row, specs);
    let pal = &model.palette;
    let mut line = Row::new();
    let mut used = 0usize;
    for button in &buttons {
        let offset = (button.rect.x - row.x) as usize;
        if offset > used {
            line = line.spaces(offset - used);
            used = offset;
        }
        let avail = (row.x + row.width - button.rect.x) as usize;
        let piece = text::truncate(&button.label, avail);
        used += text::width(&piece);
        line = line.span(ratatui::text::Span::styled(piece, pal.fg(button.token)));
    }
    put(frame, row, line.finish(row.width as usize));
}

// ---- writing helpers ------------------------------------------------------

/// Vertical cursor over a column of rows.
struct Cursor {
    rect: Rect,
    y: u16,
}

impl Cursor {
    fn new(rect: Rect) -> Self {
        Self { rect, y: rect.y }
    }

    fn room(&self) -> u16 {
        (self.rect.y + self.rect.height).saturating_sub(self.y)
    }

    fn peek(&self) -> Option<Rect> {
        if self.room() == 0 || self.rect.width == 0 {
            None
        } else {
            Some(Rect::new(self.rect.x, self.y, self.rect.width, 1))
        }
    }

    fn next(&mut self) -> Option<Rect> {
        let rect = self.peek()?;
        self.y += 1;
        Some(rect)
    }
}

fn emit(frame: &mut Frame, cursor: &mut Cursor, row: Row) -> bool {
    match cursor.next() {
        Some(rect) => {
            put(frame, rect, row.finish(rect.width as usize));
            true
        }
        None => false,
    }
}

fn blank(frame: &mut Frame, cursor: &mut Cursor) {
    let _ = emit(frame, cursor, Row::new());
}

/// Opaque panel with a rounded border and a title tag; returns the content
/// rectangle below the title.
pub(super) fn panel(frame: &mut Frame, model: &Model, rect: Rect, title: &str) -> Rect {
    let pal = &model.palette;
    clear(frame, rect);
    fill(frame, rect, pal.bg(TokenId::BgElevated));
    if rect.width < 3 || rect.height < 3 {
        return Rect::new(
            rect.x,
            rect.y,
            rect.width.saturating_sub(2),
            rect.height.saturating_sub(2),
        );
    }
    let glyphs = model.glyphs;
    let border = pal.fg(TokenId::BorderStrong);
    let width = rect.width as usize;
    let inner_width = width - 2;
    let top = Row::new()
        .text(glyphs.modal_tl(), border, 1)
        .text(&glyphs.hline().repeat(inner_width), border, inner_width)
        .text(glyphs.modal_tr(), border, 1)
        .finish(width);
    put(frame, Rect::new(rect.x, rect.y, rect.width, 1), top);
    let bottom = Row::new()
        .text(glyphs.modal_bl(), border, 1)
        .text(&glyphs.hline().repeat(inner_width), border, inner_width)
        .text(glyphs.modal_br(), border, 1)
        .finish(width);
    put(
        frame,
        Rect::new(rect.x, rect.y + rect.height - 1, rect.width, 1),
        bottom,
    );
    for row in 1..rect.height - 1 {
        let y = rect.y + row;
        put(
            frame,
            Rect::new(rect.x, y, 1, 1),
            Row::new().text(glyphs.vline(), border, 1).finish(1),
        );
        put(
            frame,
            Rect::new(rect.x + rect.width - 1, y, 1, 1),
            Row::new().text(glyphs.vline(), border, 1).finish(1),
        );
    }
    let inner = Rect::new(rect.x + 1, rect.y + 1, rect.width - 2, rect.height - 2);
    if title.is_empty() || inner.height == 0 {
        return inner;
    }
    let row = Row::new()
        .tag(pal, title, TokenId::AccentPrimary)
        .finish(inner.width as usize);
    put(frame, Rect::new(inner.x, inner.y, inner.width, 1), row);
    Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1)
}

// ---- help -----------------------------------------------------------------

/// Every help line, in display order (design §4.14).
pub fn help_lines(model: &Model) -> Vec<Row> {
    let pal = &model.palette;
    let lang = model.lang;
    let groups = help::build(model);
    let key_width = groups
        .iter()
        .flat_map(|group| group.entries.iter())
        .map(|entry| text::width(&entry.keys))
        .max()
        .unwrap_or(8)
        .clamp(4, 24);
    let mut out: Vec<Row> = Vec::new();
    for group in groups {
        out.push(Row::new().text(group.title, bold(pal.fg(TokenId::AccentSecondary)), 40));
        for entry in group.entries {
            let style = if entry.bound {
                pal.fg(TokenId::TextPrimary)
            } else {
                pal.fg(TokenId::TextMuted)
            };
            out.push(
                Row::new()
                    .spaces(2)
                    .text(
                        &text::fit_left(&entry.keys, key_width),
                        pal.fg(TokenId::HintKey),
                        key_width,
                    )
                    .spaces(2)
                    .text(entry.label, style, 40),
            );
        }
        out.push(Row::new());
    }
    out.push(Row::new().text(
        tr(lang, "路径", "paths"),
        bold(pal.fg(TokenId::AccentSecondary)),
        40,
    ));
    for (label, value) in help::path_block(lang) {
        out.push(
            Row::new()
                .spaces(2)
                .text(label, pal.fg(TokenId::TextSecondary), 10)
                .spaces(1)
                .text(value, pal.fg(TokenId::TextMuted), 60),
        );
    }
    out
}

/// Total number of help lines (used to clamp the scroll offset).
pub fn help_line_count(model: &Model) -> usize {
    help_lines(model).len()
}

/// Visible help rows for the current terminal geometry.
pub fn help_visible_lines(layout: &Layout) -> usize {
    let rect = rect_for(&Overlay::Help { scroll: 0 }, layout.overlay_area());
    modal_content_rect(rect).height.max(1) as usize
}

/// Maximum help scroll offset for the current geometry.
pub fn help_max_scroll(model: &Model, layout: &Layout) -> usize {
    help_line_count(model).saturating_sub(help_visible_lines(layout))
}

fn draw_help(frame: &mut Frame, model: &Model, rect: Rect, scroll: usize) {
    let inner = panel(frame, model, rect, tr(model.lang, "按键帮助", "key help"));
    let lines = help_lines(model);
    let visible = inner.height as usize;
    let start = scroll.min(lines.len().saturating_sub(visible.max(1)));
    let mut cursor = Cursor::new(inner);
    for row in lines.into_iter().skip(start) {
        if !emit(frame, &mut cursor, row) {
            break;
        }
    }
}

// ---- terminal guide -------------------------------------------------------

fn draw_guide(frame: &mut Frame, model: &Model, rect: Rect) {
    let content = crate::guide::content(&model.caps, model.lang);
    let inner = panel(frame, model, rect, content.title);
    let pal = &model.palette;
    let width = inner.width as usize;
    let mut cursor = Cursor::new(inner);
    emit(
        frame,
        &mut cursor,
        Row::new().text(content.explanation, pal.fg(TokenId::TextPrimary), width),
    );
    blank(frame, &mut cursor);
    let detected = format!(
        "TERM={}  TERM_PROGRAM={}  kitty={}  iterm={}",
        content.term, content.term_program, content.kitty, content.iterm
    );
    emit(
        frame,
        &mut cursor,
        Row::new().text(&detected, pal.fg(TokenId::TextMuted), width),
    );
    blank(frame, &mut cursor);
    for terminal in content.terminals {
        emit(
            frame,
            &mut cursor,
            Row::new()
                .text(terminal.name, bold(pal.fg(TokenId::AccentPrimary)), 12)
                .spaces(1)
                .text(terminal.brew, pal.fg(TokenId::TextSecondary), width),
        );
        emit(
            frame,
            &mut cursor,
            Row::new()
                .spaces(2)
                .text(terminal.url, pal.fg(TokenId::TextMuted), width),
        );
    }
    for hint in content.tmux_hints {
        emit(
            frame,
            &mut cursor,
            Row::new()
                .text("$", pal.fg(TokenId::AccentSecondary), 2)
                .text(hint, pal.fg(TokenId::TextSecondary), width),
        );
    }
    if let Some(note) = content.tmux_note {
        emit(
            frame,
            &mut cursor,
            Row::new().text(note, pal.fg(TokenId::StateWarning), width),
        );
    }
    if let Some(note) = content.ssh_note {
        emit(
            frame,
            &mut cursor,
            Row::new().text(note, pal.fg(TokenId::StateWarning), width),
        );
    }
    blank(frame, &mut cursor);
    for (key, description) in content.actions {
        emit(
            frame,
            &mut cursor,
            Row::new()
                .text(&format!("[{key}]"), pal.fg(TokenId::HintKey), 10)
                .spaces(1)
                .text(description, pal.fg(TokenId::HintLabel), width),
        );
    }
}

// ---- playlists ------------------------------------------------------------

fn draw_playlist_open(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    playlists: &[crate::daemon::PlaylistInfo],
    sel: usize,
    detail: Option<&crate::daemon::PlaylistDetail>,
    confirm_delete: bool,
    detail_scroll: usize,
    list_scroll: usize,
) {
    let pal = &model.palette;
    let lang = model.lang;
    let _inner = panel(frame, model, rect, tr(lang, "播放列表", "playlists"));
    let (_content, left, right, _hint) = playlist_geometry(rect);
    if left.width < 4 || right.width < 4 || left.height == 0 {
        render_hint_specs(frame, model, rect, &playlist_open_specs(model, confirm_delete));
        return;
    }

    // Left list, scrolled so the selection stays visible.
    let mut list = Cursor::new(left);
    if playlists.is_empty() {
        emit(
            frame,
            &mut list,
            Row::new().text(
                tr(lang, "还没有播放列表", "no playlists yet"),
                pal.fg(TokenId::TextMuted),
                left.width as usize,
            ),
        );
    }
    let visible = left.height as usize;
    let start = selection_window(list_scroll, sel, visible, playlists.len());
    for (offset, item) in playlists.iter().enumerate().skip(start) {
        if list.room() == 0 {
            break;
        }
        let selected = offset == sel;
        if selected {
            if let Some(row_rect) = list.peek() {
                fill(frame, row_rect, pal.bg(TokenId::BgSelection));
            }
        }
        let name_style = if selected {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::TextPrimary)
        };
        let count_style = if selected {
            pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::TextMuted)
        };
        let row = Row::new()
            .text(
                &item.name,
                name_style,
                left.width.saturating_sub(6) as usize,
            )
            .spaces(1)
            .text(&format!("{}", item.entries), count_style, 5);
        emit(frame, &mut list, row);
    }

    // Right detail pane with its own scroll offset.
    let mut pane = Cursor::new(right);
    let pane_width = right.width as usize;
    match detail {
        Some(detail) => {
            emit(
                frame,
                &mut pane,
                Row::new().text(&detail.name, bold(pal.fg(TokenId::AccentPrimary)), pane_width),
            );
            let summary = format!(
                "{} · {} {}",
                detail.entries.len(),
                detail.missing,
                tr(lang, "缺失", "missing")
            );
            emit(
                frame,
                &mut pane,
                Row::new().text(&summary, pal.fg(TokenId::TextMuted), pane_width),
            );
            let visible_entries = right.height.saturating_sub(2) as usize;
            let max_scroll = detail.entries.len().saturating_sub(visible_entries);
            let scroll = detail_scroll.min(max_scroll);
            for entry in detail.entries.iter().skip(scroll) {
                if pane.room() == 0 {
                    break;
                }
                let label = entry.title.clone().unwrap_or_else(|| entry.path.clone());
                let style = if entry.exists {
                    pal.fg(TokenId::TextPrimary)
                } else {
                    pal.fg(TokenId::StateDanger)
                };
                emit(frame, &mut pane, Row::new().text(&label, style, pane_width));
            }
        }
        None => {
            emit(
                frame,
                &mut pane,
                Row::new().text(
                    tr(lang, "选择一个播放列表查看内容", "select a playlist"),
                    pal.fg(TokenId::TextMuted),
                    pane_width,
                ),
            );
        }
    }

    render_hint_specs(frame, model, rect, &playlist_open_specs(model, confirm_delete));
}

fn draw_playlist_save(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    name: &str,
    from_library: bool,
    error: Option<&str>,
    exists: bool,
) {
    let pal = &model.palette;
    let lang = model.lang;
    let inner = panel(frame, model, rect, tr(lang, "保存播放列表", "save playlist"));
    let width = inner.width as usize;
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(1),
    );
    let mut cursor = Cursor::new(body);
    emit(
        frame,
        &mut cursor,
        Row::new()
            .text(tr(lang, "名称", "name"), pal.fg(TokenId::TextSecondary), 8)
            .spaces(1)
            .text(
                &format!("{name}_"),
                bold(pal.fg(TokenId::TextPrimary)),
                width.saturating_sub(9),
            ),
    );
    let mark = if from_library { "[x]" } else { "[ ]" };
    emit(
        frame,
        &mut cursor,
        Row::new()
            .text(mark, pal.fg(TokenId::AccentSecondary), 4)
            .spaces(1)
            .text(
                tr(
                    lang,
                    "从整个曲库保存（否则保存当前队列）",
                    "save the whole library (otherwise the current queue)",
                ),
                pal.fg(TokenId::TextMuted),
                width,
            ),
    );
    if let Some(error) = error {
        emit(
            frame,
            &mut cursor,
            Row::new().text(error, pal.fg(TokenId::StateDanger), width),
        );
    }
    if exists {
        emit(
            frame,
            &mut cursor,
            Row::new().text(
                tr(
                    lang,
                    "同名播放列表已存在，再按一次回车覆盖",
                    "a playlist with this name exists; press enter again to overwrite",
                ),
                pal.fg(TokenId::StateWarning),
                width,
            ),
        );
    }
    let specs = hint_specs(
        model,
        &Overlay::PlaylistSave {
            name: String::new(),
            from_library,
            error: None,
            exists,
        },
    );
    render_hint_specs(frame, model, rect, &specs);
}

fn draw_open_dir(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    input: &str,
    error: Option<&str>,
    candidates: &[String],
    sel: usize,
    scroll: usize,
) {
    let pal = &model.palette;
    let lang = model.lang;
    let title = tr(lang, "曲库目录", "library folders");
    let inner = panel(frame, model, rect, title);
    let width = inner.width as usize;

    // Compact usage hint on the title row (keeps the whole content height for
    // the candidate list, which matters at 46x12).
    let tag_text = pal.tag_text(title, TokenId::AccentPrimary);
    let tag_w = text::width(&tag_text);
    if (inner.width as usize) > tag_w + 3 && modal_content_rect(rect).height >= 1 {
        let avail = inner.width as usize - tag_w - 2;
        let hint = tr(
            lang,
            "空格分隔多个目录 · ↑↓ 选候选 · tab 补全",
            "space-separated · ↑↓ candidates · tab completes",
        );
        put(
            frame,
            Rect::new(
                inner.x.saturating_add(tag_w as u16 + 2),
                inner.y.saturating_sub(1),
                avail as u16,
                1,
            ),
            Row::new().text(hint, pal.fg(TokenId::TextMuted), avail).finish(avail),
        );
    }

    let content = modal_content_rect(rect);
    if content.height > 0 && content.width > 0 {
        put(
            frame,
            Rect::new(content.x, content.y, content.width, 1),
            Row::new()
                .text(">", pal.fg(TokenId::AccentPrimary), 2)
                .text(
                    &format!("{input}_"),
                    bold(pal.fg(TokenId::TextPrimary)),
                    width.saturating_sub(2),
                )
                .finish(width),
        );
    }

    let area = open_dir_candidates_area(rect);
    if area.width > 0 && area.height > 0 {
        let mut list = Cursor::new(area);
        if candidates.is_empty() {
            if !input.trim().is_empty() {
                emit(
                    frame,
                    &mut list,
                    Row::new().text(
                        tr(lang, "没有匹配的目录候选", "no matching folders"),
                        pal.fg(TokenId::TextMuted),
                        area.width as usize,
                    ),
                );
            }
        } else {
            let visible = area.height as usize;
            let start = selection_window(scroll, sel, visible, candidates.len());
            for (index, candidate) in candidates.iter().enumerate().skip(start) {
                if list.room() == 0 {
                    break;
                }
                let selected = index == sel;
                if selected {
                    if let Some(row_rect) = list.peek() {
                        fill(frame, row_rect, pal.bg(TokenId::BgSelection));
                    }
                }
                let style = if selected {
                    pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
                } else {
                    pal.fg(TokenId::TextSecondary)
                };
                emit(
                    frame,
                    &mut list,
                    Row::new()
                        .spaces(2)
                        .text(
                            &text::truncate(candidate, area.width.saturating_sub(2) as usize),
                            style,
                            area.width as usize,
                        ),
                );
            }
        }
    }

    if let Some(error) = error {
        if content.height >= 2 && content.width > 0 {
            put(
                frame,
                Rect::new(
                    content.x,
                    content.y + content.height - 2,
                    content.width,
                    1,
                ),
                Row::new()
                    .text(error, pal.fg(TokenId::StateDanger), width)
                    .finish(width),
            );
        }
    }

    render_hint_specs(
        frame,
        model,
        rect,
        &hint_specs(
            model,
            &Overlay::OpenDir {
                input: String::new(),
                error: None,
                candidates: Vec::new(),
                sel: 0,
                scroll: 0,
            },
        ),
    );
}

// ---- command palette ------------------------------------------------------

fn draw_palette(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    query: &str,
    sel: usize,
    category: usize,
    scroll: usize,
) {
    let pal = &model.palette;
    let lang = model.lang;
    let inner = panel(frame, model, rect, tr(lang, "命令面板", "command palette"));
    let width = inner.width as usize;
    let mut cursor = Cursor::new(inner);
    emit(
        frame,
        &mut cursor,
        Row::new()
            .text(">", pal.fg(TokenId::AccentPrimary), 2)
            .text(
                &format!("{query}_"),
                bold(pal.fg(TokenId::TextPrimary)),
                width.saturating_sub(2),
            ),
    );
    // Category tabs: every tab has its own padded rect (selected = reversed
    // tag, others muted) so mouse clicks and Tab/Shift-Tab share one layout.
    for (tab_rect, index) in palette_category_rects(model, rect) {
        let label = palette_model::category_label(index, lang);
        let (piece, style) = if index == category {
            (
                pal.tag_text(label, TokenId::AccentPrimary),
                pal.tag(TokenId::AccentPrimary),
            )
        } else {
            (format!(" {label} "), pal.fg(TokenId::TextMuted))
        };
        let row = Row::new()
            .text(&piece, style, tab_rect.width as usize)
            .finish(tab_rect.width as usize);
        put(frame, tab_rect, row);
    }

    let items = palette_model::build_items(model, &model.themes, &model.playlists);
    let filtered = palette_model::filter(&items, query, category, 200);
    let items_area = palette_items_area(rect);
    if filtered.is_empty() {
        if items_area.height > 0 {
            emit(
                frame,
                &mut Cursor::new(items_area),
                Row::new().text(
                    tr(lang, "没有匹配项", "no matches"),
                    pal.fg(TokenId::TextMuted),
                    items_area.width as usize,
                ),
            );
        }
        return;
    }
    let mut list = Cursor::new(items_area);
    let visible = items_area.height as usize;
    let selected = sel.min(filtered.len() - 1);
    let start = selection_window(scroll, selected, visible, filtered.len());
    for (offset, index) in filtered.iter().enumerate().skip(start) {
        if list.room() == 0 {
            break;
        }
        let Some(item) = items.get(*index) else {
            continue;
        };
        let is_selected = offset == selected;
        if is_selected {
            if let Some(row_rect) = list.peek() {
                fill(frame, row_rect, pal.bg(TokenId::BgSelection));
            }
        }
        let title_style = if is_selected {
            bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
        } else {
            pal.fg(TokenId::TextPrimary)
        };
        let subtitle_style = if is_selected {
            pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::TextMuted)
        };
        let hint_style = if is_selected {
            pal.pair(TokenId::HintKey, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::HintKey)
        };
        let row = Row::new()
            .tag(pal, item.kind.tag(), TokenId::AccentSecondary)
            .spaces(1)
            .text(&item.title, title_style, width / 2)
            .spaces(1)
            .text(&item.subtitle, subtitle_style, width / 3)
            .spaces(1)
            .text_fit(&item.key_hint, hint_style, width);
        emit(frame, &mut list, row);
    }
}

// ---- errors and session end ----------------------------------------------

fn draw_error(frame: &mut Frame, model: &Model, rect: Rect, title: &str, message: &str) {
    let pal = &model.palette;
    let lang = model.lang;
    let inner = panel(frame, model, rect, title);
    let width = inner.width as usize;
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(1),
    );
    let mut cursor = Cursor::new(body);
    for line in text::wrap(message, width.max(1)) {
        emit(
            frame,
            &mut cursor,
            Row::new().text(&line, pal.fg(TokenId::TextPrimary), width),
        );
    }
    let _ = lang;
    let specs = hint_specs(
        model,
        &Overlay::Error {
            title: String::new(),
            message: String::new(),
        },
    );
    render_hint_specs(frame, model, rect, &specs);
}

fn draw_session_ended(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    reason: Option<crate::daemon::ShutdownReason>,
    message: &str,
) {
    let pal = &model.palette;
    let lang = model.lang;
    let inner = panel(frame, model, rect, tr(lang, "会话已结束", "session ended"));
    let width = inner.width as usize;
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(1),
    );
    let mut cursor = Cursor::new(body);
    if let Some(reason) = reason {
        let line = format!("{}: {}", tr(lang, "原因", "reason"), reason.as_str());
        emit(
            frame,
            &mut cursor,
            Row::new().text(&line, pal.fg(TokenId::TextSecondary), width),
        );
    }
    for line in text::wrap(message, width.max(1)) {
        emit(
            frame,
            &mut cursor,
            Row::new().text(&line, pal.fg(TokenId::TextPrimary), width),
        );
    }
    let specs = hint_specs(
        model,
        &Overlay::SessionEnded {
            reason: None,
            message: String::new(),
        },
    );
    render_hint_specs(frame, model, rect, &specs);
}

// ---- drawer ---------------------------------------------------------------

fn draw_drawer(frame: &mut Frame, model: &Model, ctx: &DrawCtx, rect: Rect, what: DrawerKind) {
    let lang = model.lang;
    let title = match what {
        DrawerKind::Queue => tr(lang, "队列", "queue"),
        DrawerKind::Lyrics => tr(lang, "歌词", "lyrics"),
        DrawerKind::Cover => tr(lang, "封面", "cover"),
    };
    let inner = panel(frame, model, rect, title);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    match what {
        DrawerKind::Queue => queue::draw_panel(frame, model, inner),
        DrawerKind::Lyrics => stage::lyrics_panel(frame, model, ctx, inner),
        DrawerKind::Cover => {
            let cover = drawer_cover_rect(inner);
            if super::image_visible(ctx.cover) {
                // Hard constraint H1: no background and no glyph inside.
                clear(frame, cover);
            } else {
                stage::cover_fallback(frame, model, ctx, cover);
            }
        }
    }
}

// ---- quick menu -----------------------------------------------------------

fn draw_menu(frame: &mut Frame, model: &Model, rect: Rect, sel: usize, scroll: usize) {
    let lang = model.lang;
    let pal = &model.palette;
    let _inner = panel(frame, model, rect, tr(lang, "快捷菜单", "quick menu"));
    let total = MenuAction::ALL.len();
    let selected = sel.min(total.saturating_sub(1));
    let rows = menu_row_rects(rect, scroll, selected, total);
    for (row_rect, index) in rows {
        let Some(action) = MenuAction::ALL.get(index).copied() else {
            continue;
        };
        let is_selected = index == selected;
        if is_selected {
            fill(frame, row_rect, pal.bg(TokenId::BgSelection));
        }
        let marker = if is_selected { model.glyphs.focus_bar() } else { " " };
        let style = if is_selected {
            bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
        } else {
            pal.fg(TokenId::TextPrimary)
        };
        let row = Row::new()
            .text(marker, pal.fg(TokenId::StateFocus), 1)
            .spaces(1)
            .text(action.label(lang), style, row_rect.width.saturating_sub(2) as usize)
            .finish(row_rect.width as usize);
        put(frame, row_rect, row);
    }
}

// ---- toast ----------------------------------------------------------------

fn kind_label(lang: crate::i18n::Lang, kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Info => tr(lang, "信息", "INFO"),
        NoticeKind::Warning => tr(lang, "警告", "WARN"),
        NoticeKind::Error => tr(lang, "错误", "ERROR"),
        NoticeKind::MissingFiles => tr(lang, "缺失", "MISSING"),
    }
}

fn draw_toast(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let area = ctx.layout.overlay_area();
    let Some(rect) = toast_rect(model, area, ctx.now) else {
        return;
    };
    let Some(toast) = model.active_toast(ctx.now) else {
        return;
    };
    let pal = &model.palette;
    let token = match toast.kind {
        NoticeKind::Info => TokenId::StateInfo,
        NoticeKind::Warning => TokenId::StateWarning,
        NoticeKind::Error | NoticeKind::MissingFiles => TokenId::StateDanger,
    };
    clear(frame, rect);
    fill(frame, rect, pal.bg(TokenId::BgElevated));
    let width = rect.width as usize;
    let row = Row::new()
        .tag(pal, kind_label(model.lang, toast.kind), token)
        .spaces(1)
        .text(&toast.message, pal.fg(TokenId::TextPrimary), width);
    put(frame, rect, row.finish(width));
}

// ---- entry point ----------------------------------------------------------

/// Dim whatever is underneath an opaque-panel overlay without hiding it: the
/// old full-body opaque scrim is gone; underlying list/stage/footer cells keep
/// their glyphs and background, only the DIM attribute is added outside the
/// cover rectangle (H1: cover cells stay untouched).
fn dim_backdrop(frame: &mut Frame, area: Rect, cover: Option<Rect>) {
    let buf = frame.buffer_mut();
    let clipped = area.intersection(buf.area);
    for y in clipped.top()..clipped.bottom() {
        for x in clipped.left()..clipped.right() {
            if let Some(cover) = cover {
                if x >= cover.x
                    && x < cover.x.saturating_add(cover.width)
                    && y >= cover.y
                    && y < cover.y.saturating_add(cover.height)
                {
                    continue;
                }
            }
            let cell = &mut buf[(x, y)];
            if cell.bg == Color::Reset && cell.symbol().trim().is_empty() {
                continue;
            }
            cell.modifier.insert(Modifier::DIM);
        }
    }
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let area = ctx.layout.overlay_area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let offset = model.anim.overlay_offset(ctx.now);
    let items: Vec<(&Overlay, Rect)> = model
        .overlays
        .items()
        .iter()
        .map(|overlay| (overlay, shift(rect_for(overlay, area), offset, area)))
        .collect();
    if model
        .overlays
        .items()
        .iter()
        .any(|overlay| overlay.wants_scrim())
    {
        // Non-opaque backdrop: keep the underlying UI readable underneath,
        // simply dimmed. Opaque panels paint over their own rectangles.
        dim_backdrop(frame, area, ctx.layout.cover);
    }
    for (overlay, rect) in items {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        match overlay {
            Overlay::Help { scroll } => draw_help(frame, model, rect, *scroll),
            Overlay::Guide => draw_guide(frame, model, rect),
            Overlay::PlaylistOpen {
                playlists,
                sel,
                detail,
                confirm_delete,
                detail_scroll,
                list_scroll,
            } => draw_playlist_open(
                frame,
                model,
                rect,
                playlists,
                *sel,
                detail.as_ref(),
                *confirm_delete,
                *detail_scroll,
                *list_scroll,
            ),
            Overlay::PlaylistSave {
                name,
                from_library,
                error,
                exists,
            } => draw_playlist_save(
                frame,
                model,
                rect,
                name,
                *from_library,
                error.as_deref(),
                *exists,
            ),
            Overlay::OpenDir {
                input,
                error,
                candidates,
                sel,
                scroll,
            } => draw_open_dir(
                frame,
                model,
                rect,
                input,
                error.as_deref(),
                candidates,
                *sel,
                *scroll,
            ),
            Overlay::Palette {
                query,
                sel,
                category,
                scroll,
            } => draw_palette(frame, model, rect, query, *sel, *category, *scroll),
            Overlay::Error { title, message } => draw_error(frame, model, rect, title, message),
            Overlay::SessionEnded { reason, message } => {
                draw_session_ended(frame, model, rect, *reason, message)
            }
            Overlay::Drawer { what } => draw_drawer(frame, model, ctx, rect, *what),
            Overlay::Menu { sel, scroll } => draw_menu(frame, model, rect, *sel, *scroll),
            Overlay::FilePicker(state) => super::file_picker::draw(frame, model, rect, state),
        }
    }
    draw_toast(frame, model, ctx);
}
