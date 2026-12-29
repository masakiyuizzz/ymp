//! Settings full-window page (design §3.8, R3 layout): playing bar, title,
//! left section list (or top number chips on narrow), option rows with chips,
//! live spectrum preview, config path footer and hint line.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use super::{bold, clear_fill, fill, put_center, put_right, put_text, reset_cells, rule, text};
use super::overlays::panel;
use super::super::file_picker::{selection_window, LineEdit};
use super::super::help;
use super::super::layout::{Layout, SizeClass};
use super::super::model::Model;
use super::super::settings::{self, BgLibraryState, BgNameKind, RowKind};
use super::super::strings::{tr, tr_owned};
use crate::graphics::Protocol;
use crate::theme::TokenId;

#[derive(Debug, Clone, Default)]
pub struct SettingsGeom {
    pub sections: Vec<(Rect, usize)>,
    pub top_chips: Vec<(Rect, usize)>,
    pub rows: Vec<(Rect, Vec<(Rect, usize)>)>,
    /// Slider track rect per visible slider row, keyed by absolute row index.
    pub slider_tracks: Vec<(usize, Rect)>,
    /// Index of the first option row shown (scrolls to keep the selection visible).
    pub row_start: usize,
    pub content: Rect,
}

fn body_rect(layout: &Layout) -> Rect {
    let pad = layout.size.pad();
    let top = 3u16;
    let bottom = layout.rows.saturating_sub(2);
    Rect::new(pad, top, layout.cols.saturating_sub(pad * 2), bottom.saturating_sub(top))
}

fn left_width(size: SizeClass) -> u16 {
    match size {
        SizeClass::L | SizeClass::M => 22,
        SizeClass::S => 16,
        _ => 0,
    }
}

fn section_list_geom(model: &Model, layout: &Layout) -> (Vec<(Rect, usize)>, Rect) {
    let body = body_rect(layout);
    let lw = left_width(layout.size);
    if lw == 0 {
        // C / XS: top number chips. XS merges them into the title row and
        // drops the config-path footer so the body gets rows 2..rows-2 (M-5).
        if layout.size == SizeClass::Xs {
            let y = 1u16;
            let mut x = body.x + 6; // after "设置" (4 cols) + 2 gap
            let mut chips = Vec::new();
            let chip_limit = layout.cols.saturating_sub(body.x + 5);
            for i in 0..settings::SECTION_COUNT {
                let label = format!(" {} ", i + 1);
                let w = text::width(&label) as u16;
                if x + w > chip_limit {
                    break;
                }
                chips.push((Rect::new(x, y, w, 1), i));
                x += w + 1;
            }
            let content = Rect::new(body.x, 2, body.width, layout.rows.saturating_sub(3));
            return (chips, content);
        }
        let y = body.y;
        let mut x = body.x;
        let mut chips = Vec::new();
        let wide_chip = layout.cols >= 56;
        for i in 0..settings::SECTION_COUNT {
            let label = if wide_chip {
                format!(" {} {}", i + 1, settings::section_name(model.lang, i))
            } else {
                format!(" {} ", i + 1)
            };
            let w = text::width(&label) as u16;
            if x + w > body.x + body.width {
                break;
            }
            chips.push((Rect::new(x, y, w, 1), i));
            x += w + 1;
        }
        let content = Rect::new(body.x, body.y + 1, body.width, body.height.saturating_sub(1));
        return (chips, content);
    }
    let mut out = Vec::new();
    let item_h = 2u16;
    let max_items = (body.height / item_h).max(1) as usize;
    for i in 0..settings::SECTION_COUNT.min(max_items) {
        out.push((Rect::new(body.x, body.y + (i as u16) * item_h, lw, item_h), i));
    }
    let right_x = body.x + lw + 2;
    let right_w = body.x + body.width - right_x;
    let content = Rect::new(right_x, body.y, right_w.max(1), body.height);
    (out, content)
}

/// Track rect of a slider row: inline rows keep `label(14) + track + value`
/// on one line, narrow rows put the track + value under the label.
fn slider_track_rect(content: Rect, rect: Rect, inline: bool, value_cols: u16) -> Option<Rect> {
    let right = rect.x + rect.width;
    let (x0, y) = if inline {
        (rect.x + 2 + 14, rect.y)
    } else {
        if rect.height < 2 {
            return None;
        }
        (content.x + 2, rect.y + 1)
    };
    // The value label is right-aligned inside `value_cols` ending one column
    // before the row edge; leave one gap column between track and value.
    let value_x = right.saturating_sub(1 + value_cols);
    let end = value_x.saturating_sub(1);
    if end <= x0 + 1 {
        return None;
    }
    Some(Rect::new(x0, y, end - x0, 1))
}

/// Lay out the option rows of the current section inside `content`.
/// Only a window around the selected row is returned so narrow breakpoints
/// stay on screen without overlapping.
fn rows_geom(
    model: &Model,
    layout: &Layout,
    content: Rect,
) -> (Vec<(Rect, Vec<(Rect, usize)>)>, Vec<(usize, Rect)>, usize) {
    let section = model.settings.section;
    if section == 6 {
        return (Vec::new(), Vec::new(), 0);
    }
    let defs = settings::rows(model, section);
    let inline = content.width >= 52;
    let label_w: u16 = if inline { 14 } else { 0 };
    let row_h: u16 = if inline { 1 } else { 2 };
    // Narrow spectrum section reserves room for the 1-line preview caption + tray;
    // the appearance section reserves room for the live progress-bar preview.
    let reserve: u16 = if section == 2 && !inline && content.height >= 6 {
        3
    } else if section == 0 {
        appearance_preview_rows(layout, appearance_usable_content(layout, content))
    } else {
        0
    };
    let usable = if section == 0 {
        appearance_usable_content(layout, content)
    } else if section == 4 && layout.size != SizeClass::Xs {
        // The footer rule overlays the last content row on non-XS layouts; the
        // 21-row playback section keeps its last row (16 kHz) above the rule.
        Rect::new(
            content.x,
            content.y,
            content.width,
            content.height.saturating_sub(1),
        )
    } else {
        content
    };
    let bottom = usable.y + usable.height.saturating_sub(reserve);
    let capacity = (bottom.saturating_sub(content.y) / row_h.max(1)).max(1) as usize;
    let sel = model.settings.row.min(defs.len().saturating_sub(1));
    let start = if sel >= capacity { sel + 1 - capacity } else { 0 };
    let mut out = Vec::new();
    let mut tracks = Vec::new();
    let mut y = content.y;
    for (index, def) in defs.iter().enumerate().skip(start) {
        if y + row_h > bottom {
            break;
        }
        let rect = Rect::new(content.x, y, content.width, row_h);
        let mut chips = Vec::new();
        let chip_y = if inline { y } else { y + 1 };
        let chip_x0 = if inline { content.x + 2 + label_w } else { content.x + 2 };
        if def.kind == RowKind::Slider {
            if let Some(slider) = def.slider.as_ref() {
                if let Some(track) = slider_track_rect(content, rect, inline, slider.value_cols) {
                    tracks.push((index, track));
                }
            }
        } else if chip_y < bottom {
            let mut x = chip_x0;
            let end = content.x + content.width;
            for (ci, label) in def.chips.iter().enumerate() {
                if x >= end {
                    break;
                }
                // Single-value action/info chips (file names, folder paths) are
                // clipped to the remaining width instead of vanishing whole.
                let piece = if def.chips.len() == 1 && def.kind != RowKind::Chips {
                    let max = end.saturating_sub(x + 2) as usize;
                    if max == 0 {
                        break;
                    }
                    format!(" {} ", text::truncate(label, max))
                } else {
                    format!(" {label} ")
                };
                let w = text::width(&piece) as u16;
                if x + w > end {
                    break;
                }
                if matches!(def.kind, RowKind::Chips | RowKind::Action | RowKind::Info) {
                    chips.push((Rect::new(x, chip_y, w, 1), ci));
                }
                x += w + 1;
            }
        }
        out.push((rect, chips));
        y += row_h;
    }
    (out, tracks, start)
}

