//! Rendering for the yazi-style file / folder picker overlay.
//!
//! All rows and areas come from file_picker::geometry so drawing and mouse
//! hit-testing share one layout. Everything is clipped to the panel's content
//! rows; sizes below 80 columns drop the sidebar/preview and keep the list,
//! breadcrumb and buttons usable.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui::buffer::Buffer;

use crate::i18n::Lang;
use crate::theme::{ColorDepth, TokenId};

use super::super::file_picker::{
    display_path, format_modified, geometry, hint_buttons, human_size, mini_geometry,
    preview_image_rect, selection_window, sidebar_item_rects, EntryKind, FileEntry, FilePicker,
    LineEdit, PickerButton, PickerGeometry, PickerInput, PickerMode, PreviewInfo, PreviewPixels,
};
use super::super::model::Model;
use super::super::strings::tr;
use super::super::style::IconTier;
use super::super::text;
use super::overlays::panel;
use super::{bold, fill, put, Row};

pub fn draw(buf: &mut Buffer, model: &Model, rect: Rect, state: &FilePicker) {
    let lang = model.lang;
    let title = match state.mode {
        PickerMode::Image => tr(lang, "选择背景图片", "Choose background image"),
        PickerMode::Folder => tr(lang, "选择曲库文件夹", "Choose library folder"),
    };
    draw_titled(buf, model, rect, state, title);
}

/// Like [`draw`] with an explicit panel title (used by the small in-settings
/// upload picker, which never takes the full Ctrl+O page size).
pub fn draw_titled(buf: &mut Buffer, model: &Model, rect: Rect, state: &FilePicker, title: &str) {
    let geom = geometry(rect, state, model.lang);
    draw_with_geom(buf, model, rect, state, title, geom, false, false);
}

/// Mini upload picker variant of [`draw_titled`]: lays out with
/// `file_picker::mini_geometry` (no sidebar; right preview column on wide
/// panels) and, when `kitty_preview` is true, leaves the Kitty preview image
/// rectangle free of characters so the z=0 image layers cleanly on top.
/// When `kitty_preview` is false the half-block preview is painted inside
/// that same rectangle (clipped), which is the non-Kitty fallback.
#[allow(dead_code)]
pub fn draw_titled_with_preview(
    buf: &mut Buffer,
    model: &Model,
    rect: Rect,
    state: &FilePicker,
    title: &str,
    kitty_preview: bool,
) {
    let geom = mini_geometry(rect, state, model.lang);
    draw_with_geom(buf, model, rect, state, title, geom, true, kitty_preview);
}

#[allow(clippy::too_many_arguments)]
fn draw_with_geom(
    buf: &mut Buffer,
    model: &Model,
    rect: Rect,
    state: &FilePicker,
    title: &str,
    geom: PickerGeometry,
    mini: bool,
    kitty_preview: bool,
) {
    let lang = model.lang;
    let _ = panel(buf, model, rect, title);
    if geom.content.width == 0 || geom.content.height == 0 {
        return;
    }
    draw_top(buf, model, &geom, state, lang);
    if let Some(row) = geom.filter_row {
        draw_filter_row(buf, model, row, state, lang);
    }
    if let Some(row) = geom.error_row {
        if let Some(error) = &state.error {
            let width = row.width as usize;
            put(
                buf,
                row,
                Row::new()
                    .text(&text::truncate(error, width), model.palette.fg(TokenId::StateDanger), width)
                    .finish(width),
            );
        }
    }
    if mini {
        draw_mini_body(buf, model, &geom, state, lang, kitty_preview);
    } else {
        draw_body(buf, model, &geom, state, lang);
    }
    draw_hints(buf, model, &geom, state, lang);
}

fn draw_top(buf: &mut Buffer, model: &Model, geom: &PickerGeometry, state: &FilePicker, lang: Lang) {
    let pal = &model.palette;
    let row_rect = geom.top;
    let width = row_rect.width as usize;
    if width == 0 {
        return;
    }
    let ascii = model.glyphs.tier == IconTier::Ascii;
    if state.input == PickerInput::Path {
        let field_w = width.saturating_sub(2);
        let view = edit_view(&state.path, field_w, ascii);
        let row = Row::new()
            .text(">", pal.fg(TokenId::AccentPrimary), 1)
            .spaces(1)
            .text(&view, bold(pal.fg(TokenId::TextPrimary)), field_w)
            .finish(width);
        put(buf, row_rect, row);
        return;
    }
    let arrow = model.glyphs.arrow_right();
    let display = display_path(&state.cwd, state.home.as_deref());
    let button = geom.path_button;
    let path_w = match button {
        Some(btn) => (btn.x.saturating_sub(row_rect.x).saturating_sub(3)) as usize,
        None => width.saturating_sub(3),
    };
    let path_text = text::truncate_middle(&display, path_w.max(1));
    let mut row = Row::new()
        .text(arrow, pal.fg(TokenId::AccentPrimary), 1)
        .spaces(1)
        .text(&path_text, pal.fg(TokenId::TextSecondary), path_w);
    if let Some(btn) = button {
        let label = tr(lang, "[Ctrl+L] 输入路径", "[Ctrl+L] path");
        let target = btn.x.saturating_sub(row_rect.x) as usize;
        if target > row.used() {
            row = row.pad_to(target);
        }
        row = row.text(label, bold(pal.fg(TokenId::HintKey)), btn.width as usize);
    }
    put(buf, row_rect, row.finish(width));
}

