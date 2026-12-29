//! Home top bar: brand, session, state lamp, source capsule and actions
//! (design §3.2). One row; below 68 columns only the glyph actions remain.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::{bold, put_text, text};
use crate::theme::TokenId;

use super::super::layout::Layout;
use super::super::model::{Model, Source};
use crate::daemon::PlaybackState;
use super::super::strings::tr;

#[derive(Debug, Clone, Copy, Default)]
pub struct TopbarHits {
    pub source_local: Option<Rect>,
    pub source_online: Option<Rect>,
    pub account: Option<Rect>,
    pub search: Option<Rect>,
    pub menu: Option<Rect>,
}

#[derive(Debug, Clone)]
pub struct TopbarLayout {
    pub brand: String,
    pub state_dot: String,
    pub state_text: String,
    pub local_x: u16,
    pub local_w: u16,
    pub online_x: u16,
    pub online_w: u16,
    pub account: Option<(u16, u16, String)>,
    pub search: Option<(u16, u16, String)>,
    pub menu: Option<(u16, u16, String)>,
}

pub fn state_info(model: &Model) -> (String, &'static str, TokenId) {
    let lang = model.lang;
    if model.is_buffering() {
        return ("◌".to_string(), tr(lang, "缓冲中", "Buffering"), TokenId::StateWarning);
    }
    match model.status.as_ref().map(|s| s.state) {
        Some(PlaybackState::Playing) => ("●".to_string(), tr(lang, "播放中", "Playing"), TokenId::StatePlaying),
        Some(PlaybackState::Paused) => ("●".to_string(), tr(lang, "已暂停", "Paused"), TokenId::TextMuted),
        _ => ("○".to_string(), tr(lang, "空闲", "Idle"), TokenId::TextMuted),
    }
}

pub fn layout_topbar(model: &Model, cols: u16) -> TopbarLayout {
    let lang = model.lang;
    let brand = format!("♪ ymp · {}", model.session);
    let (dot, state, _) = state_info(model);
    let brand_w = text::width(&brand) as u16;
    let state_w = text::width(state) as u16;
    let left_end = 1 + brand_w + 3 + 1 + 1 + state_w; // "♪ ymp · session · ● 播放中"

    // Right actions.
    let wide = cols >= 64;
    let menu_text = if wide { format!("≡ {}", tr(lang, "菜单", "Menu")) } else { "≡".to_string() };
    let search_text = if wide { format!("/ {}", tr(lang, "搜索", "Search")) } else { "/".to_string() };
    let menu_w = text::width(&menu_text) as u16;
    let search_w = text::width(&search_text) as u16;
    let menu_x = cols.saturating_sub(1 + menu_w);
    let search_x = menu_x.saturating_sub(1 + search_w);
    let menu = Some((menu_x, menu_w, menu_text));
    let search = Some((search_x, search_w, search_text));

    let account_text = match &model.online.auth {
        crate::daemon::OnlineAuthState::LoggedIn { account } => {
            let name = account
                .nickname
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| tr(lang, "已登录", "Signed in").to_string());
            let short: String = name.chars().take(8).collect();
            format!("{short} ▾")
        }
        crate::daemon::OnlineAuthState::Expired { .. } => format!("{} ⚠", tr(lang, "已过期", "Expired")),
        crate::daemon::OnlineAuthState::LoggedOut => format!("{} ▾", tr(lang, "未登录", "Signed out")),
    };
    let account_w = text::width(&account_text) as u16;
    let want_account = cols >= 72 || (cols >= 60 && !wide);
    let account_x = search_x.saturating_sub(2 + account_w);
    let account = if want_account && account_x > left_end + 16 {
        Some((account_x, account_w, account_text))
    } else {
        None
    };

    // Source capsule after the brand block.
    let local_label = tr(lang, "本地", "Local");
    let online_label = tr(lang, "网易云", "NetEase");
    let capsule_w = 1 + text::width(local_label) as u16 + 1 + 1 + 1 + text::width(online_label) as u16 + 1;
    let right_limit = account
        .as_ref()
        .map(|(x, _, _)| *x)
        .unwrap_or(search_x)
        .saturating_sub(2);
    let capsule_x = (left_end + 2).min(right_limit.saturating_sub(capsule_w));
    let local_x = capsule_x + 1;
    let local_w = text::width(local_label) as u16;
    let online_x = local_x + local_w + 1 + 1;
    let online_w = text::width(online_label) as u16;

    TopbarLayout {
        brand,
        state_dot: dot,
        state_text: state.to_string(),
        local_x,
        local_w,
        online_x,
        online_w,
        account,
        search,
        menu,
    }
}

