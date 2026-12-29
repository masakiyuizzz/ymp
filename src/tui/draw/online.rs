//! Online full-window pages (search, playlist/album/artist detail) and the
//! login modal (design §3.6, §3.10).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use super::{bold, fill, put_center, put_right, put_text, rule, text};
use super::super::layout::Layout;
use super::super::model::{Model, Source};
use super::super::online::{self, LoginState, QrPhase};
use super::super::strings::tr;
use super::overlays::{self, LoginChip, LoginChrome};
use crate::daemon::OnlineSearchKind;
use crate::theme::TokenId;

fn tr_lang(lang: crate::i18n::Lang, cn: &str, en: &str) -> String {
    match lang {
        crate::i18n::Lang::Cn => cn.to_string(),
        crate::i18n::Lang::En => en.to_string(),
    }
}

fn page_badge(model: &Model, closing: bool) -> String {
    let lang = model.lang;
    let word = if closing {
        tr(lang, "关闭", "close")
    } else {
        tr(lang, "返回", "back")
    };
    format!(
        "{} {}/{} · Esc {}",
        tr(lang, "层", "Layer"),
        model.layer_number(),
        model.layer_total(),
        word
    )
}

// ---------------------------------------------------------------------------
// Detail full page
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailAction {
    PlayAll,
    QueueAll,
    DownloadAll,
    ToggleAlbums,
}

fn detail_rows_generous(layout: &Layout) -> bool {
    layout.rows >= 16
}

fn detail_actions_y(layout: &Layout) -> u16 {
    if detail_rows_generous(layout) {
        5
    } else {
        4
    }
}

/// List area of the detail page (full width minus page padding, below header).
pub fn detail_list_rect(layout: &Layout) -> Rect {
    let pad = layout.size.pad();
    let top = if detail_rows_generous(layout) { 7 } else { 5 };
    let bottom = layout.rows.saturating_sub(2);
    Rect::new(pad, top, layout.cols.saturating_sub(pad * 2), bottom.saturating_sub(top))
}

/// Action chip rectangles (mouse hit-testing + drawing share this).
pub fn detail_action_rects(model: &Model, layout: &Layout) -> Vec<(Rect, DetailAction)> {
    let lang = model.lang;
    let pad = layout.size.pad();
    let y = detail_actions_y(layout);
    let is_artist = model.online.detail.as_ref().map(|d| d.kind.is_artist()).unwrap_or(false);
    let mut defs: Vec<(DetailAction, String)> = vec![
        (DetailAction::PlayAll, format!("P {}", tr(lang, "播放全部", "Play all"))),
        (DetailAction::QueueAll, format!("A {}", tr(lang, "加入队列", "Queue all"))),
        (DetailAction::DownloadAll, format!("D {}", tr(lang, "下载全部", "Download all"))),
    ];
    if is_artist {
        let on_albums = model.online.detail.as_ref().map(|d| d.on_albums_page()).unwrap_or(false);
        defs.push((
            DetailAction::ToggleAlbums,
            if on_albums {
                format!("Tab {}", tr(lang, "热歌", "Hot songs"))
            } else {
                format!("Tab {}", tr(lang, "专辑", "Albums"))
            },
        ));
    }
    let end = layout.cols.saturating_sub(pad);
    let mut x = pad;
    let mut out = Vec::new();
    for (action, label) in defs {
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, y, w, 1), action));
        x += w + 1;
    }
    out
}

fn year_of(ms: Option<i64>) -> Option<i64> {
    let ms = ms?;
    if ms <= 0 {
        return None;
    }
    Some(1970 + ms / 31_556_952_000)
}

fn duration_text(model: &Model, ms: u64) -> String {
    super::fmt_time_config(ms, model.cfg.ui.time_format)
}