fn draw_filter_row(
    buf: &mut Buffer,
    model: &Model,
    row_rect: Rect,
    state: &FilePicker,
    lang: Lang,
) {
    let pal = &model.palette;
    let width = row_rect.width as usize;
    if width == 0 {
        return;
    }
    let ascii = model.glyphs.tier == IconTier::Ascii;
    let count = state
        .entries
        .iter()
        .filter(|entry| entry.kind != EntryKind::Parent)
        .count();
    let count_text = format!("{count} {}", tr(lang, "项", "items"));
    let count_w = text::width(&count_text).min(width / 3);
    let count_text = text::truncate(&count_text, count_w);
    let field_w = width.saturating_sub(2 + count_w + 1);
    let row = if state.input == PickerInput::Filter {
        let view = edit_view(&state.filter, field_w, ascii);
        Row::new()
            .text("/", pal.fg(TokenId::AccentPrimary), 1)
            .spaces(1)
            .text(&view, bold(pal.fg(TokenId::TextPrimary)), field_w)
            .pad_to(width.saturating_sub(count_w))
            .text(&count_text, pal.fg(TokenId::TextMuted), count_w)
            .finish(width)
    } else {
        let shown = text::truncate(&state.filter.text, field_w);
        Row::new()
            .text("/", pal.fg(TokenId::AccentPrimary), 1)
            .spaces(1)
            .text(&shown, pal.fg(TokenId::TextSecondary), field_w)
            .pad_to(width.saturating_sub(count_w))
            .text(&count_text, pal.fg(TokenId::TextMuted), count_w)
            .finish(width)
    };
    put(buf, row_rect, row);
}

fn draw_body(buf: &mut Buffer, model: &Model, geom: &PickerGeometry, state: &FilePicker, lang: Lang) {
    let pal = &model.palette;
    let body = geom.body;
    if body.width == 0 || body.height == 0 {
        return;
    }
    if let Some(sidebar) = geom.sidebar {
        draw_sidebar(buf, model, geom, state, lang);
        let x = sidebar.x + sidebar.width;
        let glyph = model.glyphs.vline();
        for y in body.y..body.y + body.height {
            put(
                buf,
                Rect::new(x, y, 1, 1),
                Row::new()
                    .text(glyph, pal.fg(TokenId::BorderSubtle), 1)
                    .finish(1),
            );
        }
    }
    if let Some(preview) = geom.preview {
        let x = preview.x.saturating_sub(1);
        let glyph = model.glyphs.vline();
        for y in body.y..body.y + body.height {
            put(
                buf,
                Rect::new(x, y, 1, 1),
                Row::new()
                    .text(glyph, pal.fg(TokenId::BorderSubtle), 1)
                    .finish(1),
            );
        }
    }
    draw_list(buf, model, geom, state);
    draw_preview(buf, model, geom, state, lang);
}

/// Compact body for the mini upload picker: no sidebar, optional preview
/// column separated by a vertical rule, list on the left, preview on the right.
fn draw_mini_body(
    buf: &mut Buffer,
    model: &Model,
    geom: &PickerGeometry,
    state: &FilePicker,
    lang: Lang,
    kitty_preview: bool,
) {
    let pal = &model.palette;
    let body = geom.body;
    if body.width == 0 || body.height == 0 {
        return;
    }
    if let Some(preview) = geom.preview {
        let x = preview.x.saturating_sub(1);
        let glyph = model.glyphs.vline();
        for y in body.y..body.y + body.height {
            put(
                buf,
                Rect::new(x, y, 1, 1),
                Row::new()
                    .text(glyph, pal.fg(TokenId::BorderSubtle), 1)
                    .finish(1),
            );
        }
    }
    draw_list(buf, model, geom, state);
    draw_mini_preview(buf, model, geom, state, lang, kitty_preview);
}

/// Mini preview column: title, selected name, compact meta/kind line, then
/// either a blank Kitty image area (kitty_preview = true, left untouched so
/// the z=0 image shows through) or the clipped half-block preview.
fn draw_mini_preview(
    buf: &mut Buffer,
    model: &Model,
    geom: &PickerGeometry,
    state: &FilePicker,
    lang: Lang,
    kitty_preview: bool,
) {
    let Some(preview) = geom.preview else {
        return;
    };
    if preview.width == 0 || preview.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = preview.width as usize;
    put(
        buf,
        Rect::new(preview.x, preview.y, preview.width, 1),
        Row::new()
            .text(model.glyphs.focus_bar(), pal.fg(TokenId::AccentSecondary), 1)
            .spaces(1)
            .text(
                tr(lang, "预览", "Preview"),
                bold(pal.fg(TokenId::AccentSecondary)),
                width.saturating_sub(2),
            )
            .finish(width),
    );
    let image_rect = preview_image_rect(geom);
    let text_rows = image_rect
        .map(|rect| rect.y.saturating_sub(preview.y))
        .unwrap_or(preview.height);
    if text_rows < 2 {
        return;
    }
    let text_rect = Rect::new(preview.x, preview.y, preview.width, text_rows);
    let mut y = preview.y + 1;
    let Some(info) = &state.preview else {
        preview_line(
            buf,
            text_rect,
            &mut y,
            tr(lang, "没有选中项", "nothing selected"),
            pal.fg(TokenId::TextMuted),
        );
        return;
    };
    let title_text = if info.kind == EntryKind::Parent {
        display_path(&info.path, state.home.as_deref())
    } else {
        info.name.clone()
    };
    preview_line(
        buf,
        text_rect,
        &mut y,
        &title_text,
        bold(pal.fg(TokenId::TextPrimary)),
    );
    match info.kind {
        EntryKind::Image => {
            let meta = match info.image_dims {
                Some((w, h)) => format!("{w}×{h} · {}", human_size(info.size)),
                None => format!("{} · {}", image_format_label(info), human_size(info.size)),
            };
            preview_line(
                buf,
                text_rect,
                &mut y,
                &meta,
                pal.fg(TokenId::TextSecondary),
            );
            if let Some(area) = image_rect {
                if kitty_preview {
                    // Kitty z=0 image is layered over these cells: keep them
                    // free of characters so no half-block glyphs peek out.
                    return;
                }
                let ascii = model.glyphs.tier == IconTier::Ascii;
                let can_draw = !ascii
                    && pal.paints()
                    && matches!(pal.depth(), ColorDepth::Truecolor);
                if let Some(pixels) = &info.pixels {
                    if can_draw && pixels.width > 0 && pixels.height >= 2 {
                        draw_mini_pixels(buf, area, pixels);
                    }
                }
            }
        }
        EntryKind::Dir | EntryKind::Parent => {
            preview_line(
                buf,
                text_rect,
                &mut y,
                tr(lang, "目录", "Folder"),
                pal.fg(TokenId::AccentSecondary),
            );
        }
        EntryKind::Audio => {
            preview_line(
                buf,
                text_rect,
                &mut y,
                tr(lang, "音频", "Audio"),
                pal.fg(TokenId::AccentSecondary),
            );
        }
        EntryKind::File => {
            preview_line(
                buf,
                text_rect,
                &mut y,
                tr(lang, "文件", "File"),
                pal.fg(TokenId::AccentSecondary),
            );
        }
    }
}