pub fn hits(model: &Model, layout: &Layout) -> TopbarHits {
    let l = layout_topbar(model, layout.cols);
    let y = 0;
    let mut hits = TopbarHits::default();
    if l.local_w > 0 {
        hits.source_local = Some(Rect::new(l.local_x, y, l.local_w, 1));
        hits.source_online = Some(Rect::new(l.online_x, y, l.online_w, 1));
    }
    if let Some((x, w, _)) = l.account {
        hits.account = Some(Rect::new(x, y, w, 1));
    }
    if let Some((x, w, _)) = l.search {
        hits.search = Some(Rect::new(x, y, w, 1));
    }
    if let Some((x, w, _)) = l.menu {
        hits.menu = Some(Rect::new(x, y, w, 1));
    }
    hits
}

/// Draw the one-row top bar (fills the row with `bg.base`).
pub fn draw_topbar(buf: &mut Buffer, model: &Model, cols: u16) {
    let pal = &model.palette;
    let l = layout_topbar(model, cols);
    let bg = pal.bg(TokenId::BgBase);
    let y = 0;
    let mut x = 1u16;
    x += put_text(buf, x, y, cols.saturating_sub(x), &l.brand, bold(pal.fg(TokenId::AccentPrimary)));
    x += put_text(buf, x, y, cols.saturating_sub(x), " · ", pal.fg(TokenId::TextMuted));
    let (_, _, token) = state_info(model);
    x += put_text(buf, x, y, cols.saturating_sub(x), &l.state_dot, pal.fg(token));
    x += put_text(buf, x, y, cols.saturating_sub(x), " ", bg);
    let _ = put_text(buf, x, y, cols.saturating_sub(x), &l.state_text, pal.fg(TokenId::TextSecondary));

    // Source capsule: selected side is an accent solid chip.
    let lang = model.lang;
    let local_label = tr(lang, "本地", "Local");
    let online_label = tr(lang, "网易云", "NetEase");
    let sel_local = model.source == Source::Local;
    let chip = |selected: bool| -> Style {
        if selected {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextMuted, TokenId::BgSurface)
        }
    };
    let lx = l.local_x.saturating_sub(1);
    put_text(buf, lx, y, 1, " ", chip(sel_local));
    put_text(buf, l.local_x, y, l.local_w, local_label, chip(sel_local));
    put_text(buf, l.local_x + l.local_w, y, 1, " ", chip(sel_local));
    put_text(buf, l.local_x + l.local_w + 1, y, 1, "│", pal.fg(TokenId::BorderStrong));
    let ox = l.online_x.saturating_sub(1);
    put_text(buf, ox, y, 1, " ", chip(!sel_local));
    put_text(buf, l.online_x, y, l.online_w, online_label, chip(!sel_local));
    put_text(buf, l.online_x + l.online_w, y, 1, " ", chip(!sel_local));

    let action_style = pal.fg(TokenId::TextSecondary);
    if let Some((x, w, text_value)) = &l.account {
        put_text(buf, *x, y, *w, text_value, pal.fg(TokenId::TextMuted));
    }
    if let Some((x, w, text_value)) = &l.search {
        put_text(buf, *x, y, *w, text_value, action_style);
    }
    if let Some((x, w, text_value)) = &l.menu {
        put_text(buf, *x, y, *w, text_value, action_style);
    }
}

/// Row 1 thin rule when the terminal is at least 68 columns wide.
pub fn draw_rule(buf: &mut Buffer, model: &Model, cols: u16) {
    if cols < 68 {
        return;
    }
    let _ = &model.palette;
    let style = model.palette.fg(TokenId::BorderSubtle);
    super::rule(buf, Rect::new(0, 1, cols, 1), style, "─");
}