pub fn geom(model: &Model, layout: &Layout) -> SettingsGeom {
    let (sections, content) = section_list_geom(model, layout);
    let (rows, slider_tracks, row_start) = rows_geom(model, layout, content);
    let top_chips = if left_width(layout.size) == 0 { sections.clone() } else { Vec::new() };
    let sections = if left_width(layout.size) == 0 { Vec::new() } else { sections };
    SettingsGeom { sections, top_chips, rows, slider_tracks, row_start, content }
}

pub fn draw(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let size = layout.size;
    let pad = size.pad();
    // Row 0: playing bar. Row 1: title + right progress.
    let badge = format!("{} {}/{}", tr(lang, "层", "Layer"), model.layer_number(), model.layer_total());
    super::playing_bar(buf, model, ctx, layout.cols, &badge);
    if layout.rows < 6 {
        return;
    }
    let xs = size == SizeClass::Xs;
    if xs {
        // XS: compact title + section number on row 1; numeric chips follow.
        let _ = put_text(buf, pad, 1, layout.cols, tr(lang, "设置", "Settings"), bold(pal.fg(TokenId::TextPrimary)));
        let right = format!("{} / {}", model.settings.section + 1, settings::SECTION_COUNT);
        put_right(buf, layout.cols.saturating_sub(pad), 1, text::width(&right) as u16, &right, pal.fg(TokenId::TextSecondary));
    } else {
        let mut x = pad;
        x += put_text(buf, x, 1, layout.cols, tr(lang, "设置", "Settings"), bold(pal.fg(TokenId::TextPrimary)));
        put_text(buf, x + 1, 1, layout.cols.saturating_sub(x + 1), tr(lang, "SETTINGS", "SETTINGS"), pal.fg(TokenId::TextMuted));
        let head_note = tr(lang, "改动即时生效", "Changes apply at once");
        let right = format!("{} / {} · {}", model.settings.section + 1, settings::SECTION_COUNT, settings::section_name(lang, model.settings.section));
        let rw = text::width(&right) as u16;
        put_right(buf, layout.cols.saturating_sub(pad), 1, rw, &right, pal.fg(TokenId::TextSecondary));
        let note_w = text::width(head_note).min((layout.cols.saturating_sub(pad * 2 + rw as u16 + 14 + 8)) as usize) as u16;
        if note_w > 0 {
            put_right(buf, layout.cols.saturating_sub(pad + rw + 3), 1, note_w, head_note, pal.fg(TokenId::TextMuted));
        }
        rule(buf, Rect::new(pad, 2, layout.cols.saturating_sub(pad * 2), 1), pal.fg(TokenId::BorderSubtle), "─");
    }

    let g = geom(model, layout);
    let lang_cn = crate::i18n::Lang::Cn;
    let _ = lang_cn;
    // Left section list (L/M/S).
    for (rect, i) in &g.sections {
        let selected = *i == model.settings.section;
        let base = if selected {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgBase)
        };
        fill(buf, *rect, base);
        if selected {
            put_text(buf, rect.x, rect.y, 1, "▍", bold(pal.fg(TokenId::AccentPrimary)));
        }
        let name = format!("{} {}", i + 1, settings::section_name(lang, *i));
        put_text(buf, rect.x + 1, rect.y, rect.width.saturating_sub(1), &name, if selected { bold(base) } else { base });
        if rect.height > 1 {
            let sub = settings::section_sub(lang, *i);
            let sub_style = if selected { pal.pair(TokenId::TextSecondary, TokenId::BgSelection) } else { pal.fg(TokenId::TextMuted) };
            put_text(buf, rect.x + 3, rect.y + 1, rect.width.saturating_sub(3), sub, sub_style);
        }
    }
    // Top number chips (C / XS).
    for (rect, i) in &g.top_chips {
        let selected = *i == model.settings.section;
        let label = if layout.cols >= 56 {
            format!(" {} {}", i + 1, settings::section_name(lang, *i))
        } else {
            format!(" {} ", i + 1)
        };
        let style = if selected {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        fill(buf, *rect, style);
        put_text(buf, rect.x, rect.y, rect.width, &label, style);
    }

    // Right content.
    let content = g.content;
    if content.width < 4 || content.height < 1 {
        return;
    }
    let section = model.settings.section;
    if section == 6 {
        draw_keymap(buf, model, content);
    } else if xs && section == 2 {
        draw_xs_spectrum(buf, model, ctx, content);
    } else {
        let defs = settings::rows(model, section);
        let pulse = settings::pulse(model, ctx.now);
        let inline = content.width >= 52;
        let width_label: u16 = if inline { 14 } else { 0 };
        for (index, def) in defs.iter().enumerate().skip(g.row_start) {
            let Some((rect, chips)) = g.rows.get(index - g.row_start) else {
                break;
            };
            if rect.y >= content.y + content.height {
                break;
            }
            let selected = index == model.settings.row;
            let base = if selected {
                pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
            } else {
                pal.pair(TokenId::TextPrimary, TokenId::BgBase)
            };
            fill(buf, *rect, base);
            if selected {
                put_text(buf, rect.x, rect.y, 1, "▸", bold(pal.fg(TokenId::AccentPrimary)));
            }
            let label_style = if selected { bold(base) } else { pal.fg(TokenId::TextSecondary) };
            let label_w = if inline { width_label } else { rect.width.saturating_sub(2) };
            put_text(buf, rect.x + 2, rect.y, label_w, &def.label, label_style);
            // Slider rows draw a filled track + thumb + value label; chips
            // (and the narrow two-line guard below) are for chip rows only.
            if def.kind == RowKind::Slider {
                if let (Some(slider), Some((_, track))) = (
                    def.slider.as_ref(),
                    g.slider_tracks.iter().find(|(row_index, _)| *row_index == index),
                ) {
                    draw_slider(buf, model, slider, *track, selected);
                }
            } else {
            // Chips.
            if !inline {
                if rect.height < 2 {
                    continue;
                }
            }
            for (chip_rect, ci) in chips {
                let Some(label) = def.chips.get(*ci) else {
                    continue;
                };
                let piece = format!(" {label} ");
                let active = def.kind == RowKind::Chips && *ci == def.active;
                let style = if def.kind == RowKind::Action {
                    pal.fg(TokenId::AccentSecondary)
                } else if def.kind == RowKind::Info {
                    pal.fg(TokenId::TextSecondary)
                } else if active {
                    pal.tag(TokenId::AccentPrimary)
                } else if selected {
                    pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
                } else {
                    pal.pair(TokenId::TextMuted, TokenId::BgSurface)
                };
                // Pulse highlight on the active chip right after a change.
                let style = if active && pulse > 0.0 {
                    let mut s = style;
                    if pulse > 0.5 {
                        s = s.add_modifier(ratatui::style::Modifier::UNDERLINED);
                    }
                    s
                } else {
                    style
                };
                fill(buf, *chip_rect, style);
                put_text(buf, chip_rect.x, chip_rect.y, chip_rect.width, &piece, style);
            }
            }
            // Short hint under the selected row when there is a free line.
            // Narrow (XS) layouts render the selected row's hint in the bottom
            // hint line via draw_xs_hints instead, never twice.
            if inline && selected && !def.hint.is_empty() {
                let next_y = g.rows.get(index - g.row_start + 1).map(|(r, _)| r.y).unwrap_or(content.y + content.height);
                let hy = rect.y + rect.height;
                if hy < content.y + content.height && next_y > hy {
                    put_text(buf, content.x + 2, hy, content.width.saturating_sub(2), &def.hint, pal.fg(TokenId::TextMuted));
                }
            }
            let _ = pulse;
        }
        // Appearance: live progress-bar style preview under the option rows.
        if section == 0 {
            draw_appearance_preview(buf, model, layout, content, &defs, model.settings.row, pulse);
        }
        // Spectrum live preview under the option rows.
        if section == 2 {
            let used_bottom = g.rows.last().map(|(r, _)| r.y + r.height).unwrap_or(content.y);
            let preview_h = match size {
                SizeClass::L => 8,
                SizeClass::M | SizeClass::S => 6,
                SizeClass::C => 3,
                _ => 2,
            };
            let bottom = content.y + content.height;
            let avail = bottom.saturating_sub(used_bottom + 2);
            let ph = preview_h.min(avail);
            if ph >= 2 {
                let title_y = used_bottom + 1;
                let cfg = &model.cfg.graphics;
                let on = |v: bool| tr(lang, if v { "开" } else { "关" }, if v { "On" } else { "Off" });
                let summary = format!(
                    "{} · {} · {} {} · {} {} · {} {} · {} {} · {} {}",
                    tr(lang, "实时预览", "Live preview"),
                    cfg.spectrum_style.as_str(),
                    cfg.spectrum_bands,
                    tr(lang, "频段", "bands"),
                    cfg.spectrum_rows,
                    tr(lang, "行", "rows"),
                    tr(lang, "平滑", "smooth"),
                    cfg.spectrum_smoothing,
                    tr(lang, "峰值帽", "peaks"),
                    on(cfg.spectrum_peaks),
                    tr(lang, "镜像", "mirror"),
                    on(cfg.spectrum_mirror)
                );
                put_text(buf, content.x, title_y, content.width, &summary, pal.fg(TokenId::TextMuted));
                let tray = Rect::new(content.x, title_y + 1, content.width, ph);
                let tray_bg = pal.bg(TokenId::BgSurface);
                clear_fill(buf, tray, tray_bg);
                if model.show_spectrum {
                    let phase = if model.anim.enabled { model.visual_phase } else { 0.0 };
                    let opts = super::stage::spectrum_opts(model, phase);
                    super::super::spectrum::draw_spectrum(buf, tray, &model.spectrum.bands, &model.spectrum.peaks, &opts);
                } else {
                    put_center(buf, tray, tray.y + tray.height / 2, tr(lang, "频谱已关闭", "Spectrum is off"), pal.fg(TokenId::TextMuted));
                }
                if pulse > 0.0 {
                    rule(buf, Rect::new(tray.x, tray.y, tray.width, 1), pal.fg(TokenId::AccentPrimary), "─");
                }
                let tip = tr(lang, "点样式或按 z 循环 8 种 · 改选项实时预览", "Click a style or press z to cycle · changes preview live");
                let ty = title_y + 1 + ph;
                if ty < bottom {
                    put_text(buf, content.x, ty, content.width, tip, pal.fg(TokenId::TextMuted));
                }
            }
        }
    }

    // XS has no rule/path footer: the freed rows go to the option rows and
    // the 2-row preview tray, and the single hint line stays untruncated.
    if xs {
        draw_xs_hints(buf, model, layout);
        draw_subviews(buf, model, ctx);
        return;
    }

    // Footer: config path + hint line.
    let w = layout.cols.saturating_sub(pad * 2);
    let fy = layout.rows.saturating_sub(3);
    rule(buf, Rect::new(pad, fy, w, 1), pal.fg(TokenId::BorderSubtle), "─");
    put_text(buf, pad, layout.rows.saturating_sub(2), w, "~/.config/ym/ymp/config.toml", pal.fg(TokenId::TextMuted));
    let hint = tr(lang, "j/k 分区 · h/l 选项 · 1–7 跳区 · z 样式 · Esc 关闭", "j/k section · h/l option · 1–7 jump · z style · Esc close");
    put_text(buf, pad, layout.rows.saturating_sub(1), w, hint, pal.fg(TokenId::HintLabel));
    draw_subviews(buf, model, ctx);
    let _ = Style::default();
}