/// Half-block preview clipped to `area` (columns and rows are cut to fit the
/// mini preview image box; horizontally centred).
fn draw_mini_pixels(buf: &mut Buffer, area: Rect, pixels: &PreviewPixels) {
    if area.width == 0 || area.height == 0 || pixels.width == 0 || pixels.height < 2 {
        return;
    }
    let cols = pixels.width.min(area.width as u32);
    let rows = (pixels.height / 2).min(area.height as u32);
    let x_off = (area.width as u32 - cols) / 2;
    for row in 0..rows {
        let mut line = Row::new();
        for col in 0..cols {
            let top = pixel_at(pixels, col, row * 2);
            let bottom = pixel_at(pixels, col, row * 2 + 1);
            let style = Style::default()
                .fg(Color::Rgb(top[0], top[1], top[2]))
                .bg(Color::Rgb(bottom[0], bottom[1], bottom[2]));
            line = line.span(Span::styled("\u{2580}", style));
        }
        put(
            buf,
            Rect::new(area.x + x_off as u16, area.y + row as u16, cols as u16, 1),
            line.finish(cols as usize),
        );
    }
}

fn draw_sidebar(
    buf: &mut Buffer,
    model: &Model,
    geom: &PickerGeometry,
    state: &FilePicker,
    lang: Lang,
) {
    let Some(sidebar) = geom.sidebar else {
        return;
    };
    let pal = &model.palette;
    let width = sidebar.width as usize;
    if width < 4 || sidebar.height == 0 {
        return;
    }
    let title = tr(lang, "位置", "Places");
    put(
        buf,
        Rect::new(sidebar.x, sidebar.y, sidebar.width, 1),
        Row::new()
            .text(model.glyphs.focus_bar(), pal.fg(TokenId::AccentSecondary), 1)
            .spaces(1)
            .text(title, bold(pal.fg(TokenId::AccentSecondary)), width.saturating_sub(2))
            .finish(width),
    );
    for (row_rect, index) in sidebar_item_rects(geom, state.quick.len()) {
        let Some(item) = state.quick.get(index) else {
            continue;
        };
        let current = same_path(&item.path, &state.cwd);
        if current {
            fill(buf, row_rect, pal.bg(TokenId::BgSelection));
        }
        let marker = if current {
            model.glyphs.focus_bar()
        } else {
            " "
        };
        let style = if current {
            bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
        } else {
            pal.fg(TokenId::TextSecondary)
        };
        put(
            buf,
            row_rect,
            Row::new()
                .text(marker, pal.fg(TokenId::StateFocus), 1)
                .spaces(1)
                .text(
                    &text::truncate(&item.label, width.saturating_sub(2)),
                    style,
                    width.saturating_sub(2),
                )
                .finish(width),
        );
    }
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn entry_icon(model: &Model, entry: &FileEntry) -> &'static str {
    match model.glyphs.tier {
        IconTier::Nerd => match entry.kind {
            EntryKind::Parent => "\u{f062}",
            EntryKind::Dir => "\u{f07b}",
            EntryKind::Image => "\u{f03e}",
            EntryKind::Audio => "\u{f001}",
            EntryKind::File => "\u{f15b}",
        },
        IconTier::Unicode => match entry.kind {
            EntryKind::Parent => "\u{25b4}",
            EntryKind::Dir => "\u{25b8}",
            EntryKind::Image => "\u{25a3}",
            EntryKind::Audio => "\u{266a}",
            EntryKind::File => "\u{00b7}",
        },
        IconTier::Ascii => match entry.kind {
            EntryKind::Parent => "^",
            EntryKind::Dir => "/",
            EntryKind::Image => "I",
            EntryKind::Audio => "A",
            EntryKind::File => "-",
        },
    }
}

