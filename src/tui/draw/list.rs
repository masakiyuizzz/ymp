//! LEDGER list: banner / search bar / breadcrumb, rows, scrollbar
//! (design §4.2–§4.5).

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::Frame;

use crate::config::Density;
use crate::daemon::protocol::format_mm_ss;
use crate::theme::TokenId;

use super::super::layout::WidthTier;
use super::super::model::{Focus, Model, Row as ListRow};
use super::super::strings::tr;
use super::{fill, put, DrawCtx, Row};

#[derive(Debug, Clone, Copy)]
struct Cols {
    bar: usize,
    index: usize,
    title: usize,
    artist: usize,
    album: usize,
    duration: usize,
}

fn columns(width: usize, tier: WidthTier, density: Density) -> Cols {
    let bar = 2usize;
    let index = if width < 60 { 2 } else { 3 };
    let duration = 5usize;
    let gap = 2usize;
    let fixed = bar + 1 + index + gap + duration;
    let rest = width.saturating_sub(fixed + gap);
    let show_album = matches!(tier, WidthTier::W1 | WidthTier::W2 | WidthTier::W3)
        && density != Density::Compact;
    if show_album {
        let title = rest * 46 / 100;
        let artist = rest * 27 / 100;
        let album = rest.saturating_sub(title + artist + gap * 2);
        Cols {
            bar,
            index,
            title,
            artist,
            album,
            duration,
        }
    } else {
        let title = rest * 58 / 100;
        let artist = rest.saturating_sub(title + gap);
        Cols {
            bar,
            index,
            title,
            artist: if artist < 6 { 0 } else { artist },
            album: 0,
            duration,
        }
    }
}

fn first_line(frame: &mut Frame, model: &Model, ctx: &DrawCtx, area: Rect) -> u16 {
    let pal = &model.palette;
    let width = area.width as usize;
    // Priority: error banner > search bar > breadcrumb > column header.
    if let Some(banner) = &model.banner {
        let shake = model.anim.shake_offset(ctx.now);
        let row = Row::new()
            .tag(pal, "ERROR", TokenId::StateDanger)
            .spaces(1)
            .text_fit(&banner.message, pal.fg(TokenId::TextPrimary), width)
            .spaces(1)
            .text("[x]", pal.fg(TokenId::HintKey), 3);
        let x = if shake < 0 {
            area.x
        } else {
            area.x + shake as u16
        };
        put(frame, Rect::new(x, area.y, area.width, 1), row.finish(width));
        return 1;
    }
    if model.searching || model.filter_active {
        let cursor = if model.searching { "\u{258f}" } else { "" };
        let query = if model.query.is_empty() {
            tr(model.lang, "(空)", "(empty)").to_string()
        } else {
            model.query.clone()
        };
        let matches = model.rows.len();
        let total = model.snapshot.tracks.len();
        let hint = if model.rows.is_empty() {
            tr(model.lang, "[esc] 清除", "[esc] clear").to_string()
        } else {
            format!(
                "{matches}/{total} {}  [enter] {}  [esc] {}",
                tr(model.lang, "匹配", "matches"),
                tr(model.lang, "播放", "play"),
                tr(model.lang, "清除", "clear")
            )
        };
        let style = if model.rows.is_empty() {
            pal.fg(TokenId::StateWarning)
        } else {
            pal.fg(TokenId::TextSecondary)
        };
        let row = Row::new()
            .text(model.glyphs.focus_bar(), pal.fg(TokenId::AccentPrimary), 1)
            .spaces(1)
            .text(tr(model.lang, "过滤", "filter"), pal.fg(TokenId::TextMuted), 6)
            .spaces(1)
            .text_fit(&format!("{query}{cursor}"), pal.fg(TokenId::TextPrimary), width)
            .spaces(1)
            .text(&hint, style, width);
        put(frame, Rect::new(area.x, area.y, area.width, 1), row.finish(width));
        return 1;
    }
    if !model.drill.is_empty() {
        let crumb = model.breadcrumb().join(" / ");
        let count = model.rows.len();
        let hint = format!(
            "{} {}  [enter] {}  [a] {}",
            count,
            tr(model.lang, "首", "tracks"),
            tr(model.lang, "进入", "enter"),
            tr(model.lang, "整组入队", "queue group")
        );
        let row = Row::new()
            .text(&crumb, pal.fg(TokenId::TextSecondary), width)
            .spaces(2)
            .text_fit(&hint, pal.fg(TokenId::TextMuted), width);
        put(frame, Rect::new(area.x, area.y, area.width, 1), row.finish(width));
        return 1;
    }
    let cols = columns(width, ctx.layout.width_tier, model.cfg.ui.density);
    let mut row = Row::new().spaces(cols.bar + 1);
    row = row
        .text_fit("#", pal.fg(TokenId::TextMuted), width)
        .pad_to(cols.bar + 1 + cols.index + 2)
        .text_fit(tr(model.lang, "曲名", "Title"), pal.fg(TokenId::TextMuted), width)
        .pad_to(cols.bar + 1 + cols.index + 2 + cols.title + 2);
    if cols.artist > 0 {
        row = row
            .text_fit(tr(model.lang, "艺术家", "Artist"), pal.fg(TokenId::TextMuted), width)
            .pad_to(cols.bar + 1 + cols.index + 2 + cols.title + 2 + cols.artist + 2);
    }
    if cols.album > 0 {
        row = row
            .text_fit(tr(model.lang, "专辑", "Album"), pal.fg(TokenId::TextMuted), width)
            .pad_to(
                cols.bar + 1 + cols.index + 2 + cols.title + 2 + cols.artist + 2 + cols.album + 2,
            );
    }
    let row = row
        .text_fit(tr(model.lang, "时长", "Time"), pal.fg(TokenId::TextMuted), width)
        .finish(width);
    put(frame, Rect::new(area.x, area.y, area.width, 1), row);
    1
}

