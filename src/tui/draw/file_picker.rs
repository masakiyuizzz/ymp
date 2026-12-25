//! Rendering for the yazi-style file / folder picker overlay.
//!
//! All rows and areas come from file_picker::geometry so drawing and mouse
//! hit-testing share one layout. Everything is clipped to the panel's content
//! rows; sizes below 80 columns drop the sidebar/preview and keep the list,
//! breadcrumb and buttons usable.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui::Frame;

use crate::i18n::Lang;
use crate::theme::{ColorDepth, TokenId};

use super::super::file_picker::{
    display_path, format_modified, geometry, hint_buttons, human_size, selection_window,
    sidebar_item_rects, EntryKind, FileEntry, FilePicker, LineEdit, PickerButton, PickerGeometry,
    PickerInput, PickerMode, PreviewInfo, PreviewPixels,
};
use super::super::model::Model;
use super::super::strings::tr;
use super::super::style::IconTier;
use super::super::text;
use super::overlays::panel;
use super::{bold, fill, put, Row};

pub fn draw(frame: &mut Frame, model: &Model, rect: Rect, state: &FilePicker) {
    let lang = model.lang;
    let title = match state.mode {
        PickerMode::Image => tr(lang, "选择背景图片", "Choose background image"),
        PickerMode::Folder => tr(lang, "选择曲库文件夹", "Choose library folder"),
    };
    let _ = panel(frame, model, rect, title);
    let geom = geometry(rect, state, lang);
    if geom.content.width == 0 || geom.content.height == 0 {
        return;
    }
    draw_top(frame, model, &geom, state, lang);
    if let Some(row) = geom.filter_row {
        draw_filter_row(frame, model, row, state, lang);
    }
    if let Some(row) = geom.error_row {
        if let Some(error) = &state.error {
            let width = row.width as usize;
            put(
                frame,
                row,
                Row::new()
                    .text(&text::truncate(error, width), model.palette.fg(TokenId::StateDanger), width)
                    .finish(width),
            );
        }
    }
    draw_body(frame, model, &geom, state, lang);
    draw_hints(frame, model, &geom, state, lang);
}

fn draw_top(frame: &mut Frame, model: &Model, geom: &PickerGeometry, state: &FilePicker, lang: Lang) {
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
        put(frame, row_rect, row);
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
    put(frame, row_rect, row.finish(width));
}

fn draw_filter_row(
    frame: &mut Frame,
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
    put(frame, row_rect, row);
}

fn draw_body(frame: &mut Frame, model: &Model, geom: &PickerGeometry, state: &FilePicker, lang: Lang) {
    let pal = &model.palette;
    let body = geom.body;
    if body.width == 0 || body.height == 0 {
        return;
    }
    if let Some(sidebar) = geom.sidebar {
        draw_sidebar(frame, model, geom, state, lang);
        let x = sidebar.x + sidebar.width;
        let glyph = model.glyphs.vline();
        for y in body.y..body.y + body.height {
            put(
                frame,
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
                frame,
                Rect::new(x, y, 1, 1),
                Row::new()
                    .text(glyph, pal.fg(TokenId::BorderSubtle), 1)
                    .finish(1),
            );
        }
    }
    draw_list(frame, model, geom, state);
    draw_preview(frame, model, geom, state, lang);
}

fn draw_sidebar(
    frame: &mut Frame,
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
        frame,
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
            fill(frame, row_rect, pal.bg(TokenId::BgSelection));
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
            frame,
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

fn draw_list(frame: &mut Frame, model: &Model, geom: &PickerGeometry, state: &FilePicker) {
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
            frame,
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
            fill(frame, row_rect, pal.bg(TokenId::BgSelection));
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
        put(frame, row_rect, row.finish(width));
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
                frame,
                Rect::new(x, list.y + row as u16, 1, 1),
                Row::new().text(glyph, style, 1).finish(1),
            );
        }
    }
}

fn draw_preview(
    frame: &mut Frame,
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
        frame,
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
            frame,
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
        frame,
        rect,
        &mut y,
        &title_text,
        bold(pal.fg(TokenId::TextPrimary)),
    );
    match info.kind {
        EntryKind::Dir | EntryKind::Parent => {
            preview_line(
                frame,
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
                preview_line(frame, rect, &mut y, &stats_text, pal.fg(TokenId::TextSecondary));
            }
            preview_line(
                frame,
                rect,
                &mut y,
                &display_path(&info.path, state.home.as_deref()),
                pal.fg(TokenId::TextMuted),
            );
            if let Some(note) = &info.note {
                preview_line(frame, rect, &mut y, note, pal.fg(TokenId::StateWarning));
            } else if info.sub_entries.is_empty() && info.dir_stats.is_some() {
                preview_line(
                    frame,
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
                    preview_line(frame, rect, &mut y, name, pal.fg(TokenId::TextSecondary));
                }
            }
        }
        EntryKind::Image => {
            let kind_line = match info.image_dims {
                Some((w, h)) => format!("{} · {w}×{h}", image_format_label(info)),
                None => tr(lang, "图片", "Image").to_string(),
            };
            preview_line(frame, rect, &mut y, &kind_line, pal.fg(TokenId::AccentSecondary));
            let meta = format!(
                "{} · {}",
                human_size(info.size),
                format_modified(info.modified)
            );
            preview_line(frame, rect, &mut y, &meta, pal.fg(TokenId::TextSecondary));
            preview_line(
                frame,
                rect,
                &mut y,
                &display_path(&info.path, state.home.as_deref()),
                pal.fg(TokenId::TextMuted),
            );
            if let Some(note) = &info.note {
                preview_line(frame, rect, &mut y, note, pal.fg(TokenId::StateWarning));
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
                    draw_pixels(frame, rect, &mut y, pixels);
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
            preview_line(frame, rect, &mut y, &kind_line, pal.fg(TokenId::AccentSecondary));
            let meta = format!(
                "{} · {}",
                human_size(info.size),
                format_modified(info.modified)
            );
            preview_line(frame, rect, &mut y, &meta, pal.fg(TokenId::TextSecondary));
            preview_line(
                frame,
                rect,
                &mut y,
                &display_path(&info.path, state.home.as_deref()),
                pal.fg(TokenId::TextMuted),
            );
            if state.mode == PickerMode::Image {
                preview_line(
                    frame,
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

fn draw_pixels(frame: &mut Frame, rect: Rect, y: &mut u16, pixels: &PreviewPixels) {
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
            frame,
            Rect::new(px, *y + row as u16, pixels.width as u16, 1),
            line.finish(pixels.width as usize),
        );
    }
    *y = y.saturating_add(cell_rows as u16);
}

fn preview_line(frame: &mut Frame, rect: Rect, y: &mut u16, value: &str, style: Style) {
    if *y >= rect.y + rect.height {
        return;
    }
    let width = rect.width as usize;
    let piece = text::truncate(value, width);
    put(
        frame,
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
    frame: &mut Frame,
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
                frame,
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
    put(frame, geom.hints, row.finish(width));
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