fn draw_list(buf: &mut Buffer, model: &Model, geom: &PickerGeometry, state: &FilePicker) {
    let pal = &model.palette;
    let list = geom.list;
    if list.width == 0 || list.height == 0 {
        return;
    }
    let width = list.width as usize;
    let visible = list.height as usize;
    let total = state.entries.len();
    let start = selection_window(state.scroll, state.sel, visible, total);
    let show_bar = total > visible && list.width >= 10;
    let content_w = width.saturating_sub(if show_bar { 1 } else { 0 });
    if total == 0 {
        put(
            buf,
            Rect::new(list.x, list.y, list.width, 1),
            Row::new()
                .text(
                    &text::truncate(
                        tr(model.lang, "此文件夹为空", "empty folder"),
                        width,
                    ),
                    pal.fg(TokenId::TextMuted),
                    width,
                )
                .finish(width),
        );
        return;
    }
    let last = (start + visible).min(total);
    for (offset, index) in (start..last).enumerate() {
        let Some(entry) = state.entries.get(index) else {
            break;
        };
        let y = list.y + offset as u16;
        let row_rect = Rect::new(list.x, y, list.width, 1);
        let selected = index == state.sel;
        if selected {
            fill(buf, row_rect, pal.bg(TokenId::BgSelection));
        }
        let marker = if selected {
            model.glyphs.focus_bar()
        } else {
            " "
        };
        let marker_style = if selected {
            pal.fg(TokenId::StateFocus)
        } else {
            pal.fg(TokenId::BorderSubtle)
        };
        let icon = entry_icon(model, entry);
        let icon_w = text::width(icon).max(1);
        let icon_style = if selected {
            bold(pal.pair(TokenId::AccentPrimary, TokenId::BgSelection))
        } else {
            match entry.kind {
                EntryKind::Parent | EntryKind::Dir => pal.fg(TokenId::AccentPrimary),
                EntryKind::Image => pal.fg(TokenId::AccentSecondary),
                EntryKind::Audio => pal.fg(TokenId::StateInfo),
                EntryKind::File => pal.fg(TokenId::TextMuted),
            }
        };
        let size_text = if !matches!(entry.kind, EntryKind::Dir | EntryKind::Parent)
            && content_w >= 36
        {
            human_size(entry.size)
        } else {
            String::new()
        };
        let size_w = text::width(&size_text);
        let gap = usize::from(size_w > 0);
        let prefix_w = 1 + icon_w + 1;
        let name_budget = content_w.saturating_sub(prefix_w + size_w + gap).max(1);
        let name = text::truncate(&entry.name, name_budget);
        let name_style = if selected {
            bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
        } else {
            match entry.kind {
                EntryKind::Parent | EntryKind::Dir => pal.fg(TokenId::TextPrimary),
                EntryKind::Image => {
                    if state.mode == PickerMode::Image {
                        bold(pal.fg(TokenId::AccentSecondary))
                    } else {
                        pal.fg(TokenId::TextSecondary)
                    }
                }
                EntryKind::Audio => pal.fg(TokenId::StateInfo),
                EntryKind::File => {
                    if state.mode == PickerMode::Image {
                        pal.fg(TokenId::TextMuted)
                    } else {
                        pal.fg(TokenId::TextSecondary)
                    }
                }
            }
        };
        let mut row = Row::new()
            .text(marker, marker_style, 1)
            .text(icon, icon_style, icon_w)
            .spaces(1)
            .text(&name, name_style, name_budget);
        if size_w > 0 {
            row = row
                .pad_to(content_w.saturating_sub(size_w))
                .text(
                    &size_text,
                    if selected {
                        pal.pair(TokenId::TextMuted, TokenId::BgSelection)
                    } else {
                        pal.fg(TokenId::TextMuted)
                    },
                    size_w,
                );
        }
        put(buf, row_rect, row.finish(width));
    }
    if show_bar && total > 0 {
        let (track, thumb) = match model.glyphs.tier {
            IconTier::Ascii => (".", "#"),
            _ => (model.glyphs.vline(), model.glyphs.vol_full()),
        };
        let thumb_h = ((visible * visible) / total).max(1).min(visible);
        let max_start = total.saturating_sub(visible);
        let max_thumb_y = visible.saturating_sub(thumb_h);
        let thumb_y = if max_start == 0 || max_thumb_y == 0 {
            0
        } else {
            (start * max_thumb_y + max_start / 2) / max_start
        };
        let x = list.x + list.width - 1;
        for row in 0..visible {
            let on_thumb = row >= thumb_y && row < thumb_y + thumb_h;
            let (glyph, style) = if on_thumb {
                (thumb, pal.fg(TokenId::AccentPrimary))
            } else {
                (track, pal.fg(TokenId::BorderSubtle))
            };
            put(
                buf,
                Rect::new(x, list.y + row as u16, 1, 1),
                Row::new().text(glyph, style, 1).finish(1),
            );
        }
    }
}