pub fn draw_online_detail(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let pad = layout.size.pad();
    let w = layout.cols.saturating_sub(pad * 2);
    super::playing_bar(buf, model, ctx, layout.cols, &page_badge(model, false));
    let Some(detail) = model.online.detail.as_ref() else {
        put_center(buf, layout.full, layout.rows / 2, tr(lang, "正在加载…", "Loading…"), pal.fg(TokenId::TextMuted));
        return;
    };
    // Title row.
    let kind_label = match &detail.kind {
        online::DetailKind::Playlist { .. } => tr(lang, "歌单", "Playlist"),
        online::DetailKind::Album { .. } => tr(lang, "专辑", "Album"),
        online::DetailKind::Artist { .. } => tr(lang, "艺术家", "Artist"),
        online::DetailKind::Daily => tr(lang, "每日推荐 DAILY", "Daily picks DAILY"),
        online::DetailKind::Radio => tr(lang, "私人漫游 RADIO", "Personal radio RADIO"),
    };
    let title = if detail.title.is_empty() { kind_label.to_string() } else { detail.title.clone() };
    let used = put_text(buf, pad, 1, w, &title, bold(pal.fg(TokenId::TextPrimary)));
    let mut x = pad + used + 2;
    if !detail.subtitle.is_empty() && x < layout.cols.saturating_sub(pad) {
        let used_sub = put_text(buf, x, 1, layout.cols.saturating_sub(pad + 2).saturating_sub(x), &detail.subtitle, pal.fg(TokenId::TextMuted));
        x += used_sub + 2;
    }
    if x + 8 < layout.cols.saturating_sub(pad) {
        put_text(buf, x, 1, layout.cols.saturating_sub(pad).saturating_sub(x), &format!("{kind_label} · {}", detail.meta), pal.fg(TokenId::TextMuted));
    }
    let badge = page_badge(model, false);
    let bw = text::width(&badge) as u16;
    put_right(buf, layout.cols.saturating_sub(pad), 1, bw, &badge, pal.fg(TokenId::TextMuted));
    rule(buf, Rect::new(pad, 2, w, 1), pal.fg(TokenId::BorderSubtle), "─");
    if layout.rows < 8 {
        return;
    }

    // Meta / description rows.
    let desc = detail.description.clone().unwrap_or_default().replace('\n', " ");
    if detail_rows_generous(layout) {
        let mut tx = pad;
        let mut tw = w;
        if layout.cols >= 68 && layout.rows >= 20 {
            // Placeholder geometric cover art (real online covers are fetched
            // through online_cover + CoverEngine for the playing track).
            draw_detail_art(buf, Rect::new(pad, 3, 12, 2), model, &detail.title);
            tx = pad + 14;
            tw = w.saturating_sub(14);
        }
        let meta_line = format!("{kind_label} · {}", detail.meta);
        put_text(buf, tx, 3, tw, &meta_line, pal.fg(TokenId::TextSecondary));
        let line = if desc.is_empty() { detail.subtitle.clone() } else { desc };
        if !line.is_empty() {
            put_text(buf, tx, 4, tw, &line, pal.fg(TokenId::TextMuted));
        }
    } else {
        put_text(buf, pad, 3, w, &detail.meta, pal.fg(TokenId::TextSecondary));
    }

    // Action chips.
    for (rect, _action) in detail_action_rects(model, layout) {
        let label = match _action {
            DetailAction::PlayAll => format!(" P {} ", tr(lang, "播放全部", "Play all")),
            DetailAction::QueueAll => format!(" A {} ", tr(lang, "加入队列", "Queue all")),
            DetailAction::DownloadAll => format!(" D {} ", tr(lang, "下载全部", "Download all")),
            DetailAction::ToggleAlbums => {
                if detail.on_albums_page() {
                    format!(" Tab {} ", tr(lang, "热歌", "Hot songs"))
                } else {
                    format!(" Tab {} ", tr(lang, "专辑", "Albums"))
                }
            }
        };
        let style = match _action {
            DetailAction::PlayAll => pal.tag(TokenId::AccentPrimary),
            DetailAction::QueueAll => pal.pair(TokenId::TextSecondary, TokenId::BgSurface),
            DetailAction::DownloadAll => pal.pair(TokenId::TextSecondary, TokenId::BgSurface),
            DetailAction::ToggleAlbums => pal.pair(TokenId::AccentSecondary, TokenId::BgSurface),
        };
        put_text(buf, rect.x, rect.y, rect.width, &label, style);
    }

    // List area.
    let area = detail_list_rect(layout);
    let hint = tr(
        lang,
        "Enter 播放 · P 播放全部 · e 下一首 · a 入队 · A 全部入队 · D 下载全部 · Esc 返回",
        "Enter play · P play all · e next · a queue · A queue all · D download all · Esc back",
    );
    if detail.loading && detail.rows_len() == 0 {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "正在加载…", "Loading…"), pal.fg(TokenId::TextMuted));
        page_footer(buf, model, layout, hint);
        return;
    }
    if let Some(err) = &detail.error {
        if detail.rows_len() == 0 {
            let mid = area.y + area.height / 2;
            put_center(buf, area, mid.saturating_sub(1), &err.message, bold(pal.fg(TokenId::StateDanger)));
            let next_line = if err.needs_login {
                tr(lang, "Enter 去登录 · Esc 返回", "Enter to sign in · Esc back")
            } else {
                tr(lang, "r 重试 · Esc 返回", "r retry · Esc back")
            };
            put_center(buf, area, mid + 1, next_line, pal.fg(TokenId::TextMuted));
            page_footer(buf, model, layout, hint);
            return;
        }
    }
    if detail.rows_len() == 0 {
        let mid = area.y + area.height / 2;
        let text_value = if detail.on_albums_page() {
            tr(lang, "这位艺术家暂无专辑", "No albums for this artist")
        } else {
            tr(lang, "暂无曲目", "No tracks here")
        };
        put_center(buf, area, mid, text_value, pal.fg(TokenId::TextMuted));
        page_footer(buf, model, layout, hint);
        return;
    }

    let visible = (area.height / 2).max(1) as usize;
    let start = detail.view_offset.min(detail.rows_len().saturating_sub(1));
    if detail.on_albums_page() {
        for row in 0..visible {
            let index = start + row;
            let Some(album) = detail.albums.get(index) else { break; };
            let y = area.y + (row as u16) * 2;
            if y + 1 >= area.y + area.height + 1 {
                break;
            }
            let selected = index == detail.sel;
            let base = if selected {
                pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
            } else {
                pal.pair(TokenId::TextPrimary, TokenId::BgBase)
            };
            fill(buf, Rect::new(area.x, y, area.width, 2), base);
            put_text(buf, area.x, y, 2, if selected { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
            let meta = format!(
                "{} · {}{}",
                album.artist_names.join(" / "),
                year_of(album.publish_time_ms).map(|y| format!("{y} · ")).unwrap_or_default(),
                format!("{} {}", album.track_count.unwrap_or(0), tr(lang, "首", "tracks"))
            );
            let right = format!("{} {}", album.track_count.unwrap_or(0), tr(lang, "首", "tracks"));
            let rw = text::width(&right) as u16;
            let rx = area.x + area.width - rw;
            put_text(buf, rx, y, rw, &right, pal.fg(TokenId::TextMuted));
            put_text(buf, area.x + 2, y, rx.saturating_sub(area.x + 3), &album.name, bold(base));
            put_text(
                buf,
                area.x + 2,
                y + 1,
                area.width.saturating_sub(2),
                &meta,
                if selected { pal.pair(TokenId::TextSecondary, TokenId::BgSelection) } else { pal.fg(TokenId::TextMuted) },
            );
        }
    } else {
        let current_id = model.online.current_remote;
        for row in 0..visible {
            let index = start + row;
            let Some(track) = detail.tracks.get(index) else { break; };
            let y = area.y + (row as u16) * 2;
            if y + 1 >= area.y + area.height + 1 {
                break;
            }
            let selected = index == detail.sel;
            let base = if selected {
                pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
            } else {
                pal.pair(TokenId::TextPrimary, TokenId::BgBase)
            };
            fill(buf, Rect::new(area.x, y, area.width, 2), base);
            let playing = current_id == Some(track.id);
            let marker = if playing {
                "● "
            } else if selected {
                "▸ "
            } else {
                "  "
            };
            put_text(
                buf,
                area.x,
                y,
                2,
                marker,
                bold(pal.fg(if playing { TokenId::StatePlaying } else { TokenId::AccentPrimary })),
            );
            let dur = duration_text(model, track.duration_ms);
            let dw = text::width(&dur) as u16;
            let rx = area.x + area.width - dw;
            put_text(buf, rx, y, dw, &dur, pal.fg(TokenId::TextMuted));
            let title = format!("{:>2}. {}", index + 1, track.title);
            put_text(buf, area.x + 2, y, rx.saturating_sub(area.x + 3), &title, bold(base));
            let album = track.album.as_ref().map(|a| a.name.clone()).unwrap_or_default();
            let mut meta = format!("[{}] {}", online::source_tag(lang, &format!("online://netease/song/{}", track.id)), online::track_label(track));
            if !album.is_empty() {
                meta.push_str(&format!(" · {album}"));
            }
            if track.fee == Some(1) {
                meta.push_str(&format!(" · {}", tr(lang, "VIP", "VIP")));
            }
            put_text(
                buf,
                area.x + 2,
                y + 1,
                area.width.saturating_sub(2),
                &meta,
                if selected { pal.pair(TokenId::TextSecondary, TokenId::BgSelection) } else { pal.fg(TokenId::TextMuted) },
            );
        }
    }
    if detail.loading_more || detail.albums_loading {
        let note = tr(lang, "正在加载更多…", "Loading more…");
        let y = area.y + area.height.saturating_sub(1);
        put_right(buf, area.x + area.width, y, text::width(note) as u16, note, pal.fg(TokenId::TextMuted));
    }
    page_footer(buf, model, layout, hint);
}

fn draw_detail_art(buf: &mut Buffer, rect: Rect, model: &Model, seed_text: &str) {
    let pal = &model.palette;
    let seed = seed_text
        .bytes()
        .fold(17u64, |acc, b| acc.wrapping_mul(131).wrapping_add(b as u64));
    let tokens = [
        TokenId::AccentPrimary,
        TokenId::AccentSecondary,
        TokenId::AccentTertiary,
        TokenId::SpectrumMid,
        TokenId::SpectrumHigh,
        TokenId::StateInfo,
    ];
    for yy in 0..rect.height {
        for xx in 0..rect.width {
            let h = seed.wrapping_add((xx as u64) * 7 + (yy as u64) * 13);
            let fg = pal.color(tokens[(h as usize) % tokens.len()]).unwrap_or(Color::Reset);
            let bg = pal.color(tokens[((h / 7) as usize + 2) % tokens.len()]).unwrap_or(Color::Reset);
            let glyph = if (xx + yy) % 3 == 0 {
                "▀"
            } else if (xx + yy) % 3 == 1 {
                "▓"
            } else {
                "░"
            };
            let cell = &mut buf[(rect.x + xx, rect.y + yy)];
            cell.set_symbol(glyph);
            cell.set_style(Style::default().fg(fg).bg(bg));
        }
    }
}

fn page_footer(buf: &mut Buffer, model: &Model, layout: &Layout, hint: &str) {
    let pal = &model.palette;
    let pad = layout.size.pad();
    let w = layout.cols.saturating_sub(pad * 2);
    if layout.rows < 2 {
        return;
    }
    let fy = layout.rows.saturating_sub(2);
    rule(buf, Rect::new(pad, fy, w, 1), pal.fg(TokenId::BorderSubtle), "─");
    put_text(buf, pad, layout.rows.saturating_sub(1), w, hint, pal.fg(TokenId::HintLabel));
}

// ---------------------------------------------------------------------------
// Online search page
// ---------------------------------------------------------------------------

pub fn draw_online_search(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, _scope: usize, list_focus: bool) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let pad = layout.size.pad();
    let w = layout.cols.saturating_sub(pad * 2);
    super::playing_bar(buf, model, ctx, layout.cols, &page_badge(model, true));
    // Query row.
    let y = 1;
    put_text(buf, pad, y, 1, ">", bold(pal.fg(TokenId::AccentPrimary)));
    let s = &model.online.search;
    if s.query.is_empty() {
        put_text(
            buf,
            pad + 2,
            y,
            w.saturating_sub(16),
            tr(lang, "搜索网易云音乐 · 歌曲 / 专辑 / 艺术家 / 歌单", "Search NetEase Music · songs / albums / artists / playlists"),
            pal.fg(TokenId::TextMuted),
        );
    } else {
        let cursor = if list_focus { "" } else { "▌" };
        put_text(buf, pad + 2, y, w.saturating_sub(16), &format!("{}{cursor}", s.query), bold(pal.fg(TokenId::TextPrimary)));
    }
    let count = s.len();
    let count_text = match s.total {
        Some(total) if total as usize > count => format!("{count} / {total} {}", tr(lang, "项", "results")),
        _ => format!("{count} {}", tr(lang, "项", "results")),
    };
    put_right(buf, layout.cols.saturating_sub(pad), y, text::width(&count_text) as u16, &count_text, pal.fg(TokenId::TextMuted));
    // Source capsule + scope chips (row 2).
    for (rect, source) in overlays::online_search_source_rects(model, layout) {
        let label = if source == Source::Local { tr(lang, "本地", "Local") } else { tr(lang, "网易云", "NetEase") };
        let selected = model.source == source;
        let style = if selected {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        put_text(buf, rect.x, rect.y, rect.width, &format!(" {label} "), style);
    }
    for (rect, scope) in overlays::online_search_scope_rects(model, layout) {
        let label = match scope {
            0 => tr(lang, "歌曲", "Songs"),
            1 => tr(lang, "专辑", "Albums"),
            2 => tr(lang, "艺术家", "Artists"),
            _ => tr(lang, "歌单", "Playlists"),
        };
        let selected = online::scope_for_search_kind(s.kind) == scope;
        let style = if selected {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        put_text(buf, rect.x, rect.y, rect.width, &format!(" {label} "), style);
    }
    rule(buf, Rect::new(pad, 3, w, 1), pal.fg(TokenId::BorderSubtle), "─");
    let area = overlays::search_content_rect(layout);
    if area.height < 2 || area.width < 8 {
        return;
    }
    let hint = if list_focus {
        tr(
            lang,
            "Enter 播放/进入 · e 下一首 · a 入队尾 · i 详情 · Tab 来源 · Ctrl+B 范围 · ↓ 更多 · Esc 关闭",
            "Enter play/open · e next · a queue · i details · Tab source · Ctrl+B scope · ↓ more · Esc close",
        )
    } else {
        tr(
            lang,
            "Enter 搜索 · Tab 来源 · Ctrl+B 范围 · ↓ 选结果 · Esc 关闭",
            "Enter search · Tab source · Ctrl+B scope · ↓ results · Esc close",
        )
    };

    if s.loading && s.is_empty() {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "正在搜索…", "Searching…"), pal.fg(TokenId::TextMuted));
        page_footer(buf, model, layout, hint);
        return;
    }
    if let Some(err) = &s.error {
        if s.is_empty() {
            let mid = area.y + area.height / 2;
            put_center(buf, area, mid.saturating_sub(1), &err.message, bold(pal.fg(TokenId::StateDanger)));
            let next = if err.needs_login {
                tr(lang, "Enter 去登录 · Tab 换范围 · Esc 关闭", "Enter to sign in · Tab scope · Esc close")
            } else if err.not_enabled {
                tr(lang, "Enter 打开在线设置 · Esc 关闭", "Enter opens online settings · Esc close")
            } else if err.retryable {
                tr(lang, "r 重试 · Esc 关闭", "r retry · Esc close")
            } else {
                tr(lang, "Tab 换范围 · Esc 关闭", "Tab scope · Esc close")
            };
            put_center(buf, area, mid + 1, next, pal.fg(TokenId::TextMuted));
            page_footer(buf, model, layout, hint);
            return;
        }
    }
    if !s.submitted_once || s.submitted.is_empty() {
        let mid = area.y + area.height / 2;
        if !model.online.logged_in() {
            put_center(buf, area, mid.saturating_sub(2), tr(lang, "网易云未登录 · 可直接搜索", "Not signed in · search still works"), bold(pal.fg(TokenId::TextPrimary)));
            put_center(buf, area, mid, tr(lang, "输入关键词回车搜索 · 登录后可获得完整结果", "Type and press Enter · sign in for fuller results"), pal.fg(TokenId::TextMuted));
        } else {
            put_center(buf, area, mid, tr(lang, "输入关键词回车搜索网易云音乐", "Type a keyword and press Enter to search"), pal.fg(TokenId::TextMuted));
        }
        page_footer(buf, model, layout, hint);
        return;
    }
    if s.is_empty() {
        let mid = area.y + area.height / 2;
        put_center(buf, area, mid.saturating_sub(1), tr(lang, "没有找到匹配的结果", "No matching results"), bold(pal.fg(TokenId::TextPrimary)));
        put_center(buf, area, mid + 1, tr(lang, "换个关键词或范围试试 · Ctrl+B 切换范围", "Try another keyword or scope · Ctrl+B switches scope"), pal.fg(TokenId::TextMuted));
        page_footer(buf, model, layout, hint);
        return;
    }

    let visible = (area.height / 2).max(1) as usize;
    let start = s.view_offset.min(s.len().saturating_sub(1));
    for row in 0..visible {
        let index = start + row;
        if index >= s.len() {
            break;
        }
        let y = area.y + (row as u16) * 2;
        if y + 1 >= area.y + area.height + 1 {
            break;
        }
        let selected = index == s.sel;
        let base = if selected {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgBase)
        };
        fill(buf, Rect::new(area.x, y, area.width, 2), base);
        let sub_style = if selected { pal.pair(TokenId::TextSecondary, TokenId::BgSelection) } else { pal.fg(TokenId::TextMuted) };
        let sub2_style = if selected { pal.pair(TokenId::TextMuted, TokenId::BgSelection) } else { pal.fg(TokenId::TextMuted) };
        put_text(buf, area.x, y, 2, if selected { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
        let tx = area.x + 2;
        let tw = area.width.saturating_sub(2);
        match s.kind {
            OnlineSearchKind::Song => {
                let t = &s.songs[index];
                let dur = duration_text(model, t.duration_ms);
                let dw = text::width(&dur) as u16;
                let rx = area.x + area.width - dw;
                put_text(buf, rx, y, dw, &dur, pal.fg(TokenId::TextMuted));
                let title = format!("[{}] {}", tr(lang, "云", "C"), t.title);
                put_text(buf, tx, y, rx.saturating_sub(tx + 1), &title, bold(base));
                let album = t.album.as_ref().map(|a| a.name.clone()).unwrap_or_default();
                let mut meta = online::track_label(t);
                if !album.is_empty() {
                    meta.push_str(&format!(" · {album}"));
                }
                meta.push_str(&format!(" · {}", tr(lang, "网易云", "NetEase")));
                if t.fee == Some(1) {
                    meta.push_str(" · VIP");
                }
                put_text(buf, tx, y + 1, tw, &meta, sub_style);
            }
            OnlineSearchKind::Album => {
                let a = &s.albums[index];
                let count = format!("{} {}", a.track_count.unwrap_or(0), tr(lang, "首", "tracks"));
                let cw = text::width(&count) as u16;
                put_text(buf, area.x + area.width - cw, y, cw, &count, pal.fg(TokenId::TextMuted));
                put_text(buf, tx, y, area.width.saturating_sub(2 + cw + 1), &a.name, bold(base));
                let mut meta = a.artist_names.join(" / ");
                if let Some(y) = year_of(a.publish_time_ms) {
                    meta.push_str(&format!(" · {y}"));
                }
                meta.push_str(&format!(" · {} · {}", tr(lang, "专辑", "Album"), tr(lang, "网易云", "NetEase")));
                put_text(buf, tx, y + 1, tw, &meta, sub_style);
            }
            OnlineSearchKind::Artist => {
                let a = &s.artists[index];
                put_text(buf, tx, y, tw, &a.name, bold(base));
                let mut parts = Vec::new();
                if let Some(albums) = a.album_count {
                    parts.push(format!("{albums} {}", tr(lang, "张专辑", "albums")));
                }
                if let Some(songs) = a.song_count {
                    parts.push(format!("{songs} {}", tr(lang, "首", "songs")));
                }
                parts.push(tr_lang(lang, "艺术家 · 网易云", "Artist · NetEase"));
                put_text(buf, tx, y + 1, tw, &parts.join(" · "), sub_style);
            }
            OnlineSearchKind::Playlist => {
                let p = &s.playlists[index];
                let count = format!("{} {}", p.track_count, tr(lang, "首", "tracks"));
                let cw = text::width(&count) as u16;
                put_text(buf, area.x + area.width - cw, y, cw, &count, pal.fg(TokenId::TextMuted));
                put_text(buf, tx, y, area.width.saturating_sub(2 + cw + 1), &p.name, bold(base));
                let mut parts = Vec::new();
                if let Some(creator) = &p.creator {
                    if !creator.is_empty() {
                        parts.push(creator.clone());
                    }
                }
                parts.push(tr_lang(lang, "歌单 · 网易云", "Playlist · NetEase"));
                put_text(buf, tx, y + 1, tw, &parts.join(" · "), sub2_style);
            }
        }
    }
    if s.loading {
        let note = tr(lang, "正在加载更多…", "Loading more…");
        let yy = area.y + area.height.saturating_sub(1);
        put_right(buf, area.x + area.width, yy, text::width(note) as u16, note, pal.fg(TokenId::TextMuted));
    }
    page_footer(buf, model, layout, hint);
}

// ---------------------------------------------------------------------------
// Login modal
// ---------------------------------------------------------------------------

fn draw_field(buf: &mut Buffer, model: &Model, x: u16, y: u16, w: u16, label: &str, value: &str, masked: bool, focused: bool) {
    let pal = &model.palette;
    let label_style = if focused {
        bold(pal.fg(TokenId::AccentSecondary))
    } else {
        pal.fg(TokenId::TextMuted)
    };
    let _ = put_text(buf, x, y, w, label, label_style);
    let shown = if masked {
        format!("{}{}", "•".repeat(value.chars().count().min(28)), if focused { "▌" } else { "" })
    } else if value.is_empty() {
        if focused { "▌".to_string() } else { String::new() }
    } else {
        format!("{value}{}", if focused { "▌" } else { "" })
    };
    let value_style = if focused {
        bold(pal.fg(TokenId::TextPrimary))
    } else {
        pal.fg(TokenId::TextPrimary)
    };
    put_text(buf, x, y + 1, w, &shown, value_style);
}

pub fn draw_login_modal(buf: &mut Buffer, model: &Model, rect: Rect, login: &LoginState) {
    let pal = &model.palette;
    let lang = model.lang;
    let compact = rect.width < 52;
    let chrome = overlays::login_chrome_for(login, rect);
    // Title.
    let title = overlays::login_title(lang);
    let title_w = text::width(&title) as u16;
    put_text(buf, rect.x + 2, rect.y + 1, rect.width.saturating_sub(4), &title, bold(pal.fg(TokenId::TextPrimary)));
    if chrome != LoginChrome::Tight {
        let right = if login.tab == 0 {
            format!("{} · m {}", tr(lang, "4 种方式", "4 ways"), tr(lang, "切换", "switch"))
        } else {
            format!("{} · Ctrl+M {}", tr(lang, "4 种方式", "4 ways"), tr(lang, "切换", "switch"))
        };
        let rw = text::width(&right).min(rect.width.saturating_sub(4) as usize / 2) as u16;
        // Never overlap the title: in XS English (44 cols) the 24-col title and
        // the 17-col hint would start on the same column. Drop the hint instead.
        let title_end = rect.x + 2 + title_w;
        let right_start = rect.x + rect.width - 2 - rw;
        if rw > 0 && right_start >= title_end + 1 {
            put_right(buf, rect.x + rect.width - 2, rect.y + 1, rw, &right, pal.fg(TokenId::TextMuted));
        }
    }
    if chrome.draws_rule() {
        rule(buf, Rect::new(rect.x + 2, rect.y + 2, rect.width.saturating_sub(4), 1), pal.fg(TokenId::BorderSubtle), "─");
    }
    // Tabs.
    for (tab, chip) in overlays::login_tab_rects_for(lang, rect, chrome) {
        let labels = if compact { overlays::login_tab_short(lang, tab) } else { overlays::login_tab_full(lang, tab) };
        let piece = format!(" {} {labels} ", tab + 1);
        let style = if tab == login.tab {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
        };
        put_text(buf, chip.x, chip.y, chip.width, &piece, style);
    }
    let content = overlays::login_content_rect_for(rect, chrome);
    if content.width < 8 || content.height < 2 {
        return;
    }
    match login.tab {
        0 => draw_qr_tab(buf, model, content, login, rect),
        1 => draw_email_tab(buf, model, content, login),
        2 => draw_sms_tab(buf, model, content, login),
        _ => draw_cookie_tab(buf, model, content, login),
    }
    // Footer chips (the Tight QR layout folds Esc/m into the text column).
    if chrome.shows_chips() {
        let labels = overlays::login_chips_for_width(model, login, rect.width);
        for (action, chip) in overlays::login_chip_rects_with(model, rect, &labels) {
            let label = labels.iter().find(|(a, _)| *a == action).map(|(_, l)| l.clone()).unwrap_or_default();
            let primary = matches!(action, LoginChip::Refresh | LoginChip::Submit | LoginChip::SendCode);
            let style = if primary {
                pal.tag(TokenId::AccentPrimary)
            } else {
                pal.pair(TokenId::TextSecondary, TokenId::BgSurface)
            };
            put_text(buf, chip.x, chip.y, chip.width, &format!(" {label} "), style);
        }
    }
}

fn draw_qr_tab(buf: &mut Buffer, model: &Model, content: Rect, login: &LoginState, rect: Rect) {
    let pal = &model.palette;
    let lang = model.lang;
    let grid = overlays::login_active_qr(login);
    let fit = overlays::fit_login_qr(login, rect)
        .filter(|fit| fit.qr_cols <= content.width && fit.qr_rows <= content.height);
    let mut text_x = content.x;
    let mut text_w = content.width;
    if let (Some(grid), Some(fit)) = (grid, fit) {
        // Exact module rendering: 1 column per module, 2 vertical modules per
        // character row, light quiet zone on every side. Nothing is resampled,
        // scaled or clipped. Every cell of the block — modules, light modules
        // and quiet zone — gets the fixed dark-on-light style, so the code
        // stays scannable in every theme and in the Expired state.
        let rows = online::qr_render_rows_exact(grid, fit.quiet);
        let qr_style = online::qr_cell_style(pal.depth());
        let qr_right = content.x + fit.qr_cols;
        let qr_bottom = content.y + fit.qr_rows;
        for (i, row) in rows.iter().enumerate() {
            let y = content.y + i as u16;
            if y >= qr_bottom || y >= content.y + content.height {
                break;
            }
            for (dx, ch) in row.chars().enumerate() {
                let x = content.x + dx as u16;
                if x >= qr_right || x >= content.x + content.width {
                    break;
                }
                let cell = &mut buf[(x, y)];
                cell.reset();
                cell.set_char(ch);
                cell.set_style(qr_style);
            }
        }
        text_x = qr_right + overlays::LOGIN_QR_GAP;
        text_w = (content.x + content.width).saturating_sub(text_x);
    }
    let too_small = grid.is_some() && fit.is_none();
    let mut lines: Vec<(String, TokenId)> = Vec::new();
    if too_small {
        // Never draw a partial QR code: explain instead, and keep the other
        // login tabs (email / SMS / Cookie) one key or click away.
        let hint = tr(
            lang,
            "终端窗口过小，无法完整显示二维码 · 请放大窗口，或改用邮箱密码/短信验证码/Cookie 导入",
            "Terminal window too small for the full QR code · Enlarge the window, or sign in with email / SMS code / cookie",
        );
        for piece in text::wrap(hint, text_w.max(8) as usize) {
            lines.push((piece, TokenId::TextPrimary));
        }
        // Spacer only when the content area has room to spare (46x12 does not).
        if content.height > lines.len() as u16 + 2 {
            lines.push((String::new(), TokenId::TextMuted));
        }
    }
    match login.qr_phase {
        QrPhase::Idle => {
            lines.push((tr_lang(lang, "按 r 获取登录二维码", "Press r to get a login QR code"), TokenId::TextPrimary));
            lines.push((tr_lang(lang, "1 打开网易云音乐 App", "1 Open the NetEase Music app"), TokenId::TextSecondary));
            lines.push((tr_lang(lang, "2 扫一扫确认登录", "2 Scan and confirm"), TokenId::TextSecondary));
        }
        QrPhase::Loading => {
            lines.push((tr_lang(lang, "正在获取二维码…", "Fetching QR code…"), TokenId::TextPrimary));
        }
        QrPhase::WaitingScan => {
            if !too_small {
                lines.push((tr_lang(lang, "1 打开网易云音乐 App", "1 Open the NetEase Music app"), TokenId::TextSecondary));
                lines.push((tr_lang(lang, "2 扫一扫确认登录", "2 Scan and confirm"), TokenId::TextSecondary));
                lines.push((String::new(), TokenId::TextMuted));
            }
            lines.push((tr_lang(lang, "● 等待扫码…", "● Waiting for scan…"), TokenId::AccentSecondary));
        }
        QrPhase::WaitingConfirm => {
            if !too_small {
                lines.push((tr_lang(lang, "1 打开网易云音乐 App", "1 Open the NetEase Music app"), TokenId::TextSecondary));
                lines.push((tr_lang(lang, "2 扫一扫确认登录", "2 Scan and confirm"), TokenId::TextSecondary));
                lines.push((String::new(), TokenId::TextMuted));
            }
            lines.push((tr_lang(lang, "● 已扫码 · 请在手机上确认", "● Scanned · confirm on your phone"), TokenId::AccentSecondary));
        }
        QrPhase::Expired => {
            lines.push((tr_lang(lang, "二维码已过期", "QR code expired"), TokenId::StateWarning));
            lines.push((tr_lang(lang, "按 r 刷新二维码", "Press r to refresh"), TokenId::TextPrimary));
        }
        QrPhase::Error => {
            lines.push((tr_lang(lang, "二维码获取失败", "Could not get the QR code"), TokenId::StateDanger));
            lines.push((tr_lang(lang, "按 r 重试 · m 切换方式", "Press r to retry · m switches method"), TokenId::TextMuted));
        }
        QrPhase::Done => {
            lines.push((tr_lang(lang, "● 已确认 · 正在登录…", "● Confirmed · signing in…"), TokenId::AccentSecondary));
        }
    }
    if lines.is_empty() {
        lines.push((tr_lang(lang, "按 r 获取登录二维码", "Press r to get a login QR code"), TokenId::TextPrimary));
    }
    lines.push((tr_lang(lang, "5 分钟内有效 · 不写入日志", "Valid for 5 minutes · never logged"), TokenId::TextMuted));
    lines.push((tr_lang(lang, "仅登录后启用在线 · 凭据只存本机", "Enables online only · stored on this device"), TokenId::TextMuted));
    if fit.map(|f| !f.chrome.shows_chips()).unwrap_or(false) {
        // Tight QR layout has no footer chip row: keep Esc / m discoverable.
        lines.push((tr_lang(lang, "Esc 取消 · m 切换方式", "Esc cancel · m switch way"), TokenId::TextMuted));
    }
    let mut y = content.y;
    for (line, token) in lines {
        if y >= content.y + content.height {
            break;
        }
        if !line.is_empty() && text_w > 6 {
            put_text(buf, text_x, y, text_w, &line, pal.fg(token));
        }
        y += 1;
    }
    if let Some(err) = &login.error {
        let err = err.clone();
        // Shown under the explanatory column when the QR is drawn; full width otherwise.
        let ey = content.y + content.height.saturating_sub(1);
        if text_x > content.x {
            if ey >= content.y {
                put_text(buf, text_x, ey, text_w, &err, pal.fg(TokenId::StateDanger));
            }
        } else if ey >= content.y {
            put_text(buf, content.x, ey, content.width, &err, pal.fg(TokenId::StateDanger));
        }
    }
}

fn draw_email_tab(buf: &mut Buffer, model: &Model, content: Rect, login: &LoginState) {
    let lang = model.lang;
    let pal = &model.palette;
    let compact = content.height < 9;
    let fields = [("邮箱", "Email"), ("密码", "Password")];
    if compact {
        let mut y = content.y;
        for (i, (cn, en)) in fields.iter().enumerate() {
            if y >= content.y + content.height {
                break;
            }
            let focused = login.focus == i;
            let value = login.field(i);
            let shown = if login.field_masked(i) {
                "•".repeat(value.chars().count().min(20))
            } else {
                value.to_string()
            };
            let line = format!("{}  {}{}", tr(lang, cn, en), shown, if focused { "▌" } else { "" });
            put_text(buf, content.x, y, content.width, &line, if focused { bold(pal.fg(TokenId::TextPrimary)) } else { pal.fg(TokenId::TextSecondary) });
            y += 1;
        }
        draw_login_status(buf, model, Rect::new(content.x, y.min(content.y + content.height.saturating_sub(1)), content.width, 1), login);
        return;
    }
    let mut y = content.y;
    for (i, (cn, en)) in fields.iter().enumerate() {
        if y + 2 >= content.y + content.height {
            break;
        }
        draw_field(buf, model, content.x, y, content.width, tr(lang, cn, en), login.field(i), login.field_masked(i), login.focus == i);
        y += 3;
    }
    if y < content.y + content.height {
        put_text(buf, content.x, y, content.width, tr(lang, "仅登录后启用在线 · 凭据只存本机", "Enables online only · credentials stay local"), pal.fg(TokenId::TextMuted));
        y += 1;
    }
    let status = Rect::new(content.x, y.min(content.y + content.height.saturating_sub(1)), content.width, 1);
    draw_login_status(buf, model, status, login);
}

fn draw_sms_tab(buf: &mut Buffer, model: &Model, content: Rect, login: &LoginState) {
    let lang = model.lang;
    let pal = &model.palette;
    let fields = [("国家码", "Country"), ("手机号", "Phone"), ("验证码", "Code")];
    let compact = content.height < 12;
    if compact {
        let mut y = content.y;
        for (i, (cn, en)) in fields.iter().enumerate() {
            if y >= content.y + content.height {
                break;
            }
            let focused = login.focus == i;
            let value = login.field(i);
            let shown = if login.field_masked(i) {
                "•".repeat(value.chars().count().min(20))
            } else {
                value.to_string()
            };
            let extra = if i == 2 {
                match login.cooldown_remaining(std::time::Instant::now()) {
                    Some(left) => format!("  ({}s)", left),
                    None => String::new(),
                }
            } else {
                String::new()
            };
            let line = format!("{}  {}{}{}", tr(lang, cn, en), shown, if focused { "▌" } else { "" }, extra);
            put_text(buf, content.x, y, content.width, &line, if focused { bold(pal.fg(TokenId::TextPrimary)) } else { pal.fg(TokenId::TextSecondary) });
            y += 1;
        }
        draw_login_status(buf, model, Rect::new(content.x, y.min(content.y + content.height.saturating_sub(1)), content.width, 1), login);
        return;
    }
    let mut y = content.y;
    for (i, (cn, en)) in fields.iter().enumerate() {
        if y + 2 >= content.y + content.height {
            break;
        }
        draw_field(buf, model, content.x, y, content.width, tr(lang, cn, en), login.field(i), login.field_masked(i), login.focus == i);
        if i == 2 {
            let send = match login.cooldown_remaining(std::time::Instant::now()) {
                Some(left) => tr_owned_sms(lang, &format!("重新发送（{left}s）"), &format!("Resend in {left}s")),
                None => tr(lang, "Ctrl+S 发送验证码", "Ctrl+S send code").to_string(),
            };
            let sw = text::width(&send) as u16;
            if sw + 2 < content.width {
                put_right(buf, content.x + content.width - 6, y, sw, &send, pal.fg(TokenId::AccentSecondary));
            }
        }
        y += 3;
    }
    if y < content.y + content.height {
        put_text(buf, content.x, y, content.width, tr(lang, "仅登录后启用在线 · 验证码不回显、不写入日志", "Enables online only · codes are masked and never logged"), pal.fg(TokenId::TextMuted));
        y += 1;
    }
    let status = Rect::new(content.x, y.min(content.y + content.height.saturating_sub(1)), content.width, 1);
    draw_login_status(buf, model, status, login);
}

fn tr_owned_sms(lang: crate::i18n::Lang, cn: &str, en: &str) -> String {
    tr_lang(lang, cn, en)
}

fn draw_cookie_tab(buf: &mut Buffer, model: &Model, content: Rect, login: &LoginState) {
    let lang = model.lang;
    let pal = &model.palette;
    if content.height < 6 {
        let focused = login.focus == 0;
        let value = login.field(0);
        let line = format!(
            "Cookie  {}{}",
            "•".repeat(value.chars().count().min(24)),
            if focused { "▌" } else { "" }
        );
        put_text(buf, content.x, content.y, content.width, &line, bold(pal.fg(TokenId::TextPrimary)));
        draw_login_status(buf, model, Rect::new(content.x, (content.y + 1).min(content.y + content.height.saturating_sub(1)), content.width, 1), login);
        return;
    }
    draw_field(buf, model, content.x, content.y, content.width, tr(lang, "Cookie（掩码 · 校验成功才保存）", "Cookie (masked · saved only after verification)"), login.field(0), true, true);
    let mut y = content.y + 3;
    if y < content.y + content.height {
        put_text(buf, content.x, y, content.width, tr(lang, "仅从可信来源粘贴 · 不写入日志", "Paste only from a trusted source · never logged"), pal.fg(TokenId::TextMuted));
        y += 1;
    }
    if y < content.y + content.height {
        put_text(buf, content.x, y, content.width, tr(lang, "仅登录后启用在线 · 凭据只存本机", "Enables online only · credentials stay local"), pal.fg(TokenId::TextMuted));
        y += 1;
    }
    let status = Rect::new(content.x, y.min(content.y + content.height.saturating_sub(1)), content.width, 1);
    draw_login_status(buf, model, status, login);
}

fn draw_login_status(buf: &mut Buffer, model: &Model, rect: Rect, login: &LoginState) {
    let pal = &model.palette;
    if let Some(err) = &login.error {
        put_text(buf, rect.x, rect.y, rect.width, err, pal.fg(TokenId::StateDanger));
    } else if login.busy {
        put_text(buf, rect.x, rect.y, rect.width, tr(model.lang, "正在提交…", "Submitting…"), pal.fg(TokenId::TextMuted));
    } else if let Some(info) = &login.info {
        put_text(buf, rect.x, rect.y, rect.width, info, pal.fg(TokenId::AccentSecondary));
    }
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
    use crate::tui::online::QrGrid;
    use crate::tui::overlay::Overlay;
    use crate::tui::style::{Glyphs, Palette};
    use ratatui::style::{Color, Modifier};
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

    fn layout_for(model: &Model, cols: u16, rows: u16) -> Layout {
        Layout::compute(cols, rows, model.cfg.graphics.spectrum_rows, LayoutOpts::default())
    }

    /// Render the login modal through the real frame painter (scrim + panel +
    /// borders + login body) into an offscreen buffer.
    fn render_login(cols: u16, rows: u16, login: &LoginState) -> (Rect, Rect, Buffer) {
        let mut model = test_model(Lang::Cn);
        model.open_overlay(Overlay::Login(login.clone()), Instant::now());
        let layout = layout_for(&model, cols, rows);
        let overlay = model.overlays.top().unwrap().clone();
        let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
        let rect = overlays::prepare_modal(&mut buf, &model, &layout, &overlay);
        draw_login_modal(&mut buf, &model, rect, login);
        let content = overlays::login_content_rect(&model, rect);
        (rect, content, buf)
    }

    fn compact_rect(buf: &Buffer, rect: Rect) -> String {
        let mut out = String::new();
        for y in rect.top()..rect.bottom() {
            for x in rect.left()..rect.right() {
                out.push_str(buf[(x, y)].symbol());
            }
        }
        out.chars().filter(|c| !c.is_whitespace()).collect()
    }

    fn qr_dark() -> Color {
        Color::Rgb(online::QR_DARK_RGB[0], online::QR_DARK_RGB[1], online::QR_DARK_RGB[2])
    }

    fn qr_light() -> Color {
        Color::Rgb(online::QR_LIGHT_RGB[0], online::QR_LIGHT_RGB[1], online::QR_LIGHT_RGB[2])
    }

    /// Asserts the rendered QR block at the top-left of \`content\` is the exact
    /// reference matrix: every glyph matches, every cell (quiet zone, light
    /// module and dark module alike) carries the fixed dark-on-light style with
    /// no DIM, and decoding the half-blocks yields the QrGrid module for module.
    fn assert_qr_block(buf: &Buffer, content: Rect, grid: &QrGrid, quiet: usize, phase: QrPhase) {
        let expected = online::qr_render_rows_exact(grid, quiet);
        let (cols, rows) = online::qr_exact_size(grid, quiet);
        assert_eq!(expected.len(), rows, "{phase:?}: row count");
        for (dy, row) in expected.iter().enumerate() {
            assert_eq!(row.chars().count(), cols, "{phase:?}: row width");
            let y = content.y + dy as u16;
            for (dx, ch) in row.chars().enumerate() {
                let x = content.x + dx as u16;
                let cell = &buf[(x, y)];
                assert_eq!(cell.symbol().chars().next(), Some(ch), "{phase:?}: glyph at ({dx},{dy})");
                assert_eq!(cell.fg, qr_dark(), "{phase:?}: QR fg at ({dx},{dy})");
                assert_eq!(cell.bg, qr_light(), "{phase:?}: QR bg at ({dx},{dy})");
                assert!(!cell.modifier.contains(Modifier::DIM), "{phase:?}: QR cell must never be dimmed");
            }
        }
        for gy in 0..grid.height {
            for gx in 0..grid.width {
                let px = quiet + gx;
                let py = quiet + gy;
                let ch = buf[(content.x + px as u16, content.y + (py / 2) as u16)]
                    .symbol()
                    .chars()
                    .next()
                    .expect("QR glyph");
                let dark = match (py % 2, ch) {
                    (0, '█') | (0, '▀') => true,
                    (0, '▄') | (0, ' ') => false,
                    (1, '█') | (1, '▄') => true,
                    (1, '▀') | (1, ' ') => false,
                    other => panic!("unexpected QR glyph {other:?} at ({gx},{gy})"),
                };
                assert_eq!(dark, grid.module(gx, gy), "{phase:?}: module ({gx},{gy}) differs from QrGrid");
            }
        }
    }

    fn assert_complete_borders(buf: &Buffer, rect: Rect, label: &str) {
        assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭", "{label}: top-left");
        assert_eq!(buf[(rect.x + rect.width - 1, rect.y)].symbol(), "╮", "{label}: top-right");
        assert_eq!(buf[(rect.x, rect.y + rect.height - 1)].symbol(), "╰", "{label}: bottom-left");
        assert_eq!(
            buf[(rect.x + rect.width - 1, rect.y + rect.height - 1)].symbol(),
            "╯",
            "{label}: bottom-right"
        );
        for x in (rect.x + 1)..(rect.x + rect.width - 1) {
            assert_eq!(buf[(x, rect.y)].symbol(), "─", "{label}: top border gap at x={x}");
            assert_eq!(buf[(x, rect.y + rect.height - 1)].symbol(), "─", "{label}: bottom border gap at x={x}");
        }
        for y in (rect.y + 1)..(rect.y + rect.height - 1) {
            assert_eq!(buf[(rect.x, y)].symbol(), "│", "{label}: left border gap at y={y}");
            assert_eq!(
                buf[(rect.x + rect.width - 1, y)].symbol(),
                "│",
                "{label}: right border gap at y={y}"
            );
        }
    }

    #[test]
    fn qr_tab_fits_complete_exact_code_at_every_supported_breakpoint() {
        let grid = online::demo_qr_grid();
        let mut login = LoginState::new();
        login.qr_grid = Some(grid.clone());
        login.qr_phase = QrPhase::WaitingScan;
        for (cols, rows, chrome, quiet) in [
            (132u16, 44u16, LoginChrome::Full, 4usize),
            (110, 30, LoginChrome::Full, 4),
            (80, 24, LoginChrome::Compact, 2),
        ] {
            let (rect, content, buf) = render_login(cols, rows, &login);
            let fit = overlays::fit_login_qr(&login, rect).expect("QR fits");
            assert_eq!((fit.chrome, fit.quiet), (chrome, quiet), "{cols}x{rows}");
            let (qr_cols, qr_rows) = online::qr_exact_size(&grid, quiet);
            assert_eq!((fit.qr_cols as usize, fit.qr_rows as usize), (qr_cols, qr_rows));
            // Content height equals the exact QR block height: nothing hidden.
            assert_eq!(content.height, qr_rows as u16, "{cols}x{rows}: content height");
            assert_qr_block(&buf, content, &grid, quiet, QrPhase::WaitingScan);
            assert_complete_borders(&buf, rect, &format!("{cols}x{rows}"));
            // QR block strictly inside the panel; 2-column gap before the text column.
            assert!(content.x > rect.x, "{cols}x{rows}: QR starts inside the left border");
            assert!(
                content.x + fit.qr_cols + 2 < rect.x + rect.width - 1,
                "{cols}x{rows}: text column fits before the right border"
            );
            let text_x = content.x + fit.qr_cols + overlays::LOGIN_QR_GAP;
            for dx in content.x + fit.qr_cols..text_x {
                assert_eq!(buf[(dx, content.y)].symbol(), " ", "{cols}x{rows}: gap column {dx}");
            }
            let text = compact_rect(
                &buf,
                Rect::new(text_x, content.y, content.x + content.width - text_x, content.height),
            );
            assert!(text.contains("等待扫码"), "{cols}x{rows}: {text}");
            assert!(text.contains("1打开网易云音乐App"), "{cols}x{rows}: {text}");
            assert!(text.contains("仅登录后启用在线·凭据只存本机"), "{cols}x{rows}: {text}");
        }
    }

    #[test]
    fn qr_tab_renders_exact_full_contrast_code_for_every_visible_phase() {
        let grid = online::demo_qr_grid();
        for phase in [QrPhase::WaitingScan, QrPhase::WaitingConfirm, QrPhase::Expired, QrPhase::Done] {
            let mut login = LoginState::new();
            login.qr_grid = Some(grid.clone());
            login.qr_phase = phase;
            let (rect, content, buf) = render_login(132, 44, &login);
            let fit = overlays::fit_login_qr(&login, rect).expect("QR fits 132x44");
            assert_eq!((fit.chrome, fit.quiet), (LoginChrome::Full, 4), "{phase:?}");
            assert_eq!(content.height, fit.qr_rows, "{phase:?}: full QR height without clipping");
            // Expired / Done / WaitingConfirm keep the exact same full-contrast QR.
            assert_qr_block(&buf, content, &grid, 4, phase);
            let text_x = content.x + fit.qr_cols + overlays::LOGIN_QR_GAP;
            let text = compact_rect(
                &buf,
                Rect::new(text_x, content.y, content.x + content.width - text_x, content.height),
            );
            match phase {
                QrPhase::WaitingScan => {
                    assert!(text.contains("等待扫码") && text.contains("2扫一扫确认登录"), "{text}")
                }
                QrPhase::WaitingConfirm => assert!(text.contains("已扫码·请在手机上确认"), "{text}"),
                QrPhase::Expired => {
                    assert!(text.contains("二维码已过期") && text.contains("按r刷新二维码"), "{text}")
                }
                QrPhase::Done => assert!(text.contains("已确认·正在登录"), "{text}"),
                _ => unreachable!(),
            }
            assert!(text.contains("5分钟内有效·不写入日志"), "{phase:?}: {text}");
            assert!(text.contains("仅登录后启用在线·凭据只存本机"), "{phase:?}: {text}");
            assert_complete_borders(&buf, rect, &format!("{phase:?}"));
            assert!(content.y + fit.qr_rows < rect.y + rect.height - 1, "{phase:?}: QR above bottom border");
        }
    }

    #[test]
    fn qr_tab_draws_no_code_in_idle_loading_or_error() {
        for phase in [QrPhase::Idle, QrPhase::Loading, QrPhase::Error] {
            let mut login = LoginState::new();
            if phase == QrPhase::Error {
                // Stale matrix from an earlier attempt must stay hidden.
                login.qr_grid = Some(online::demo_qr_grid());
            }
            login.qr_phase = phase;
            let (rect, content, buf) = render_login(132, 44, &login);
            let mut qr_cells = 0;
            for y in content.top()..content.bottom() {
                for x in content.left()..content.right() {
                    let cell = &buf[(x, y)];
                    if cell.fg == qr_dark() && cell.bg == qr_light() {
                        qr_cells += 1;
                    }
                }
            }
            assert_eq!(qr_cells, 0, "{phase:?}: no QR cells may be painted");
            let text = compact_rect(&buf, content);
            match phase {
                QrPhase::Idle => assert!(text.contains("按r获取登录二维码"), "{text}"),
                QrPhase::Loading => assert!(text.contains("正在获取二维码…"), "{text}"),
                QrPhase::Error => {
                    assert!(text.contains("二维码获取失败") && text.contains("按r重试·m切换方式"), "{text}")
                }
                _ => unreachable!(),
            }
            assert_complete_borders(&buf, rect, &format!("{phase:?}"));
        }
    }

    #[test]
    fn qr_tab_too_small_shows_hint_without_a_partial_code() {
        let grid = online::demo_qr_grid();
        let mut login = LoginState::new();
        login.qr_grid = Some(grid);
        login.qr_phase = QrPhase::WaitingScan;
        for (cols, rows) in [(60u16, 20u16), (46, 12)] {
            let (rect, content, buf) = render_login(cols, rows, &login);
            assert!(overlays::fit_login_qr(&login, rect).is_none(), "{cols}x{rows}");
            for y in content.top()..content.bottom() {
                for x in content.left()..content.right() {
                    let cell = &buf[(x, y)];
                    assert!(
                        !matches!(cell.symbol(), "█" | "▀" | "▄"),
                        "{cols}x{rows}: partial QR glyph {:?} inside the hint",
                        cell.symbol()
                    );
                    assert!(
                        !(cell.fg == qr_dark() && cell.bg == qr_light()),
                        "{cols}x{rows}: QR cell style painted without a complete code"
                    );
                }
            }
            let text = compact_rect(&buf, content);
            for needle in [
                "终端窗口过小",
                "无法完整显示二维码",
                "请放大窗口",
                "或改用邮箱密码",
                "短信验证码",
                "Cookie导入",
                "等待扫码",
            ] {
                assert!(text.contains(needle), "{cols}x{rows}: hint missing {needle:?}: {text}");
            }
            // The modal keeps its title, Esc and all four switchable tabs.
            let panel = compact_rect(&buf, rect);
            assert!(panel.contains("登录·网易云音乐"), "{cols}x{rows}: {panel}");
            assert!(panel.contains("Esc取消"), "{cols}x{rows}: {panel}");
            if cols >= 56 {
                for tab in ["二维码", "邮箱密码", "短信验证", "Cookie导入"] {
                    assert!(panel.contains(tab), "{cols}x{rows}: tab {tab} missing");
                }
            } else {
                for tab in ["扫码", "邮箱", "短信", "Cookie"] {
                    assert!(panel.contains(tab), "{cols}x{rows}: short tab {tab} missing");
                }
            }
            assert_complete_borders(&buf, rect, &format!("{cols}x{rows}"));
        }
    }

    #[test]
    fn real_37_module_qr_renders_complete_in_tight_layout_at_80x24() {
        let code = qrcode::QrCode::with_error_correction_level(
            b"https://music.163.com/login?codekey=9e19c5d0-1234-4abc-9def-0123456789ab",
            qrcode::EcLevel::M,
        )
        .expect("qr code");
        let width = code.width();
        let modules = code
            .to_colors()
            .into_iter()
            .map(|c| c == qrcode::types::Color::Dark)
            .collect();
        let grid = QrGrid { width, height: width, modules };
        assert_eq!(width, 37);
        let mut login = LoginState::new();
        login.qr_grid = Some(grid.clone());
        login.qr_phase = QrPhase::WaitingScan;
        let (rect, content, buf) = render_login(80, 24, &login);
        let fit = overlays::fit_login_qr(&login, rect).expect("37x37 fits 80x24");
        assert_eq!(
            (fit.chrome, fit.quiet, fit.qr_cols, fit.qr_rows),
            (LoginChrome::Tight, 2, 41, 21)
        );
        assert_eq!(rect, Rect::new(1, 0, 78, 24));
        assert_eq!(content, Rect::new(3, 2, 74, 21));
        assert_qr_block(&buf, content, &grid, 2, QrPhase::WaitingScan);
        // Title and all four tabs share the row above the QR, inside the border.
        let title_row = compact_rect(&buf, Rect::new(rect.x + 1, rect.y + 1, rect.width - 2, 1));
        assert!(title_row.contains("登录·网易云音乐"), "{title_row}");
        for tab in ["二维码", "邮箱密码", "短信验证", "Cookie导入"] {
            assert!(title_row.contains(tab), "tight tabs missing {tab}: {title_row}");
        }
        // No chip row exists in Tight mode; Esc/m stay discoverable in the text column.
        let text_x = content.x + fit.qr_cols + overlays::LOGIN_QR_GAP;
        let text = compact_rect(
            &buf,
            Rect::new(text_x, content.y, content.x + content.width - text_x, content.height),
        );
        assert!(text.contains("Esc取消·m切换方式"), "{text}");
        assert_complete_borders(&buf, rect, "tight 80x24");
    }

    #[test]
    fn non_qr_login_tabs_keep_title_tabs_content_and_borders_at_every_breakpoint() {
        for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
            for tab in 1..4usize {
                let mut login = LoginState::new();
                login.tab = tab;
                let (rect, content, buf) = render_login(cols, rows, &login);
                assert_complete_borders(&buf, rect, &format!("tab {tab} {cols}x{rows}"));
                let panel = compact_rect(&buf, rect);
                assert!(panel.contains("登录·网易云音乐"), "tab {tab} {cols}x{rows}: {panel}");
                assert!(panel.contains("Esc取消"), "tab {tab} {cols}x{rows}: {panel}");
                assert!(content.x > rect.x && content.x + content.width < rect.x + rect.width - 1);
                assert!(content.y > rect.y && content.y + content.height <= rect.y + rect.height - 1);
            }
        }
    }
}
