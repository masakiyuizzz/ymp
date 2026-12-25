//! Settings page (s view → Settings): scrollable list of themes, language,
//! background image controls and a few common toggles.

use ratatui::layout::Rect;
use ratatui::Frame;

use crate::theme::TokenId;

use super::super::model::Model;
use super::super::settings::{self, SettingsAction, SliderKind};
use super::super::text;
use super::{bold, fill, put, DrawCtx, Row};

fn marker(model: &Model, selected: bool, current: bool) -> (&'static str, TokenId) {
    if selected {
        (model.glyphs.focus_bar(), TokenId::StateFocus)
    } else if current {
        (model.glyphs.bullet(), TokenId::AccentPrimary)
    } else {
        (" ", TokenId::BorderSubtle)
    }
}

fn draw_slider(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    label: &str,
    kind: SliderKind,
    value: f32,
    display: &str,
    selected: bool,
) {
    let pal = &model.palette;
    let width = rect.width as usize;
    if width == 0 {
        return;
    }
    let hit = settings::slider_hit(rect);
    let (min, max, _) = kind.range();
    let fraction = ((value - min) / (max - min).max(f32::EPSILON)).clamp(0.0, 1.0);
    let (mark, mark_token) = marker(model, selected, false);
    let label_style = if selected {
        bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    let mut row = Row::new()
        .text(mark, pal.fg(mark_token), text::width(mark))
        .spaces(1);
    let label_end = hit.minus.x.max(rect.x + 2);
    let label_w = label_end.saturating_sub(rect.x) as usize;
    row = row.text(label, label_style, label_w.saturating_sub(2).max(1));
    let pad_to = |row: Row, target: u16| -> Row {
        let used = rect.x + row.used() as u16;
        if used < target {
            row.spaces((target - used) as usize)
        } else {
            row
        }
    };
    row = pad_to(row, hit.minus.x);
    let key_style = if selected {
        pal.pair(TokenId::HintKey, TokenId::BgSelection)
    } else {
        pal.fg(TokenId::HintKey)
    };
    let value_style = if selected {
        bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
    } else {
        pal.fg(TokenId::AccentSecondary)
    };
    row = row.text("[-]", key_style, hit.minus.width as usize);
    if let Some(bar) = hit.bar {
        row = pad_to(row, bar.x);
        let bw = bar.width as usize;
        let filled = ((fraction * bw as f32).round() as usize).min(bw);
        let full = model.glyphs.vol_full();
        let empty = model.glyphs.vol_empty();
        let fill_style = if selected {
            pal.pair(TokenId::AccentPrimary, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::AccentPrimary)
        };
        let track_style = if selected {
            pal.pair(TokenId::BorderStrong, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::BorderSubtle)
        };
        row = row
            .text(&full.repeat(filled), fill_style, filled)
            .text(&empty.repeat(bw.saturating_sub(filled)), track_style, bw.saturating_sub(filled));
    }
    row = pad_to(row, hit.value.x);
    let value_text = format!(
        "{:>width$}",
        text::truncate(display, hit.value.width.max(1) as usize),
        width = hit.value.width.max(1) as usize
    );
    row = row.text(&value_text, value_style, hit.value.width as usize);
    row = pad_to(row, hit.plus.x);
    row = row.text("[+]", key_style, hit.plus.width as usize);
    put(frame, rect, row.finish(width));
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let Some(area) = ctx.layout.list else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = area.width as usize;
    let visible = settings::visible_rows(ctx.layout);
    let lines = settings::lines(model);
    let scroll = model.settings.scroll;
    let edit_active = model.settings.edit.is_some();

    for offset in 0..visible {
        let index = scroll + offset;
        let Some(line) = lines.get(index) else {
            break;
        };
        let y = area.y + offset as u16;
        let row_rect = Rect::new(area.x, y, area.width, 1);
        if line.header {
            let row = Row::new()
                .text(model.glyphs.focus_bar(), pal.fg(TokenId::AccentSecondary), 1)
                .spaces(1)
                .text(&line.label, bold(pal.fg(TokenId::AccentSecondary)), width.saturating_sub(2))
                .finish(width);
            put(frame, row_rect, row);
            continue;
        }
        let selected = index == model.settings.sel;
        if selected {
            fill(frame, row_rect, pal.bg(TokenId::BgSelection));
        }
        if edit_active
            && selected
            && matches!(line.action, Some(SettingsAction::ImportBackground))
        {
            if let Some(edit) = &model.settings.edit {
                let row = Row::new()
                    .text("> ", pal.fg(TokenId::AccentPrimary), 2)
                    .text(
                        &format!("{}_", edit.text),
                        bold(pal.fg(TokenId::TextPrimary)),
                        width.saturating_sub(2),
                    )
                    .finish(width);
                put(frame, row_rect, row);
                continue;
            }
        }
        if let Some((kind, value, display)) = &line.slider {
            draw_slider(frame, model, row_rect, &line.label, *kind, *value, display, selected);
            continue;
        }
        let (mark, mark_token) = marker(model, selected, line.current);
        let mark_style = if selected {
            pal.fg(mark_token)
        } else {
            pal.fg(mark_token)
        };
        let label_style = if selected {
            bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
        } else if line.current {
            bold(pal.fg(TokenId::TextPrimary))
        } else {
            pal.fg(TokenId::TextSecondary)
        };
        let value_style = if selected {
            pal.pair(TokenId::AccentPrimary, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::AccentPrimary)
        };
        let value_text = text::truncate(&line.value, (width / 2).max(1));
        let value_w = text::width(&value_text);
        let prefix_w = text::width(mark) + 1;
        let label_budget = width.saturating_sub(prefix_w + value_w + 1).max(1);
        let row = Row::new()
            .text(mark, mark_style, prefix_w)
            .spaces(1)
            .text(&line.label, label_style, label_budget)
            .pad_to(width.saturating_sub(value_w))
            .text(&value_text, value_style, value_w)
            .finish(width);
        put(frame, row_rect, row);
    }

    // Footer hint / status row (last row of the list rect).
    if area.height >= 2 {
        if let Some((message, warning)) = settings::footer_hint(model) {
            let style = if warning {
                pal.fg(TokenId::StateWarning)
            } else {
                pal.fg(TokenId::TextMuted)
            };
            let text_line = text::truncate(&message, width);
            let row = Row::new()
                .text(&text_line, style, width)
                .finish(width);
            put(
                frame,
                Rect::new(area.x, area.y + area.height - 1, area.width, 1),
                row,
            );
        }
    }
}