fn draw_preview(
    buf: &mut Buffer,
    model: &Model,
    geom: &PickerGeometry,
    state: &FilePicker,
    lang: Lang,
) {
    let Some(rect) = geom.preview else {
        return;
    };
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = rect.width as usize;
    let ascii = model.glyphs.tier == IconTier::Ascii;
    put(
        buf,
        Rect::new(rect.x, rect.y, rect.width, 1),
        Row::new()
            .text(model.glyphs.focus_bar(), pal.fg(TokenId::AccentSecondary), 1)
            .spaces(1)
            .text(
                tr(lang, "预览", "Preview"),
                bold(pal.fg(TokenId::AccentSecondary)),
                width.saturating_sub(2),
            )
            .finish(width),
    );
    let mut y = rect.y + 1;
    if y >= rect.y + rect.height {
        return;
    }
    let Some(info) = &state.preview else {
        preview_line(
            buf,
            rect,
            &mut y,
            tr(lang, "没有选中项", "nothing selected"),
            pal.fg(TokenId::TextMuted),
        );
        return;
    };
    let title_text = if info.kind == EntryKind::Parent {
        display_path(&info.path, state.home.as_deref())
    } else {
        info.name.clone()
    };
    preview_line(
        buf,
        rect,
        &mut y,
        &title_text,
        bold(pal.fg(TokenId::TextPrimary)),
    );
    match info.kind {
        EntryKind::Dir | EntryKind::Parent => {
            preview_line(
                buf,
                rect,
                &mut y,
                tr(lang, "目录", "Folder"),
                pal.fg(TokenId::AccentSecondary),
            );
            if let Some(stats) = &info.dir_stats {
                let suffix = if stats.truncated { "+" } else { "" };
                let stats_text = if lang == Lang::Cn {
                    format!("{} 文件夹{suffix} · {} 文件{suffix}", stats.dirs, stats.files)
                } else {
                    format!("{} folders{suffix} · {} files{suffix}", stats.dirs, stats.files)
                };
                preview_line(buf, rect, &mut y, &stats_text, pal.fg(TokenId::TextSecondary));
            }
            preview_line(
                buf,
                rect,
                &mut y,
                &display_path(&info.path, state.home.as_deref()),
                pal.fg(TokenId::TextMuted),
            );
            if let Some(note) = &info.note {
                preview_line(buf, rect, &mut y, note, pal.fg(TokenId::StateWarning));
            } else if info.sub_entries.is_empty() && info.dir_stats.is_some() {
                preview_line(
                    buf,
                    rect,
                    &mut y,
                    tr(lang, "空文件夹", "empty folder"),
                    pal.fg(TokenId::TextMuted),
                );
            } else if !info.sub_entries.is_empty() {
                for name in &info.sub_entries {
                    if y >= rect.y + rect.height {
                        break;
                    }
                    preview_line(buf, rect, &mut y, name, pal.fg(TokenId::TextSecondary));
                }
            }
        }
        EntryKind::Image => {
            let kind_line = match info.image_dims {
                Some((w, h)) => format!("{} · {w}×{h}", image_format_label(info)),
                None => tr(lang, "图片", "Image").to_string(),
            };
            preview_line(buf, rect, &mut y, &kind_line, pal.fg(TokenId::AccentSecondary));
            let meta = format!(
                "{} · {}",
                human_size(info.size),
                format_modified(info.modified)
            );
            preview_line(buf, rect, &mut y, &meta, pal.fg(TokenId::TextSecondary));
            preview_line(
                buf,
                rect,
                &mut y,
                &display_path(&info.path, state.home.as_deref()),
                pal.fg(TokenId::TextMuted),
            );
            if let Some(note) = &info.note {
                preview_line(buf, rect, &mut y, note, pal.fg(TokenId::StateWarning));
            }
            if let Some(pixels) = &info.pixels {
                let can_draw = !ascii
                    && pal.paints()
                    && matches!(pal.depth(), ColorDepth::Truecolor)
                    && pixels.width > 0
                    && pixels.height >= 2
                    && pixels.width <= rect.width as u32
                    && y < rect.y + rect.height;
                if can_draw {
                    draw_pixels(buf, rect, &mut y, pixels);
                }
            }
        }
        _ => {
            let kind_text = match info.kind {
                EntryKind::Audio => tr(lang, "音频", "Audio"),
                _ => tr(lang, "文件", "File"),
            };
            let ext = info
                .path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_uppercase());
            let kind_line = match ext {
                Some(ext) if !ext.is_empty() => format!("{kind_text} · {ext}"),
                _ => kind_text.to_string(),
            };
            preview_line(buf, rect, &mut y, &kind_line, pal.fg(TokenId::AccentSecondary));
            let meta = format!(
                "{} · {}",
                human_size(info.size),
                format_modified(info.modified)
            );
            preview_line(buf, rect, &mut y, &meta, pal.fg(TokenId::TextSecondary));
            preview_line(
                buf,
                rect,
                &mut y,
                &display_path(&info.path, state.home.as_deref()),
                pal.fg(TokenId::TextMuted),
            );
            if state.mode == PickerMode::Image {
                preview_line(
                    buf,
                    rect,
                    &mut y,
                    tr(
                        lang,
                        "仅支持 png / jpg / jpeg / webp 图片",
                        "only png / jpg / jpeg / webp images can be imported",
                    ),
                    pal.fg(TokenId::StateWarning),
                );
            }
        }
    }
}

fn image_format_label(info: &PreviewInfo) -> String {
    info.path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_uppercase())
        .unwrap_or_else(|| "IMG".to_string())
}

fn pixel_at(pixels: &PreviewPixels, x: u32, y: u32) -> [u8; 3] {
    let index = (y as usize) * (pixels.width as usize) + (x as usize);
    pixels.data.get(index).copied().unwrap_or([0, 0, 0])
}

fn draw_pixels(buf: &mut Buffer, rect: Rect, y: &mut u16, pixels: &PreviewPixels) {
    let avail_rows = (rect.y + rect.height).saturating_sub(*y) as u32;
    let cell_rows = (pixels.height / 2).min(avail_rows);
    let px = rect.x + (rect.width - pixels.width as u16) / 2;
    for row in 0..cell_rows {
        let mut line = Row::new();
        for col in 0..pixels.width {
            let top = pixel_at(pixels, col, row * 2);
            let bottom = pixel_at(pixels, col, row * 2 + 1);
            let style = Style::default()
                .fg(Color::Rgb(top[0], top[1], top[2]))
                .bg(Color::Rgb(bottom[0], bottom[1], bottom[2]));
            line = line.span(Span::styled("\u{2580}", style));
        }
        put(
            buf,
            Rect::new(px, *y + row as u16, pixels.width as u16, 1),
            line.finish(pixels.width as usize),
        );
    }
    *y = y.saturating_add(cell_rows as u16);
}

fn preview_line(buf: &mut Buffer, rect: Rect, y: &mut u16, value: &str, style: Style) {
    if *y >= rect.y + rect.height {
        return;
    }
    let width = rect.width as usize;
    let piece = text::truncate(value, width);
    put(
        buf,
        Rect::new(rect.x, *y, rect.width, 1),
        Row::new().text(&piece, style, width).finish(width),
    );
    *y += 1;
}