/// Rows the list always spends on its first line (banner / search bar /
/// breadcrumb / column header). The click hit-test imports this.
pub const FIRST_LINE_ROWS: u16 = 1;

/// Clickable row rectangle of the list, shaped exactly like `draw` lays it
/// out: the first line is reserved for banner/search/breadcrumb/columns.
pub fn rows_rect(layout: &super::super::layout::Layout) -> Option<Rect> {
    let area = layout.list?;
    if area.width == 0 || area.height <= FIRST_LINE_ROWS {
        return None;
    }
    Some(Rect::new(
        area.x,
        area.y + FIRST_LINE_ROWS,
        area.width,
        area.height - FIRST_LINE_ROWS,
    ))
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let Some(area) = ctx.layout.list else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pal = &model.palette;
    let focused = model.focus == Focus::List && model.overlays.is_empty();
    let used = first_line(frame, model, ctx, area);
    let rows_area = Rect::new(
        area.x,
        area.y + used,
        area.width,
        area.height.saturating_sub(used),
    );
    if rows_area.height == 0 {
        return;
    }
    let width = rows_area.width as usize;
    let cols = columns(width, ctx.layout.width_tier, model.cfg.ui.density);
    let visible = rows_area.height as usize;
    let offset = model.offset.min(model.rows.len().saturating_sub(1));
    let current = model.current_path();
    let now = ctx.now;

    for line in 0..visible {
        let index = offset + line;
        if index >= model.rows.len() {
            break;
        }
        let y = rows_area.y + line as u16;
        let selected = index == model.sel;
        let row = &model.rows[index];
        let mut builder = Row::new();

        match row {
            ListRow::Track(track_index) => {
                let Some(track) = model.snapshot.tracks.get(*track_index) else {
                    continue;
                };
                let path = track.path.to_string_lossy().into_owned();
                let playing = current.as_deref() == Some(path.as_str());
                let unplayable = track.error.is_some();

                let bar_style = if playing {
                    pal.fg(TokenId::StatePlaying)
                } else if selected && focused {
                    pal.fg(TokenId::StateFocus)
                } else if selected {
                    pal.fg(TokenId::BorderStrong)
                } else {
                    pal.fg(TokenId::BorderSubtle)
                };
                let bar = model.glyphs.focus_bar().repeat(cols.bar);
                builder = builder.text(&bar, bar_style, cols.bar).spaces(1);

                let number = format!("{:>width$}", index + 1, width = cols.index);
                let number_style = if playing || selected {
                    pal.fg(TokenId::TextSecondary)
                } else {
                    pal.fg(TokenId::TextMuted)
                };
                builder = builder.text(&number, number_style, cols.index).spaces(2);

                let title_style = if unplayable {
                    pal.fg(TokenId::TextMuted)
                } else if playing {
                    super::bold(pal.fg(TokenId::TextPrimary))
                } else {
                    pal.fg(TokenId::TextPrimary)
                };
                builder = builder.text(&track.display_title(), title_style, cols.title).spaces(2);

                if cols.artist > 0 {
                    builder = builder
                        .text(&track.artist, pal.fg(TokenId::TextSecondary), cols.artist)
                        .spaces(2);
                }
                if cols.album > 0 {
                    builder = builder
                        .text(&track.album, pal.fg(TokenId::TextSecondary), cols.album)
                        .spaces(2);
                }

                let duration = if playing {
                    format_mm_ss(model.position_ms() / 1000 * 1000)
                } else if track.duration_ms == 0 {
                    "--:--".to_string()
                } else {
                    format_mm_ss(track.duration_ms)
                };
                let duration_style = if playing || selected {
                    pal.fg(TokenId::TextSecondary)
                } else {
                    pal.fg(TokenId::TextMuted)
                };
                builder = builder.text(&duration, duration_style, cols.duration);

                if unplayable {
                    builder = builder.spaces(1).tag(pal, "ERR", TokenId::StateDanger);
                } else if model
                    .new_tags
                    .get(&path)
                    .map(|until| now < *until)
                    .unwrap_or(false)
                {
                    builder = builder.spaces(1).tag(pal, "NEW", TokenId::StateInfo);
                }
                if playing && width >= 80 {
                    builder = builder.spaces(1).text(
                        &format!("{}{}", model.glyphs.vol_full().repeat(2), model.glyphs.vol_empty()),
                        pal.fg(TokenId::AccentPrimary),
                        3,
                    );
                }
            }
            ListRow::Group(group) => {
                let muted = if selected {
                    pal.fg(TokenId::TextSecondary)
                } else {
                    pal.fg(TokenId::TextMuted)
                };
                builder = builder
                    .text(model.glyphs.group_open(), muted, 3)
                    .spaces(1)
                    .text(
                        &group.title,
                        super::bold(pal.fg(TokenId::TextPrimary)),
                        width / 2,
                    )
                    .spaces(2)
                    .text_fit(&group.subtitle, muted, width)
                    .spaces(2)
                    .text(
                        &format!(
                            "{} {} · {}",
                            group.count(),
                            tr(model.lang, "首", "tracks"),
                            format_mm_ss(group.total_duration_ms)
                        ),
                        pal.fg(TokenId::TextSecondary),
                        width,
                    );
            }
        }

        // Fill the selection background BEFORE writing the glyphs; the spans
        // only carry a foreground colour, so the selected text keeps its own
        // colour on top of the selection background (never overwritten).
        let line_style = if selected {
            pal.bg(TokenId::BgSelection)
        } else if matches!(row, ListRow::Group(_)) && !model.background_image_active {
            pal.bg(TokenId::BgSurface)
        } else {
            Style::default()
        };
        if selected || (matches!(row, ListRow::Group(_)) && !model.background_image_active) {
            fill(frame, Rect::new(rows_area.x, y, rows_area.width, 1), line_style);
        }
        put(frame, Rect::new(rows_area.x, y, rows_area.width, 1), builder.finish(width));
    }

    // Scrollbar (design §4.4).
    if model.rows.len() > visible && visible > 0 {
        let track_x = rows_area.x + rows_area.width.saturating_sub(1);
        let ratio = offset as f64 / (model.rows.len() - visible).max(1) as f64;
        let thumb = (ratio * (visible - 1) as f64).round() as usize;
        for line in 0..visible {
            let glyph = if line == thumb {
                model.glyphs.vol_full()
            } else {
                model.glyphs.vline()
            };
            let style = if line == thumb {
                pal.fg(TokenId::BorderStrong)
            } else {
                pal.fg(TokenId::BorderSubtle)
            };
            let row = Row::new().text(glyph, style, 1);
            put(frame, Rect::new(track_x, rows_area.y + line as u16, 1, 1), row.finish(1));
        }
    }

}