/// Draw one slider row: filled played track (`━`), round thumb (`●`),
/// remaining track (`─`) and the right-aligned value label.
fn draw_slider(
    buf: &mut Buffer,
    model: &Model,
    slider: &settings::SliderDef,
    track: Rect,
    selected: bool,
) {
    if track.width == 0 || track.height == 0 {
        return;
    }
    let pal = &model.palette;
    let w = track.width as usize;
    let thumb = ((slider.ratio() * (w.saturating_sub(1)) as f32).round() as usize)
        .min(w.saturating_sub(1));
    let played_style = bold(pal.fg(TokenId::AccentPrimary));
    if thumb > 0 {
        put_text(buf, track.x, track.y, thumb as u16, &"━".repeat(thumb), played_style);
    }
    put_text(buf, track.x + thumb as u16, track.y, 1, "●", played_style);
    let rest = w.saturating_sub(thumb + 1);
    if rest > 0 {
        put_text(
            buf,
            track.x + thumb as u16 + 1,
            track.y,
            rest as u16,
            &"─".repeat(rest),
            pal.fg(TokenId::ProgressTrack),
        );
    }
    let value_style = if selected {
        bold(pal.fg(TokenId::TextPrimary))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    put_text(
        buf,
        track.x + track.width + 1,
        track.y,
        slider.value_cols.max(text::width(&slider.text) as u16),
        &slider.text,
        value_style,
    );
}

fn draw_keymap(buf: &mut Buffer, model: &Model, content: Rect) {
    let pal = &model.palette;
    let lang = model.lang;
    let groups = help::build(model);
    let mut lines: Vec<(bool, String, String)> = Vec::new();
    for group in &groups {
        lines.push((true, group.title.to_string(), String::new()));
        for entry in &group.entries {
            if entry.bound {
                lines.push((false, entry.keys.clone(), entry.label.to_string()));
            }
        }
        lines.push((false, String::new(), String::new()));
    }
    let total = lines.len();
    let visible = content.height as usize;
    let max_scroll = total.saturating_sub(visible);
    let scroll = model.settings.scroll.min(max_scroll);
    let mut y = content.y;
    for (is_group, keys, label) in lines.iter().skip(scroll).take(visible) {
        if *is_group {
            put_text(buf, content.x, y, content.width, &format!("▍{keys}"), bold(pal.fg(TokenId::AccentSecondary)));
        } else if !keys.is_empty() || !label.is_empty() {
            put_text(buf, content.x + 1, y, 16, keys, bold(pal.fg(TokenId::HintKey)));
            if content.width > 19 {
                put_text(buf, content.x + 18, y, content.width.saturating_sub(18), label, pal.fg(TokenId::TextSecondary));
            }
        }
        y += 1;
    }
    if max_scroll > 0 {
        let pos = format!("{}/{}", scroll + 1, max_scroll + 1);
        let pw = text::width(&pos) as u16;
        put_right(buf, content.x + content.width, content.y + content.height.saturating_sub(1), pw, &pos, pal.fg(TokenId::TextMuted));
    }
    let _ = lang;
}


// ---- XS (46×12) compact rendering (M-5) -----------------------------------

fn xs_chip(
    buf: &mut Buffer,
    model: &Model,
    x: u16,
    y: u16,
    label: &str,
    padded: bool,
    active: bool,
    selected: bool,
    pulse: f32,
) -> u16 {
    let pal = &model.palette;
    let piece = if padded { format!(" {label} ") } else { label.to_string() };
    let w = text::width(&piece) as u16;
    let mut style = if active {
        pal.tag(TokenId::AccentPrimary)
    } else if selected {
        pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
    } else {
        pal.pair(TokenId::TextMuted, TokenId::BgSurface)
    };
    if active && pulse > 0.0 && pulse > 0.5 {
        style = style.add_modifier(ratatui::style::Modifier::UNDERLINED);
    }
    fill(buf, Rect::new(x, y, w, 1), style);
    put_text(buf, x, y, w, &piece, style);
    w
}

fn xs_label(buf: &mut Buffer, model: &Model, x: u16, y: u16, label: &str, selected: bool) -> u16 {
    let pal = &model.palette;
    let style = if selected {
        bold(pal.fg(TokenId::AccentSecondary))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    put_text(buf, x, y, 12, label, style)
}

fn draw_xs_pair(
    buf: &mut Buffer,
    model: &Model,
    x: u16,
    y: u16,
    w: u16,
    defs: &[settings::RowDef],
    first: usize,
    second: usize,
    selected_row: usize,
    pulse: f32,
) {
    let pal = &model.palette;
    let right = x + w;
    if selected_row == first || selected_row == second {
        put_text(buf, x, y, 1, "▸", bold(pal.fg(TokenId::AccentPrimary)));
    }
    let mut cx = x + 1;
    for row in [first, second] {
        let Some(def) = defs.get(row) else { continue };
        if cx >= right {
            break;
        }
        let sel = selected_row == row;
        cx += xs_label(buf, model, cx, y, &def.label, sel) + 1;
        for (ci, label) in def.chips.iter().enumerate() {
            let cw = text::width(label) as u16;
            if cx + cw > right {
                break;
            }
            cx += xs_chip(buf, model, cx, y, label, false, ci == def.active, sel, pulse) + 1;
        }
        cx += 1;
    }
}

/// XS spectrum section: header + live-preview summary, style chips wrapped
/// over two lines (all 8 visible), bands, three paired option rows (rows /
/// peaks, smooth / mirror, fps / enabled) and the 2-row preview tray.
fn draw_xs_spectrum(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, content: Rect) {
    let pal = &model.palette;
    let lang = model.lang;
    let cfg = &model.cfg.graphics;
    let x = content.x;
    let w = content.width;
    let right = x + w;
    if w < 20 || content.height < 8 {
        return;
    }
    let defs = settings::rows(model, 2);
    if defs.len() < 8 {
        return;
    }
    let selected = model.settings.row.min(7);
    let pulse = settings::pulse(model, ctx.now);
    // Header row + live preview summary (keeps the "实时预览" caption).
    let hy = content.y;
    let lw = put_text(
        buf,
        x,
        hy,
        w,
        &format!("▍{}", settings::section_name(lang, 2)),
        bold(pal.fg(TokenId::AccentSecondary)),
    );
    let summary = tr_owned(
        lang,
        format!("{} · {} · {}段", tr(lang, "实时预览", "Live preview"), cfg.spectrum_style.as_str(), cfg.spectrum_bands),
        format!("{} · {} · {} bands", tr(lang, "实时预览", "Live preview"), cfg.spectrum_style.as_str(), cfg.spectrum_bands),
    );
    let max_sum = w.saturating_sub(lw + 2);
    if max_sum > 4 {
        let sw = text::width(&summary).min(max_sum as usize) as u16;
        if sw > 0 {
            put_right(buf, right, hy, sw, &summary, pal.fg(TokenId::TextMuted));
        }
    }
    let label_x = x + 1;
    let chip_x = x + 6;
    // Style row (idx 0): chips wrap onto a second line when needed.
    let style_y = content.y + 1;
    let style_sel = selected == 0;
    if style_sel {
        put_text(buf, x, style_y, 1, "▸", bold(pal.fg(TokenId::AccentPrimary)));
    }
    let _ = xs_label(buf, model, label_x, style_y, &defs[0].label, style_sel);
    let mut cy = style_y;
    let mut cx = chip_x;
    for (ci, label) in defs[0].chips.iter().enumerate() {
        let cw = text::width(label) as u16 + 2;
        if cx + cw > right {
            cy += 1;
            cx = chip_x;
        }
        if cy > style_y + 1 {
            break;
        }
        cx += xs_chip(buf, model, cx, cy, label, true, ci == defs[0].active, style_sel, pulse) + 1;
    }
    // Bands row (idx 1).
    let bands_y = content.y + 3;
    let bands_sel = selected == 1;
    if bands_sel {
        put_text(buf, x, bands_y, 1, "▸", bold(pal.fg(TokenId::AccentPrimary)));
    }
    let _ = xs_label(buf, model, label_x, bands_y, &defs[1].label, bands_sel);
    let mut cx = chip_x;
    for (ci, label) in defs[1].chips.iter().enumerate() {
        let cw = text::width(label) as u16 + 2;
        if cx + cw > right {
            break;
        }
        cx += xs_chip(buf, model, cx, bands_y, label, true, ci == defs[1].active, bands_sel, pulse) + 1;
    }
    // Paired option rows: rows / peak caps, smoothing / mirror, fps / enabled.
    let mut y = content.y + 4;
    for (a, b) in [(2usize, 4usize), (3, 5), (6, 7)] {
        draw_xs_pair(buf, model, x, y, w, &defs, a, b, selected, pulse);
        y += 1;
    }
    // 2-row preview tray at the bottom of the content area.
    if y + 2 <= content.y + content.height {
        let tray = Rect::new(x, y, w, 2);
        let tray_bg = pal.bg(TokenId::BgSurface);
        clear_fill(buf, tray, tray_bg);
        if model.show_spectrum {
            let phase = if model.anim.enabled { model.visual_phase } else { 0.0 };
            let opts = super::stage::spectrum_opts(model, phase);
            super::super::spectrum::draw_spectrum(buf, tray, &model.spectrum.bands, &model.spectrum.peaks, &opts);
        } else {
            put_center(buf, tray, tray.y, tr(lang, "频谱已关闭", "Spectrum is off"), pal.fg(TokenId::TextMuted));
        }
    }
}

fn draw_xs_hints(buf: &mut Buffer, model: &Model, layout: &Layout) {
    let y = layout.rows.saturating_sub(1);
    if y == 0 || !model.cfg.ui.show_help_hints {
        return;
    }
    let pal = &model.palette;
    let lang = model.lang;
    let items: [(String, &'static str); 4] = [
        ("1–7".into(), tr(lang, "分区", "sec")),
        ("h/l".into(), tr(lang, "选项", "opt")),
        ("z".into(), tr(lang, "样式", "style")),
        ("Esc".into(), tr(lang, "关闭", "close")),
    ];
    clear_fill(
        buf,
        Rect::new(0, y, layout.cols, 1),
        pal.pair(TokenId::HintLabel, TokenId::BgBase),
    );
    put_text(buf, 0, y, 1, "▍", pal.fg(TokenId::BorderSubtle));
    let pad = layout.size.pad();
    // A selected option row's own hint wins on XS (e.g. the backdrop preview
    // row explains Enter / press-and-hold instead of the generic key list).
    if model.settings.section != 6 {
        if let Some(hint) = settings::rows(model, model.settings.section)
            .get(model.settings.row)
            .map(|def| def.hint.clone())
            .filter(|hint| !hint.is_empty())
        {
            put_text(
                buf,
                pad,
                y,
                layout.cols.saturating_sub(pad),
                &hint,
                pal.fg(TokenId::HintLabel),
            );
            return;
        }
    }
    let mut x = pad;
    let end = layout.cols.saturating_sub(pad);
    let last = items.len().saturating_sub(1);
    for (index, (key, label)) in items.iter().enumerate() {
        let piece = format!("{key} {label}");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        let kw = put_text(buf, x, y, w, key, pal.fg(TokenId::HintKey));
        put_text(buf, x + kw, y, w.saturating_sub(kw), " ", pal.fg(TokenId::HintLabel));
        put_text(buf, x + kw + 1, y, w.saturating_sub(kw + 1), label, pal.fg(TokenId::HintLabel));
        x += w;
        if index < last && x + 3 <= end {
            put_text(buf, x, y, 3, " · ", pal.fg(TokenId::TextMuted));
            x += 3;
        }
    }
}

/// Preview tray rect (used by the mouse click pulse / tests).
pub fn preview_tray(model: &Model, layout: &Layout) -> Option<Rect> {
    if model.settings.section != 2 {
        return None;
    }
    let g = geom(model, layout);
    let content = g.content;
    if layout.size == SizeClass::Xs {
        if content.height < 9 {
            return None;
        }
        return Some(Rect::new(content.x, content.y + 7, content.width, 2));
    }

    let used_bottom = g.rows.last().map(|(r, _)| r.y + r.height).unwrap_or(content.y);
    let preview_h = match layout.size {
        SizeClass::L => 8,
        SizeClass::M | SizeClass::S => 6,
        SizeClass::C => 3,
        _ => 2,
    };
    let bottom = content.y + content.height;
    let avail = bottom.saturating_sub(used_bottom + 2);
    let ph = preview_h.min(avail);
    if ph < 2 {
        return None;
    }
    let title_y = used_bottom + 1;
    Some(Rect::new(content.x, title_y + 1, content.width, ph))
}

// ---- appearance: live progress-bar style preview ----------------------------

/// The footer rule overlays the last content row on non-XS layouts, so the
/// appearance preview (and its row window) stays one row above it.
fn appearance_usable_content(layout: &Layout, content: Rect) -> Rect {
    if layout.size == SizeClass::Xs {
        content
    } else {
        Rect::new(
            content.x,
            content.y,
            content.width,
            content.height.saturating_sub(1),
        )
    }
}

fn appearance_preview_rows(layout: &Layout, content: Rect) -> u16 {
    if content.height < 4 {
        return 0;
    }
    let _ = layout;
    if content.width < 52 {
        // XS: one compact line (style name + bar).
        1
    } else if content.height >= 10 {
        // L / M / S / C: caption + bar + hint line.
        3
    } else {
        // Very short window: caption + bar only.
        2
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppearancePreview {
    pub caption: Option<Rect>,
    pub bar: Rect,
    pub hint: Option<Rect>,
    pub compact: bool,
}

/// Rectangles of the appearance section's progress-bar preview (bottom of the
/// option area, never overlapping the scrolling rows).
pub fn appearance_preview(layout: &Layout, content: Rect) -> Option<AppearancePreview> {
    let content = appearance_usable_content(layout, content);
    let reserve = appearance_preview_rows(layout, content);
    if reserve == 0 || content.height < reserve + 1 {
        return None;
    }
    let bottom = content.y + content.height;
    match reserve {
        1 => Some(AppearancePreview {
            caption: None,
            bar: Rect::new(content.x, bottom - 1, content.width, 1),
            hint: None,
            compact: true,
        }),
        2 => Some(AppearancePreview {
            caption: Some(Rect::new(content.x, bottom - 2, content.width, 1)),
            bar: Rect::new(content.x, bottom - 1, content.width, 1),
            hint: None,
            compact: false,
        }),
        _ => Some(AppearancePreview {
            caption: Some(Rect::new(content.x, bottom - 3, content.width, 1)),
            bar: Rect::new(content.x, bottom - 2, content.width, 1),
            hint: Some(Rect::new(content.x, bottom - 1, content.width, 1)),
            compact: false,
        }),
    }
}

/// Bar rect of the appearance progress preview (used by tests).
#[allow(dead_code)]
pub fn progress_preview_rect(model: &Model, layout: &Layout) -> Option<Rect> {
    if model.settings.section != 0 {
        return None;
    }
    let g = geom(model, layout);
    appearance_preview(layout, g.content).map(|preview| preview.bar)
}

fn draw_appearance_preview(
    buf: &mut Buffer,
    model: &Model,
    layout: &Layout,
    content: Rect,
    defs: &[settings::RowDef],
    selected_row: usize,
    pulse: f32,
) {
    let Some(preview) = appearance_preview(layout, content) else {
        return;
    };
    let pal = &model.palette;
    let lang = model.lang;
    let cfg = &model.cfg;
    let style = cfg.ui.progress_style;
    // Fixed 1:24 / 4:46 sample so the bar shows played / head / track parts.
    const SAMPLE_POS_MS: u64 = 84_000;
    const SAMPLE_DUR_MS: u64 = 286_000;
    let t1 = super::fmt_time_config(SAMPLE_POS_MS, cfg.ui.time_format);
    let t2 = super::fmt_time_config(SAMPLE_DUR_MS, cfg.ui.time_format);
    let tray_bg = pal.bg(TokenId::BgSurface);
    clear_fill(buf, preview.bar, tray_bg);
    if preview.compact {
        let name = style.as_str();
        let sw = put_text(
            buf,
            preview.bar.x,
            preview.bar.y,
            preview.bar.width.min(8),
            name,
            bold(pal.fg(TokenId::AccentSecondary)),
        );
        let x = preview.bar.x + sw + 1;
        let w = (preview.bar.x + preview.bar.width).saturating_sub(x);
        if w >= 6 {
            super::footer::draw_progress(
                buf,
                model,
                Rect::new(x, preview.bar.y, w, 1),
                SAMPLE_POS_MS,
                SAMPLE_DUR_MS,
            );
        }
        return;
    }
    if let Some(caption) = preview.caption {
        let label = format!(
            "{} · {} · {} / {}",
            tr(lang, "实时预览", "Live preview"),
            style.as_str(),
            t1,
            t2
        );
        let cap_style = if pulse > 0.0 {
            pal.fg(TokenId::AccentSecondary)
        } else {
            pal.fg(TokenId::TextMuted)
        };
        put_text(buf, caption.x, caption.y, caption.width, &label, cap_style);
    }
    super::footer::draw_progress(buf, model, preview.bar, SAMPLE_POS_MS, SAMPLE_DUR_MS);
    if let Some(hint_rect) = preview.hint {
        let hint = defs
            .get(selected_row)
            .map(|def| def.hint.as_str())
            .filter(|hint| !hint.is_empty())
            .unwrap_or(tr(
                lang,
                "Enter 只看背景 · 长按本行预览",
                "Enter: backdrop only · press & hold this row",
            ));
        put_text(buf, hint_rect.x, hint_rect.y, hint_rect.width, hint, pal.fg(TokenId::TextMuted));
    }
}

// ---- settings sub-views: background library, upload picker, naming, delete --

/// Scrim under the settings sub-views (library, upload picker, naming and
/// delete modals), matching the sheet / modal scrims: while a Kitty
/// negative-z backdrop image is active keep the underlay glyphs and cell
/// backgrounds untouched and only dim them so the image stays visible;
/// otherwise tint the whole window with the opaque `BgScrim` fill.
fn draw_scrim(buf: &mut Buffer, model: &Model, layout: &Layout) {
    if model.background_image_active {
        fill(buf, layout.full, Style::default().add_modifier(Modifier::DIM));
        return;
    }
    let pal = &model.palette;
    clear_fill(
        buf,
        layout.full,
        pal.pair(TokenId::TextSecondary, TokenId::BgScrim)
            .add_modifier(Modifier::DIM),
    );
}

/// Centered panel for the background library sub-view.
pub fn library_panel_rect(layout: &Layout) -> Rect {
    let width = layout.cols.saturating_sub(4).clamp(24, 64).min(layout.cols);
    let height = layout.rows.saturating_sub(4).clamp(8, 16).min(layout.rows);
    layout.centered(width, height)
}

/// List area inside the library panel (caption above, hint/error below).
pub fn library_list_rect(layout: &Layout) -> Option<Rect> {
    let rect = library_panel_rect(layout);
    let inner = Rect::new(
        rect.x + 1,
        rect.y + 2,
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(3),
    );
    if inner.width < 4 || inner.height < 3 {
        return None;
    }
    Some(Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 2))
}

/// Small centered panel for the mini yazi upload picker (never full-window).
pub fn upload_panel_rect(layout: &Layout) -> Rect {
    let width = layout.cols.saturating_sub(4).clamp(24, 72).min(layout.cols);
    let height = layout.rows.saturating_sub(4).clamp(8, 18).min(layout.rows);
    layout.centered(width, height)
}

/// Centered naming modal (upload name / rename).
pub fn name_panel_rect(layout: &Layout) -> Rect {
    let width = layout.cols.saturating_sub(4).clamp(24, 60).min(layout.cols);
    let height = layout.rows.saturating_sub(2).clamp(8, 10).min(layout.rows);
    layout.centered(width, height)
}

/// Centered delete confirmation modal.
pub fn delete_panel_rect(layout: &Layout) -> Rect {
    let width = layout.cols.saturating_sub(4).clamp(24, 56).min(layout.cols);
    let height = layout.rows.saturating_sub(2).clamp(8, 9).min(layout.rows);
    layout.centered(width, height)
}

/// Clickable chips of the delete confirmation (0 = confirm, 1 = cancel).
pub fn delete_chip_rects(model: &Model, layout: &Layout) -> Vec<(Rect, usize)> {
    let rect = delete_panel_rect(layout);
    let inner = Rect::new(
        rect.x + 1,
        rect.y + 2,
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(3),
    );
    if inner.width == 0 || inner.height < 3 {
        return Vec::new();
    }
    let lang = model.lang;
    let labels = [
        format!(" {} ", tr(lang, "Enter 删除", "Enter delete")),
        format!(" {} ", tr(lang, "Esc 取消", "Esc cancel")),
    ];
    let y = inner.y + inner.height.saturating_sub(2);
    let mut x = inner.x;
    let mut out = Vec::new();
    for (index, label) in labels.iter().enumerate() {
        let w = text::width(label) as u16;
        if x + w > inner.x + inner.width {
            break;
        }
        out.push((Rect::new(x, y, w, 1), index));
        x += w + 2;
    }
    out
}

fn draw_subviews(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    if model.settings.bg_name.is_some() {
        draw_bg_name_modal(buf, model, ctx);
    } else if let Some(name) = model.settings.bg_delete.clone() {
        draw_bg_delete_modal(buf, model, ctx, &name);
    } else if let Some(state) = model.settings.bg_upload.as_ref() {
        draw_bg_upload(buf, model, ctx, state);
    } else if let Some(lib) = model.settings.bg_library.as_ref() {
        draw_bg_library(buf, model, ctx, lib);
    }
}

fn draw_bg_upload(
    buf: &mut Buffer,
    model: &Model,
    ctx: &super::DrawCtx,
    state: &super::super::file_picker::FilePicker,
) {
    let layout = ctx.layout;
    draw_scrim(buf, model, layout);
    let rect = upload_panel_rect(layout);
    let title = tr(model.lang, "上传背景图片", "Upload background image");
    super::file_picker::draw_titled_with_preview(
        buf,
        model,
        rect,
        state,
        title,
        ctx.cover.graphics.proto == Protocol::Kitty,
    );
}

fn draw_bg_library(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, lib: &BgLibraryState) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    draw_scrim(buf, model, layout);
    let rect = library_panel_rect(layout);
    let title = tr_owned(
        lang,
        format!("背景库 · {}", settings::slot_label(lang, lib.slot)),
        format!("Backdrop library · {}", settings::slot_label(lang, lib.slot)),
    );
    let inner = panel(buf, model, rect, &title);
    if inner.width < 8 || inner.height < 2 {
        return;
    }
    let other = if lib.slot == settings::BG_SLOT_STAGE {
        settings::BG_SLOT_NORMAL
    } else {
        settings::BG_SLOT_STAGE
    };
    let current = settings::slot_image_name(model, lib.slot).to_string();
    let other_name = settings::slot_image_name(model, other).to_string();
    // Caption: count + current choice + scroll position.
    let current_label = if current.is_empty() {
        tr(lang, "未选择", "None")
    } else {
        current.as_str()
    };
    let caption = tr_owned(
        lang,
        format!("{} 张图片 · 当前：{}", lib.entries.len(), current_label),
        format!("{} images · current: {}", lib.entries.len(), current_label),
    );
    put_text(buf, inner.x, inner.y, inner.width, &caption, pal.fg(TokenId::TextMuted));
    let list = Rect::new(
        inner.x,
        inner.y + 1,
        inner.width,
        inner.height.saturating_sub(2),
    );
    let total = lib.entries.len();
    let visible = list.height as usize;
    if total == 0 {
        put_center(
            buf,
            list,
            list.y + list.height / 2,
            tr(lang, "背景库是空的 · 按 u 上传图片", "Library is empty · press u to upload"),
            pal.fg(TokenId::TextMuted),
        );
    } else {
        let scroll = selection_window(lib.scroll, lib.sel.min(total - 1), visible.max(1), total);
        for row in 0..visible {
            let index = scroll + row;
            let Some(name) = lib.entries.get(index) else {
                break;
            };
            let y = list.y + row as u16;
            let selected = index == lib.sel;
            let base = if selected {
                pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
            } else {
                pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
            };
            fill(buf, Rect::new(list.x, y, list.width, 1), base);
            if selected {
                put_text(buf, list.x, y, 1, "▸", bold(pal.fg(TokenId::AccentPrimary)));
            }
            let badge = if *name == current {
                Some(tr(lang, "当前", "in use"))
            } else if *name == other_name {
                Some(settings::slot_label(lang, other))
            } else {
                None
            };
            let badge_w = badge
                .map(|badge| text::width(badge).min(list.width as usize / 2) as u16)
                .unwrap_or(0);
            let name_max = list.width.saturating_sub(3 + badge_w + if badge.is_some() { 1 } else { 0 });
            put_text(
                buf,
                list.x + 2,
                y,
                name_max.max(1),
                name,
                if selected { bold(base) } else { base },
            );
            if let Some(badge) = badge {
                put_right(
                    buf,
                    list.x + list.width.saturating_sub(1),
                    y,
                    badge_w,
                    badge,
                    pal.fg(TokenId::AccentSecondary),
                );
            }
        }
    }
    let hint_y = inner.y + inner.height.saturating_sub(1);
    if let Some(error) = &lib.error {
        put_text(buf, inner.x, hint_y, inner.width, error, pal.fg(TokenId::StateDanger));
    } else {
        let full_hint = tr(
            lang,
            "j/k 选择 · Enter 应用 · u 上传 · r 重命名 · d 删除 · Esc 返回",
            "j/k · Enter apply · u upload · r rename · d delete · Esc back",
        );
        // Fits the 40-column inner width of the 46x12 panel and still names
        // every action, including delete.
        let compact_hint = tr(
            lang,
            "Enter选 · u上传 · r改名 · d删 · Esc返回",
            "Enter ok · u up · r name · d del · Esc",
        );
        let hint = if text::width(full_hint) <= inner.width as usize {
            full_hint
        } else {
            compact_hint
        };
        put_text(buf, inner.x, hint_y, inner.width, hint, pal.fg(TokenId::HintLabel));
    }
}

/// Render a single-line edit with the caret kept inside `width` columns.
/// Returns `(visible text, caret column)`.
fn name_edit_view(edit: &LineEdit, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    let cursor = edit.cursor.min(edit.text.len());
    let before: Vec<char> = edit.text[..cursor].chars().collect();
    let after: Vec<char> = edit.text[cursor..].chars().collect();
    let cursor_cols: usize = before.iter().map(|ch| text::width(&ch.to_string())).sum();
    let mut start_cols = 0usize;
    let mut skip = 0usize;
    while cursor_cols.saturating_sub(start_cols) >= width && skip < before.len() {
        start_cols += text::width(&before[skip].to_string());
        skip += 1;
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in before.iter().skip(skip) {
        let w = text::width(&ch.to_string());
        if used + w > width {
            break;
        }
        out.push(*ch);
        used += w;
    }
    let caret = used.min(width.saturating_sub(1));
    for ch in &after {
        let w = text::width(&ch.to_string());
        if used + w > width {
            break;
        }
        out.push(*ch);
        used += w;
    }
    (out, caret)
}

fn draw_bg_name_modal(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let Some(state) = model.settings.bg_name.as_ref() else {
        return;
    };
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    draw_scrim(buf, model, layout);
    let rect = name_panel_rect(layout);
    let (title, prompt) = match &state.kind {
        BgNameKind::Upload { source, .. } => {
            let from = source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            (
                tr(lang, "上传背景图片 · 命名", "Upload backdrop · name"),
                tr_owned(lang, format!("来源：{from}"), format!("From: {from}")),
            )
        }
        BgNameKind::Rename { old_name, .. } => (
            tr(lang, "重命名背景图片", "Rename backdrop"),
            tr_owned(lang, format!("原名：{old_name}"), format!("Current: {old_name}")),
        ),
    };
    let inner = panel(buf, model, rect, title);
    if inner.width < 10 || inner.height < 3 {
        return;
    }
    let mut y = inner.y;
    put_text(buf, inner.x, y, inner.width, &prompt, pal.fg(TokenId::TextMuted));
    y += 1;
    // Input row: `> name` + fixed `.ext`.
    let ext = state.ext().to_string();
    let ext_text = format!(".{ext}");
    let ext_w = text::width(&ext_text) as u16;
    let field_bg = pal.pair(TokenId::TextPrimary, TokenId::BgBase);
    clear_fill(buf, Rect::new(inner.x, y, inner.width, 1), field_bg);
    put_text(buf, inner.x, y, 2, "> ", bold(pal.fg(TokenId::AccentPrimary)));
    let show_ext = inner.width >= 2 + ext_w + 8;
    let field_w = if show_ext {
        inner.width.saturating_sub(2 + ext_w)
    } else {
        inner.width.saturating_sub(2)
    };
    let (view, caret) = name_edit_view(&state.text, field_w as usize);
    let used = put_text(buf, inner.x + 2, y, field_w, &view, bold(field_bg));
    if show_ext {
        let ext_x = inner.x + 2 + used;
        let room = (inner.x + inner.width).saturating_sub(ext_x);
        if room >= ext_w {
            put_text(
                buf,
                ext_x,
                y,
                ext_w,
                &ext_text,
                bold(pal.fg(TokenId::TextSecondary)),
            );
        }
    }
    // Block caret drawn on the cell under the cursor (never hides a glyph).
    let caret_x = inner.x + 2 + caret as u16;
    if caret_x < inner.x + 2 + field_w && caret_x < inner.x + inner.width {
        buf[(caret_x, y)].set_style(
            pal.pair(TokenId::BgBase, TokenId::AccentPrimary)
                .add_modifier(Modifier::BOLD),
        );
    }
    y += 2;
    if let Some(error) = &state.error {
        put_text(buf, inner.x, y, inner.width, error, pal.fg(TokenId::StateDanger));
    } else {
        let note = tr(
            lang,
            "名称用于切换 · 文件保存在背景库",
            "The name labels it in the library",
        );
        put_text(buf, inner.x, y, inner.width, note, pal.fg(TokenId::TextMuted));
    }
    let hint_y = inner.y + inner.height.saturating_sub(1);
    let hint = tr(lang, "Enter 确认 · Esc 返回", "Enter confirm · Esc back");
    put_text(buf, inner.x, hint_y, inner.width, hint, pal.fg(TokenId::HintLabel));
}

fn draw_bg_delete_modal(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, name: &str) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    draw_scrim(buf, model, layout);
    let rect = delete_panel_rect(layout);
    let title = tr(lang, "删除背景图片", "Delete backdrop");
    let inner = panel(buf, model, rect, title);
    if inner.width < 10 || inner.height < 3 {
        return;
    }
    let ask = tr_owned(lang, format!("确定删除 {name}？"), format!("Delete {name}?"));
    put_text(buf, inner.x, inner.y, inner.width, &ask, bold(pal.fg(TokenId::TextPrimary)));
    if inner.height >= 3 {
        let note = tr(
            lang,
            "被背景槽引用时会同时清除",
            "Slot references are cleared too",
        );
        put_text(buf, inner.x, inner.y + 1, inner.width, note, pal.fg(TokenId::TextMuted));
    }
    for (chip_rect, index) in delete_chip_rects(model, layout) {
        let label = if index == 0 {
            format!(" {} ", tr(lang, "Enter 删除", "Enter delete"))
        } else {
            format!(" {} ", tr(lang, "Esc 取消", "Esc cancel"))
        };
        let style = if index == 0 {
            pal.tag(TokenId::StateDanger)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        fill(buf, chip_rect, style);
        put_text(buf, chip_rect.x, chip_rect.y, chip_rect.width, &label, style);
    }
}

// ---- backdrop-only preview ------------------------------------------------

/// Backdrop-only preview: no chrome at all. On Kitty every cell is reset so
/// the negative-z background image shows through; elsewhere the window is a
/// plain bg.base sheet with one minimal hint line. A transient one-line hint
/// (values / why a key did nothing) fades after a couple of seconds.
pub fn draw_bg_preview(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let full = layout.full;
    reset_cells(buf, full);
    // Only a background that actually made it to the Kitty layer (visible
    // image present, kitty_z effective) justifies a fully blank preview; on
    // Kitty with preset none / a missing custom file / kitty_z off the window
    // would otherwise be an unexplained blank sheet after the hint fades.
    let show_image = model.bg_supported && model.background_image_active;
    if !show_image {
        clear_fill(buf, full, pal.pair(TokenId::TextSecondary, TokenId::BgBase));
    }
    // Transient hint (entry keys / live values) first; once it fades a Kitty
    // preview is pure backdrop and a non-Kitty one keeps one minimal line.
    let hint = settings::preview_hint(model, ctx.now)
        .map(str::to_string)
        .or_else(|| {
            if show_image {
                None
            } else {
                Some(
                    tr(
                        lang,
                        "背景预览 · 无背景图 · Esc 退出",
                        "Backdrop preview · no image backdrop · Esc exits",
                    )
                    .to_string(),
                )
            }
        });
    if let Some(hint) = hint {
        let y = layout.rows.saturating_sub(1);
        put_center(
            buf,
            Rect::new(0, y, layout.cols, 1),
            y,
            &hint,
            pal.fg(TokenId::TextMuted),
        );
    }
}
