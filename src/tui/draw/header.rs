//! Top band: compact broadcast-console bar with clickable view tabs, panel
//! toggles, overlay entries, mode / volume badges and status.

use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::Frame;

use crate::core::view::BrowseView;
use crate::daemon::PlaybackState;
use crate::theme::TokenId;

use super::super::layout::{Layout, WidthTier};
use super::super::model::{ConnState, Model};
use super::super::strings::{tr, view_name};
use super::super::text;
use super::{bold, put, DrawCtx, Row};

/// Everything clickable in the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderAction {
    View(BrowseView),
    CycleView,
    ToggleLeft,
    ToggleStage,
    ToggleQueue,
    TogglePlay,
    Search,
    PlaylistOpen,
    Palette,
    Menu,
    Help,
    CycleMode,
    Mute,
}

struct Item {
    text: String,
    style: Style,
    action: Option<HeaderAction>,
    /// 0 = required; higher values are dropped first when space runs out.
    priority: u8,
    group: u8,
}

fn lamp(model: &Model) -> (String, Style) {
    let pal = &model.palette;
    match model.conn {
        ConnState::Lost | ConnState::Ended { .. } => (
            pal.tag_text("NO SIGNAL", TokenId::StateDanger),
            pal.tag(TokenId::StateDanger),
        ),
        _ => {
            let state = model.status.as_ref().map(|s| (s.state, s.buffering));
            match state {
                Some((_, true)) => (
                    pal.tag_text("BUFFERING", TokenId::StateWarning),
                    pal.tag(TokenId::StateWarning),
                ),
                Some((PlaybackState::Playing, _)) => (
                    pal.tag_text("ON AIR", TokenId::AccentPrimary),
                    pal.tag(TokenId::AccentPrimary),
                ),
                Some((PlaybackState::Paused, _)) => (
                    pal.tag_text("STANDBY", TokenId::AccentSecondary),
                    pal.tag(TokenId::AccentSecondary),
                ),
                _ => (" OFF AIR ".to_string(), pal.fg(TokenId::TextMuted)),
            }
        }
    }
}

fn order_label(model: &Model) -> Option<&'static str> {
    let status = model.status.as_ref()?;
    Some(match status.order {
        crate::core::PlaybackOrder::Seq => "SEQ",
        crate::core::PlaybackOrder::Rev => "REV",
        crate::core::PlaybackOrder::Shuffle => "SHUF",
    })
}

fn item(
    text: impl Into<String>,
    style: Style,
    action: Option<HeaderAction>,
    priority: u8,
    group: u8,
) -> Item {
    Item {
        text: text.into(),
        style,
        action,
        priority,
        group,
    }
}