fn picker_hint_text(state: &FilePicker, lang: Lang, ascii: bool) -> String {
    let nav = if ascii { "j/k" } else { "↑↓/jk" };
    let up = if ascii { "Backspace/h" } else { "Backspace/h/←" };
    match (lang, state.mode) {
        (Lang::Cn, PickerMode::Image) => format!(
            "{nav} 移动  Enter/l 进入·确认  {up} 上级  / 过滤  . 隐藏  Ctrl+L 路径  Esc 取消"
        ),
        (Lang::Cn, PickerMode::Folder) => format!(
            "{nav} 移动  Enter/l 进入  Space 选择当前文件夹  {up} 上级  / 过滤  . 隐藏  Ctrl+L 路径  Esc 取消"
        ),
        (Lang::En, PickerMode::Image) => format!(
            "{nav} move  Enter/l open/import  {up} up  / filter  . hidden  Ctrl+L path  Esc cancel"
        ),
        (Lang::En, PickerMode::Folder) => format!(
            "{nav} move  Enter/l open  Space choose folder  {up} up  / filter  . hidden  Ctrl+L path  Esc cancel"
        ),
    }
}

fn draw_hints(
    buf: &mut Buffer,
    model: &Model,
    geom: &PickerGeometry,
    state: &FilePicker,
    lang: Lang,
) {
    if geom.hints.width == 0 || geom.hints.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = geom.hints.width as usize;
    let ascii = model.glyphs.tier == IconTier::Ascii;
    if geom.error_in_hints {
        if let Some(error) = &state.error {
            put(
                buf,
                geom.hints,
                Row::new()
                    .text(&text::truncate(error, width), pal.fg(TokenId::StateDanger), width)
                    .finish(width),
            );
        }
        return;
    }
    let buttons = hint_buttons(geom, state, lang);
    let mut row = Row::new();
    for button in &buttons {
        let offset = button.rect.x.saturating_sub(geom.hints.x) as usize;
        let used = row.used();
        if offset > used {
            row = row.spaces(offset - used);
        }
        let avail = (geom.hints.x + geom.hints.width - button.rect.x) as usize;
        let piece = text::truncate(&button.label, avail);
        let style = if button.action == PickerButton::Cancel {
            bold(pal.fg(TokenId::HintKey))
        } else if button.enabled {
            bold(pal.fg(TokenId::AccentPrimary))
        } else {
            pal.fg(TokenId::TextMuted)
        };
        row = row.text(&piece, style, avail);
    }
    let hint_start = geom.hint_text_x(&buttons);
    let end = geom.hints.x + geom.hints.width;
    let cursor_x = geom.hints.x + row.used() as u16;
    if hint_start < end && cursor_x <= hint_start {
        let gap = (hint_start - cursor_x) as usize;
        if gap > 0 {
            row = row.spaces(gap);
        }
        let avail = (end - hint_start) as usize;
        let hints = picker_hint_text(state, lang, ascii);
        row = row.text(&hints, pal.fg(TokenId::HintLabel), avail);
    }
    put(buf, geom.hints, row.finish(width));
}