fn build_items(model: &Model, layout: &Layout, now: Instant, full_tabs: bool) -> Vec<Item> {
    let pal = &model.palette;
    let cols = layout.cols;
    let narrow = cols < 60;
    let mut items: Vec<Item> = Vec::new();

    // Group 0: brand + session + lamp.
    let brand_style = if model.is_playing() {
        bold(pal.fg(TokenId::AccentPrimary))
    } else {
        bold(pal.fg(TokenId::TextSecondary))
    };
    items.push(item(
        format!("{}ymp", model.glyphs.brand_bar()),
        brand_style,
        None,
        0,
        0,
    ));
    let session = text::truncate(&model.session, 12);
    items.push(item(
        format!("\u{00b7}{session}"),
        pal.fg(TokenId::TextMuted),
        None,
        10,
        0,
    ));
    let (lamp_text, lamp_style) = lamp(model);
    items.push(item(
        lamp_text,
        lamp_style,
        Some(HeaderAction::TogglePlay),
        0,
        0,
    ));

    // Group 1: view tabs (or a single cycle chip).
    if full_tabs {
        for view in BrowseView::ALL {
            let name = view_name(model.lang, view);
            if view == model.view {
                items.push(item(
                    pal.tag_text(name, TokenId::AccentPrimary),
                    pal.tag(TokenId::AccentPrimary),
                    Some(HeaderAction::View(view)),
                    0,
                    1,
                ));
            } else {
                items.push(item(
                    format!(" {name} "),
                    pal.fg(TokenId::TextSecondary),
                    Some(HeaderAction::View(view)),
                    0,
                    1,
                ));
            }
        }
    } else {
        let name = view_name(model.lang, model.view);
        let key = model.keymap.primary_key("cycle_view").unwrap_or("s");
        let text_value = if narrow {
            format!("[{name}]")
        } else {
            format!("[{name} {key}]")
        };
        items.push(item(
            text_value,
            bold(pal.fg(TokenId::AccentPrimary)),
            Some(HeaderAction::CycleView),
            0,
            1,
        ));
    }

    // Group 2: panel toggles (s / t / v).
    let key_s = model.keymap.primary_key("cycle_view").unwrap_or("s");
    let key_t = model.keymap.primary_key("stage_cycle").unwrap_or("t");
    let key_v = model.keymap.primary_key("queue_view").unwrap_or("v");
    let arrow = model.glyphs.arrow_right();
    let s_text = if narrow {
        if model.left_collapsed {
            format!("{arrow}{key_s}")
        } else {
            key_s.to_string()
        }
    } else if model.left_collapsed {
        format!("[{arrow}{key_s}]")
    } else {
        format!("[{key_s}]")
    };
    let s_style = if model.left_collapsed {
        bold(pal.fg(TokenId::AccentPrimary))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    items.push(item(s_text, s_style, Some(HeaderAction::ToggleLeft), 0, 2));
    let t_text = if narrow {
        if model.stage_collapsed {
            format!("{arrow}{key_t}")
        } else {
            key_t.to_string()
        }
    } else if model.stage_collapsed {
        format!("[{arrow}{key_t}]")
    } else {
        format!("[{key_t}]")
    };
    let t_style = if model.stage_collapsed {
        bold(pal.fg(TokenId::AccentPrimary))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    items.push(item(t_text, t_style, Some(HeaderAction::ToggleStage), 0, 2));
    let hidden_queue = model.view_hides_queue();
    let v_text = if narrow {
        key_v.to_string()
    } else if hidden_queue || model.queue.queue_len == 0 {
        format!("[{key_v}]")
    } else {
        format!("[{key_v} {}]", model.queue.queue_len)
    };
    let v_style = if hidden_queue {
        pal.fg(TokenId::TextMuted)
    } else if model.queue_expanded && !model.left_collapsed {
        bold(pal.fg(TokenId::AccentPrimary))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    items.push(item(v_text, v_style, Some(HeaderAction::ToggleQueue), 0, 2));

    // Group 3: overlay / action entries.
    items.push(item(
        if narrow { "[K]" } else { "[cmd]" },
        pal.fg(TokenId::AccentSecondary),
        Some(HeaderAction::Palette),
        0,
        3,
    ));
    items.push(item(
        format!("[{}]", model.glyphs.menu_mark()),
        pal.fg(TokenId::AccentSecondary),
        Some(HeaderAction::Menu),
        0,
        3,
    ));
    items.push(item(
        format!("[{}]", model.keymap.primary_key("help").unwrap_or("?")),
        pal.fg(TokenId::HintKey),
        Some(HeaderAction::Help),
        0,
        3,
    ));
    items.push(item(
        format!("[{}]", model.keymap.primary_key("search").unwrap_or("/")),
        pal.fg(TokenId::TextSecondary),
        Some(HeaderAction::Search),
        4,
        3,
    ));
    items.push(item(
        "[pl]",
        pal.fg(TokenId::TextSecondary),
        Some(HeaderAction::PlaylistOpen),
        5,
        3,
    ));

    // Group 4: badges (mode / volume / connection).
    if let Some(order) = order_label(model) {
        let mode_style = if model.anim.mode_flash_on(now) {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.fg(TokenId::AccentPrimary)
        };
        let text_value = if model.anim.mode_flash_on(now) {
            pal.tag_text(order, TokenId::AccentPrimary)
        } else {
            format!("[{order}]")
        };
        items.push(item(
            text_value,
            mode_style,
            Some(HeaderAction::CycleMode),
            4,
            4,
        ));
    }
    if let Some(status) = model.status.as_ref() {
        if status.muted {
            items.push(item(
                pal.tag_text("MUTE", TokenId::StateWarning),
                pal.tag(TokenId::StateWarning),
                Some(HeaderAction::Mute),
                4,
                4,
            ));
        } else {
            let volume = if layout.width_tier.shows_volume_bar()
                && !narrow
                && status.volume <= 100
            {
                let cells = (status.volume as usize * 5).div_ceil(100);
                let mut bar = String::from("VOL ");
                for index in 0..5 {
                    bar.push_str(if index < cells {
                        model.glyphs.vol_full()
                    } else {
                        model.glyphs.vol_empty()
                    });
                }
                bar.push_str(&format!(" {}", status.volume));
                bar
            } else {
                format!("VOL {}", status.volume)
            };
            items.push(item(
                volume,
                pal.fg(TokenId::TextSecondary),
                Some(HeaderAction::Mute),
                5,
                4,
            ));
        }
    }
    let (marker, label, token) = match model.conn {
        ConnState::Connecting => (
            model.glyphs.vol_empty(),
            "connecting",
            TokenId::AccentSecondary,
        ),
        ConnState::Connected => (model.glyphs.vol_full(), "daemon", TokenId::StateSuccess),
        ConnState::Reconnecting { .. } => (
            model.glyphs.vol_empty(),
            "reconnecting",
            TokenId::StateWarning,
        ),
        ConnState::Lost | ConnState::Ended { .. } => (
            model.glyphs.vol_empty(),
            "session lost",
            TokenId::StateDanger,
        ),
    };
    let conn_text = if layout.width_tier == WidthTier::W1 && !narrow {
        format!("{marker} {label}")
    } else {
        marker.to_string()
    };
    items.push(item(conn_text, pal.fg(token), None, 6, 4));

    items
}

fn gap_for(prev_group: u8, group: u8, cols: u16) -> usize {
    if prev_group == group {
        1
    } else if cols < 60 {
        1
    } else {
        2
    }
}

fn layout_width(items: &[Item], cols: u16) -> usize {
    let mut total = 0usize;
    let mut prev_group: Option<u8> = None;
    for item in items {
        if let Some(prev) = prev_group {
            total += gap_for(prev, item.group, cols);
        }
        total += text::width(&item.text);
        prev_group = Some(item.group);
    }
    total
}

fn fit_items(mut items: Vec<Item>, cols: u16) -> Vec<Item> {
    let width = cols as usize;
    while layout_width(&items, cols) > width {
        let Some((index, _)) = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.priority > 0)
            .max_by_key(|(index, item)| (item.priority, usize::MAX - *index))
        else {
            break;
        };
        items.remove(index);
    }
    items
}

struct Metrics {
    items: Vec<Item>,
    rects: Vec<(Rect, Option<HeaderAction>)>,
    tabs: Vec<(Rect, BrowseView)>,
}

fn metrics(model: &Model, layout: &Layout, now: Instant) -> Metrics {
    let area = layout.header;
    if area.width == 0 {
        return Metrics {
            items: Vec::new(),
            rects: Vec::new(),
            tabs: Vec::new(),
        };
    }
    // Prefer the full view-tab row: keep it whenever the tabs plus the
    // required controls fit after dropping optional badges; otherwise switch
    // to the compact cycle chip.
    let probe = fit_items(build_items(model, layout, now, true), layout.cols);
    let tabs_fit = layout_width(&probe, layout.cols) <= area.width as usize
        && probe.iter().any(|item| {
            item.group == 1 && matches!(item.action, Some(HeaderAction::View(_)))
        });
    let full_tabs = tabs_fit;
    let items = fit_items(build_items(model, layout, now, full_tabs), layout.cols);
    let mut rects: Vec<(Rect, Option<HeaderAction>)> = Vec::new();
    let mut tabs: Vec<(Rect, BrowseView)> = Vec::new();
    let mut x = area.x;
    let mut prev_group: Option<u8> = None;
    for item in &items {
        if let Some(prev) = prev_group {
            x = x.saturating_add(gap_for(prev, item.group, layout.cols) as u16);
        }
        let w = text::width(&item.text) as u16;
        if x + w > area.x + area.width {
            break;
        }
        let rect = Rect::new(x, area.y, w, 1);
        if let Some(HeaderAction::View(view)) = &item.action {
            tabs.push((rect, *view));
        }
        rects.push((rect, item.action.clone()));
        x += w;
        prev_group = Some(item.group);
    }
    let _ = full_tabs;
    Metrics { items, rects, tabs }
}

/// Clickable view-tab rectangles (empty when the compact cycle chip is shown).
#[allow(dead_code)]
pub fn view_tab_rects(model: &Model, layout: &Layout, now: Instant) -> Vec<(Rect, BrowseView)> {
    if layout.header.width == 0 {
        return Vec::new();
    }
    metrics(model, layout, now).tabs
}

/// Every clickable header rectangle with its action.
pub fn hit_rects(model: &Model, layout: &Layout, now: Instant) -> Vec<(Rect, HeaderAction)> {
    if layout.header.width == 0 {
        return Vec::new();
    }
    metrics(model, layout, now)
        .rects
        .into_iter()
        .filter_map(|(rect, action)| action.map(|action| (rect, action)))
        .collect()
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let area = ctx.layout.header;
    if area.width == 0 {
        return;
    }
    let pal = &model.palette;
    let m = metrics(model, ctx.layout, ctx.now);
    for (item, (rect, _)) in m.items.iter().zip(m.rects.iter()) {
        if rect.width == 0 {
            continue;
        }
        let row = Row::new()
            .text(&item.text, item.style, rect.width as usize)
            .finish(rect.width as usize);
        put(frame, *rect, row);
    }

    // Optional stats line.
    if let Some(rect) = ctx.layout.header_stats {
        let roots = if model.library.roots.is_empty() {
            tr(model.lang, "（未设置目录）", "(no root)").to_string()
        } else {
            model.library.roots.join(" \u{00b7} ")
        };
        let albums = model
            .snapshot
            .tracks
            .iter()
            .map(|track| (track.album.clone(), track.album_artist.clone()))
            .collect::<std::collections::HashSet<_>>()
            .len();
        let total = model.snapshot.total_duration_ms();
        let stats = format!(
            "{} \u{00b7} {} {} \u{00b7} {} {} \u{00b7} {}",
            roots,
            model.library.tracks.len(),
            tr(model.lang, "首", "tracks"),
            albums,
            tr(model.lang, "张专辑", "albums"),
            crate::daemon::protocol::format_mm_ss(total / 1000 * 1000)
        );
        let width = rect.width as usize;
        let row = Row::new().text(&stats, pal.fg(TokenId::TextMuted), width);
        put(frame, rect, row.finish(width));
    }
}