fn edit_view(edit: &LineEdit, width: usize, ascii: bool) -> String {
    if width == 0 {
        return String::new();
    }
    let at = edit.cursor.min(edit.text.len());
    let before = &edit.text[..at];
    let after = &edit.text[at..];
    let mut prefix: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in before.chars().rev() {
        let w = text::char_width(ch);
        if used + w + 1 > width {
            break;
        }
        prefix.push(ch);
        used += w;
    }
    prefix.reverse();
    let mut out: String = prefix.into_iter().collect();
    let remaining = width.saturating_sub(used);
    if remaining == 0 {
        return out;
    }
    if after.is_empty() {
        out.push('_');
        return out;
    }
    out.push(if ascii { '|' } else { '\u{258f}' });
    let mut left = remaining.saturating_sub(1);
    for ch in after.chars() {
        let w = text::char_width(ch);
        if w > left {
            break;
        }
        out.push(ch);
        left -= w;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, IconSet};
    use crate::term::Caps;
    use crate::theme;
    use crate::tui::input::KeyMap;
    use crate::tui::model::{Model, ModelInit};
    use crate::tui::style::{Glyphs, Palette};
    use image::{Rgb, RgbImage};
    use std::fs;

    fn test_model(tier: IconTier) -> Model {
        let cfg = Config::default();
        let resolved = theme::resolve(
            &cfg.theme,
            &cfg.theme_auto_dark,
            &cfg.theme_auto_light,
            false,
            None,
        );
        let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
        let mut glyphs = Glyphs::resolve(IconSet::Unicode, true);
        glyphs.tier = tier;
        let keymap = KeyMap::from_config(&cfg);
        let bands = cfg.graphics.spectrum_bands as usize;
        let animations = cfg.ui.effective_animations() != crate::config::AnimationMode::Off;
        Model::new(ModelInit {
            cfg,
            lang: Lang::Cn,
            session: "test".into(),
            palette,
            glyphs,
            keymap,
            theme_name: resolved.name,
            theme_source: resolved.source,
            theme_warnings: resolved.warnings,
            animations,
            spectrum_bands: bands,
            themes: Vec::new(),
            caps: Caps::default(),
            background: None,
        })
    }

    fn picker_fixture(lang: Lang) -> (tempfile::TempDir, FilePicker) {
        let dir = tempfile::tempdir().unwrap();
        let img = RgbImage::from_pixel(40, 30, Rgb([220, 40, 40]));
        img.save(dir.path().join("alpha.png")).unwrap();
        fs::write(dir.path().join("beta.txt"), b"hello").unwrap();
        fs::create_dir_all(dir.path().join("folder")).unwrap();
        let state = FilePicker::new(PickerMode::Image, dir.path(), lang);
        (dir, state)
    }

    fn select_named(state: &mut FilePicker, name: &str, lang: Lang) {
        let index = state
            .entries
            .iter()
            .position(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("entry {name} not found"));
        state.sel = index;
        state.scroll = 0;
        state.refresh_preview(lang);
    }

    /// Row text with wide-glyph continuation cells skipped (like the UI
    /// tests' text_of helper), so CJK labels read as contiguous strings.
    fn row_text(buf: &Buffer, rect: Rect) -> String {
        let mut out = String::new();
        let mut x = rect.x;
        let end = rect.x + rect.width;
        while x < end {
            let symbol = buf[(x, rect.y)].symbol();
            out.push_str(symbol);
            let step = text::width(symbol).max(1) as u16;
            x += step;
        }
        out
    }

    fn cell_text(buf: &Buffer, rect: Rect) -> String {
        let mut out = String::new();
        for y in rect.y..rect.y + rect.height {
            let row = Rect::new(rect.x, y, rect.width, 1);
            out.push_str(&row_text(buf, row));
            out.push('\n');
        }
        out
    }

    fn assert_outside_untouched(before: &Buffer, after: &Buffer, panel: Rect) {
        let area = *before.area();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let inside = x >= panel.x
                    && x < panel.x + panel.width
                    && y >= panel.y
                    && y < panel.y + panel.height;
                if inside {
                    continue;
                }
                assert_eq!(
                    before[(x, y)].symbol(),
                    after[(x, y)].symbol(),
                    "outside panel symbol changed at ({x},{y})"
                );
                assert_eq!(
                    before[(x, y)].style(),
                    after[(x, y)].style(),
                    "outside panel style changed at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn kitty_mode_leaves_preview_image_rect_blank_and_keeps_hints() {
        let lang = Lang::Cn;
        let model = test_model(IconTier::Unicode);
        let (_dir, mut state) = picker_fixture(lang);
        select_named(&mut state, "alpha.png", lang);
        assert!(state
            .preview
            .as_ref()
            .and_then(|info| info.pixels.as_ref())
            .is_some());

        let area = Rect::new(0, 0, 80, 24);
        let panel_rect = Rect::new(12, 4, 56, 16);
        let before = Buffer::empty(area);
        let mut kitty = Buffer::empty(area);
        draw_titled_with_preview(&mut kitty, &model, panel_rect, &state, "上传背景图片", true);
        assert_outside_untouched(&before, &kitty, panel_rect);

        let geom = mini_geometry(panel_rect, &state, lang);
        let preview = geom.preview.expect("56x16 preview column");
        let image = preview_image_rect(&geom).expect("56x16 preview image rect");
        assert!(image.width >= 8 && image.height >= 2);
        for y in image.y..image.y + image.height {
            for x in image.x..image.x + image.width {
                assert_eq!(
                    kitty[(x, y)].symbol(),
                    " ",
                    "Kitty image area must stay blank at ({x},{y})"
                );
            }
        }
        // Title, name and compact meta line stay above the image rectangle.
        let title = row_text(
            &kitty,
            Rect::new(preview.x, preview.y, preview.width, 1),
        );
        assert!(title.contains("预览"), "title row: {title:?}");
        let name = row_text(
            &kitty,
            Rect::new(preview.x, preview.y + 1, preview.width, 1),
        );
        assert!(name.contains("alpha.png"), "name row: {name:?}");
        let meta = row_text(
            &kitty,
            Rect::new(preview.x, preview.y + 2, preview.width, 1),
        );
        assert!(meta.contains("40×30"), "meta row: {meta:?}");
        assert!(image.y >= preview.y + 3);
        // Widths never bleed into the image area.
        assert_eq!(image.y, preview.y + 3);
        // Hints row unchanged and still the bottom content row.
        let hints = row_text(&kitty, geom.hints);
        assert!(hints.contains("取消"), "hints row: {hints:?}");
        assert_eq!(geom.hints.y, geom.content.y + geom.content.height - 1);
        // Separator column sits between list and preview.
        let sep_x = preview.x - 1;
        for y in geom.body.y..geom.body.y + geom.body.height {
            assert_eq!(kitty[(sep_x, y)].symbol(), model.glyphs.vline());
        }
        assert!(
            !cell_text(&kitty, area).contains('▀'),
            "Kitty mode must not paint half-block glyphs"
        );
    }

    #[test]
    fn non_kitty_mode_paints_clipped_half_blocks_only_inside_image_rect() {
        let lang = Lang::Cn;
        let model = test_model(IconTier::Unicode);
        let (_dir, mut state) = picker_fixture(lang);
        select_named(&mut state, "alpha.png", lang);
        let area = Rect::new(0, 0, 80, 24);
        let panel_rect = Rect::new(12, 4, 56, 16);
        let before = Buffer::empty(area);
        let mut buf = Buffer::empty(area);
        draw_titled_with_preview(&mut buf, &model, panel_rect, &state, "上传背景图片", false);
        assert_outside_untouched(&before, &buf, panel_rect);

        let geom = mini_geometry(panel_rect, &state, lang);
        let image = preview_image_rect(&geom).expect("preview image rect");
        let pixels = state
            .preview
            .as_ref()
            .and_then(|info| info.pixels.as_ref())
            .expect("pixel preview");
        assert!(
            pixels.width > image.width as u32,
            "fixture must exercise horizontal clipping ({} vs {})",
            pixels.width,
            image.width
        );

        let mut blocks = 0usize;
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                if buf[(x, y)].symbol() == "▀" {
                    let inside = x >= image.x
                        && x < image.x + image.width
                        && y >= image.y
                        && y < image.y + image.height;
                    assert!(inside, "half block outside preview image rect at ({x},{y})");
                    blocks += 1;
                }
            }
        }
        let expected_rows = (pixels.height / 2).min(image.height as u32);
        let expected_cols = pixels.width.min(image.width as u32);
        assert_eq!(blocks as u32, expected_rows * expected_cols);
        assert!(blocks > 0);

        // Text rows above the image remain text only.
        let preview = geom.preview.unwrap();
        let name = row_text(
            &buf,
            Rect::new(preview.x, preview.y + 1, preview.width, 1),
        );
        assert!(!name.contains('▀'));
        let hints = row_text(&buf, geom.hints);
        assert!(hints.contains("取消"));
    }

    #[test]
    fn xs_panel_without_preview_matches_legacy_draw_titled() {
        let lang = Lang::Cn;
        let model = test_model(IconTier::Unicode);
        let (_dir, mut state) = picker_fixture(lang);
        select_named(&mut state, "alpha.png", lang);
        // 46x12 terminal -> upload_panel_rect is 42x8 (inner 40, body 3).
        let area = Rect::new(0, 0, 46, 12);
        let panel_rect = Rect::new(2, 2, 42, 8);
        let geom_mini = mini_geometry(panel_rect, &state, lang);
        assert!(geom_mini.preview.is_none());
        assert!(preview_image_rect(&geom_mini).is_none());

        let mut legacy = Buffer::empty(area);
        draw_titled(&mut legacy, &model, panel_rect, &state, "上传背景图片");
        let mut mini = Buffer::empty(area);
        draw_titled_with_preview(&mut mini, &model, panel_rect, &state, "上传背景图片", true);
        let mut mini_fallback = Buffer::empty(area);
        draw_titled_with_preview(
            &mut mini_fallback,
            &model,
            panel_rect,
            &state,
            "上传背景图片",
            false,
        );

        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                assert_eq!(
                    legacy[(x, y)].symbol(),
                    mini[(x, y)].symbol(),
                    "xs symbol ({x},{y})"
                );
                assert_eq!(
                    legacy[(x, y)].style(),
                    mini[(x, y)].style(),
                    "xs style ({x},{y})"
                );
                assert_eq!(legacy[(x, y)].symbol(), mini_fallback[(x, y)].symbol());
                assert_eq!(legacy[(x, y)].style(), mini_fallback[(x, y)].style());
            }
        }
        let hints = row_text(&mini, geom_mini.hints);
        assert!(hints.contains("取消"), "hints row: {hints:?}");
        assert!(!cell_text(&mini, area).contains('▀'));
    }

    #[test]
    fn wide_mini_panel_renders_preview_text_and_never_overlaps_image_or_hints() {
        let lang = Lang::Cn;
        let model = test_model(IconTier::Unicode);
        let (_dir, mut state) = picker_fixture(lang);
        for (w, h, panel_x, panel_y) in [(56u16, 16u16, 4u16, 3u16), (72, 18, 2, 2)] {
            let area = Rect::new(0, 0, w + 8, h + 6);
            let panel_rect = Rect::new(panel_x, panel_y, w, h);
            let before = Buffer::empty(area);

            // Image selected: title, name, meta above the blank Kitty rect.
            select_named(&mut state, "alpha.png", lang);
            let mut buf = Buffer::empty(area);
            draw_titled_with_preview(&mut buf, &model, panel_rect, &state, "上传背景图片", true);
            assert_outside_untouched(&before, &buf, panel_rect);
            let geom = mini_geometry(panel_rect, &state, lang);
            let preview = geom.preview.expect("preview column");
            let image = preview_image_rect(&geom).expect("image rect");
            let title = row_text(
                &buf,
                Rect::new(preview.x, preview.y, preview.width, 1),
            );
            assert!(title.contains("预览"), "w={w} title: {title:?}");
            let name = row_text(
                &buf,
                Rect::new(preview.x, preview.y + 1, preview.width, 1),
            );
            assert!(name.contains("alpha.png"), "w={w} name: {name:?}");
            let meta = row_text(
                &buf,
                Rect::new(preview.x, preview.y + 2, preview.width, 1),
            );
            assert!(meta.contains("40×30"), "w={w} meta: {meta:?}");
            for y in image.y..image.y + image.height {
                for x in image.x..image.x + image.width {
                    assert_eq!(buf[(x, y)].symbol(), " ", "w={w} Kitty area must stay blank");
                }
            }
            let hints = row_text(&buf, geom.hints);
            assert!(hints.contains("取消"), "w={w} hints: {hints:?}");
            assert_eq!(geom.hints.y, geom.content.y + geom.content.height - 1);

            // Directory: folder hint text only, no pixels / no image request.
            select_named(&mut state, "folder", lang);
            let mut buf = Buffer::empty(area);
            draw_titled_with_preview(&mut buf, &model, panel_rect, &state, "上传背景图片", true);
            let geom = mini_geometry(panel_rect, &state, lang);
            let preview = geom.preview.expect("preview column");
            let name = row_text(
                &buf,
                Rect::new(preview.x, preview.y + 1, preview.width, 1),
            );
            assert!(name.contains("folder"), "w={w} folder name: {name:?}");
            let kind = row_text(
                &buf,
                Rect::new(preview.x, preview.y + 2, preview.width, 1),
            );
            assert!(kind.contains("目录"), "w={w} folder kind: {kind:?}");
            let image = preview_image_rect(&geom).expect("image rect");
            for y in image.y..image.y + image.height {
                for x in image.x..image.x + image.width {
                    assert_eq!(buf[(x, y)].symbol(), " ", "non-image keeps image area blank");
                }
            }
            assert!(!cell_text(&buf, area).contains('▀'));

            // Regular file: file hint text only.
            select_named(&mut state, "beta.txt", lang);
            let mut buf = Buffer::empty(area);
            draw_titled_with_preview(&mut buf, &model, panel_rect, &state, "上传背景图片", true);
            let geom = mini_geometry(panel_rect, &state, lang);
            let preview = geom.preview.expect("preview column");
            let kind = row_text(
                &buf,
                Rect::new(preview.x, preview.y + 2, preview.width, 1),
            );
            assert!(kind.contains("文件"), "w={w} file kind: {kind:?}");
            assert!(!cell_text(&buf, area).contains('▀'));
        }
    }
}

