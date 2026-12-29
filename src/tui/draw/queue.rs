//! Right sheets (design §3.7): queue, playlists, downloads & cache, ≡ menu,
//! lyric options and stage spectrum options. The transport stays visible.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use super::{bold, clear_fill, fill, put_right, put_text, rule, text};
use super::super::layout::Layout;
use super::super::model::Model;
use crate::daemon::PlaybackState;
use super::super::online;
use super::super::overlay::{MenuAction, Overlay};
use super::super::settings;
use super::super::strings::{mode_label, tr};
use crate::theme::TokenId;

/// Geometry of a sheet: starts under the top bar (home) or breadcrumb (stage),
/// ends at the transport top (when it is visible) or the last row.
pub fn sheet_rect(model: &Model, layout: &Layout) -> Rect {
    let top = if model.stage_is_base() { 2 } else { 1 };
    let bottom = if model.transport_visible() {
        layout.transport.y
    } else {
        layout.rows
    };
    layout.sheet_rect(top, bottom)
}

/// Content rows inside a sheet frame (below header rule, above footer rule).
pub fn content_rect(rect: Rect) -> Rect {
    if rect.width < 4 || rect.height < 6 {
        return Rect::default();
    }
    Rect::new(rect.x + 1, rect.y + 3, rect.width - 2, rect.height - 5)
}

/// Row index under the cursor in a sheet list (`two_line` rows are 2 high).
pub fn item_row_at(model: &Model, layout: &Layout, y: u16, two_line: bool) -> Option<usize> {
    let rect = sheet_rect(model, layout);
    let content = content_rect(rect);
    if y < content.y || y >= content.y + content.height {
        return None;
    }
    let row_h = if two_line { 2 } else { 1 };
    Some(((y - content.y) / row_h) as usize)
}

fn draw_frame(buf: &mut Buffer, model: &Model, rect: Rect, title: &str, right: &str, hint: &str) {
    let pal = &model.palette;
    let bg = pal.pair(TokenId::TextPrimary, TokenId::BgElevated);
    clear_fill(buf, rect, bg);
    if rect.width < 6 || rect.height < 5 {
        return;
    }
    let border = pal.fg(TokenId::BorderStrong);
    // Rounded top line.
    put_text(buf, rect.x, rect.y, 1, "╭", border);
    rule(buf, Rect::new(rect.x + 1, rect.y, rect.width - 2, 1), border, "─");
    put_text(buf, rect.x + rect.width - 1, rect.y, 1, "╮", border);
    // Header.
    let hy = rect.y + 1;
    put_text(buf, rect.x + 1, hy, rect.width - 2, title, bold(pal.fg(TokenId::TextPrimary)));
    if !right.is_empty() {
        let rw = text::width(right).min(rect.width.saturating_sub(10) as usize) as u16;
        put_right(buf, rect.x + rect.width - 1, hy, rw, right, pal.fg(TokenId::TextMuted));
    }
    rule(buf, Rect::new(rect.x + 1, rect.y + 2, rect.width - 2, 1), pal.fg(TokenId::BorderSubtle), "─");
    // Footer rule + hint.
    let fy = rect.y + rect.height - 2;
    rule(buf, Rect::new(rect.x + 1, fy, rect.width - 2, 1), pal.fg(TokenId::BorderSubtle), "─");
    put_text(buf, rect.x + 1, fy + 1, rect.width - 2, hint, pal.fg(TokenId::TextMuted));
}

/// Scrim painted over the room to the left of a right sheet.
///
/// Matches `prepare_modal`: keep the underlay glyphs dimmed, and while a Kitty
/// negative-z backdrop image is active leave the cell background untouched so
/// the image stays visible; otherwise tint the room with `BgScrim`.
pub(crate) fn sheet_scrim(model: &Model) -> Style {
    if model.background_image_active {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        model.palette.bg(TokenId::BgScrim).add_modifier(Modifier::DIM)
    }
}

pub fn draw_sheet(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, overlay: &Overlay) {
    let layout = ctx.layout;
    let rect = sheet_rect(model, layout);
    if rect.width < 8 || rect.height < 5 {
        return;
    }
    // Dim the room on the left without touching the sheet columns, matching
    // the modal scrim (DIM only when a Kitty backdrop is visible).
    let left = Rect::new(0, rect.y, rect.x, rect.height);
    fill(buf, left, sheet_scrim(model));
    match overlay {
        Overlay::Queue => draw_queue(buf, model, ctx, rect),
        Overlay::PlaylistOpen { playlists, sel, detail, detail_scroll, .. } => {
            draw_playlists(buf, model, ctx, rect, playlists, *sel, detail, *detail_scroll)
        }
        Overlay::Downloads { sel, scroll } => draw_downloads(buf, model, ctx, rect, *sel, *scroll),
        Overlay::Menu { sel, scroll } => draw_menu(buf, model, ctx, rect, *sel, *scroll),
        Overlay::LyricsOptions { sel } => draw_lyrics_options(buf, model, ctx, rect, *sel),
        Overlay::SpectrumOptions { sel } => draw_spectrum_options(buf, model, ctx, rect, *sel),
        _ => {}
    }
}

fn layer_badge(model: &Model) -> String {
    format!("{} {} · Esc {}", tr(model.lang, "叠", "stack"), model.overlays.len(), tr(model.lang, "收起", "close"))
}

fn source_tag(model: &Model, path: &str) -> String {
    online::source_tag(model.lang, path).to_string()
}

fn draw_queue(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, rect: Rect) {
    let pal = &model.palette;
    let lang = model.lang;
    let (order, repeat) = model
        .status
        .as_ref()
        .map(|s| (s.order, s.repeat))
        .unwrap_or((crate::core::PlaybackOrder::Seq, crate::core::Repeat::Off));
    let total = model.queue.queue_len.max(model.queue.items.len());
    let pos = model.queue.queue_pos.map(|p| p + 1).unwrap_or(0);
    let title = format!("{} {}/{}", tr(lang, "队列", "Queue"), pos, total);
    let right = format!("{} · {}", mode_label(lang, order, repeat), layer_badge(model));
    let hint = if total == 0 {
        tr(lang, "Esc 收起 · v 关闭", "Esc close · v toggles")
    } else {
        tr(lang, "j/k 选择 · Enter 播放 · e 下一首 · x 移除 · K/J 移序 · R 重试 · i 详情 · Ctrl+U 清空", "j/k select · Enter play · e next · x remove · K/J move · R retry · i info · Ctrl+U clear")
    };
    draw_frame(buf, model, rect, &title, &right, hint);
    let content = content_rect(rect);
    if content.height < 1 {
        return;
    }
    if model.queue.items.is_empty() {
        put_text(buf, content.x, content.y + content.height / 2, content.width, tr(lang, "队列是空的", "The queue is empty"), bold(pal.fg(TokenId::TextPrimary)));
        if content.height > 1 {
            put_text(buf, content.x, content.y + content.height / 2 + 1, content.width, tr(lang, "在首页选一张专辑，按 Enter 播放", "Pick an album on the home page and press Enter"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    let rows = (content.height / 2).max(1) as usize;
    let offset = model.queue_offset.min(model.queue.items.len().saturating_sub(1));
    let _ = ctx;
    for row in 0..rows {
        let index = offset + row;
        let Some(entry) = model.queue.items.get(index) else {
            break;
        };
        let y = content.y + (row as u16) * 2;
        if y >= content.y + content.height {
            break;
        }
        let selected = index == model.queue_sel;
        let base = if selected {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
        };
        let line_h = (content.y + content.height - y).min(2);
        fill(buf, Rect::new(content.x, y, content.width, line_h), base);
        let marker = if entry.current {
            "●"
        } else if selected {
            "▸"
        } else {
            " "
        };
        let marker_style = if entry.current {
            bold(pal.fg(TokenId::StatePlaying))
        } else {
            bold(pal.fg(TokenId::AccentPrimary))
        };
        put_text(buf, content.x, y, 1, marker, marker_style);
        let tag = format!("[{}]", source_tag(model, &entry.track.path));
        let remote_id = online::remote_song_id(&entry.track.path);
        let tag_style = if remote_id.is_some() {
            pal.fg(TokenId::AccentSecondary)
        } else {
            pal.fg(TokenId::TextMuted)
        };
        let mut x = content.x + 2;
        x += put_text(buf, x, y, content.width.saturating_sub(2), &tag, tag_style);
        x += 1;
        let dur = super::fmt_time_config(entry.track.duration_ms, model.cfg.ui.time_format);
        let dur_w = text::width(&dur) as u16;
        let title_w = content.x + content.width - dur_w - 1;
        if title_w > x {
            put_text(buf, x, y, title_w - x, &entry.track.title, bold(base));
        }
        put_text(buf, content.x + content.width - dur_w, y, dur_w, &dur, pal.fg(TokenId::TextMuted));
        // Second line: status (remote tracks use the online status vocabulary).
        let status = if let Some(tid) = remote_id {
            let is_next = model.queue.queue_pos.map(|p| p + 1 == index).unwrap_or(false);
            online::remote_queue_status(lang, model, tid, entry.current, is_next)
        } else if entry.current {
            match model.status.as_ref().map(|s| s.state) {
                Some(PlaybackState::Paused) => tr(lang, "本地 · 已暂停", "Local · paused").to_string(),
                Some(PlaybackState::Playing) => tr(lang, "本地 · 正在播放", "Local · playing").to_string(),
                _ => tr(lang, "本地 · 当前", "Local · current").to_string(),
            }
        } else {
            tr(lang, "本地 · 待播", "Local · queued").to_string()
        };
        let sub_style = if selected {
            pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
        } else {
            pal.fg(TokenId::TextMuted)
        };
        if line_h >= 2 {
            put_text(buf, content.x + 2, y + 1, content.width.saturating_sub(2), &format!("{} — {}", entry.track.artist, status), sub_style);
        }
    }
}

fn draw_playlists(
    buf: &mut Buffer,
    model: &Model,
    ctx: &super::DrawCtx,
    rect: Rect,
    playlists: &[crate::daemon::PlaylistInfo],
    sel: usize,
    detail: &Option<crate::daemon::PlaylistDetail>,
    detail_scroll: usize,
) {
    let pal = &model.palette;
    let lang = model.lang;
    let title = format!("{} {}", tr(lang, "播放列表", "Playlists"), playlists.len());
    let right = layer_badge(model);
    let hint = tr(lang, "j/k 选择 · Enter 播放 · x 删除 · Ctrl+S 保存当前队列", "j/k select · Enter play · x delete · Ctrl+S save queue");
    draw_frame(buf, model, rect, &title, &right, hint);
    let content = content_rect(rect);
    if content.height < 1 {
        return;
    }
    let _ = ctx;
    if playlists.is_empty() {
        put_text(buf, content.x, content.y + content.height / 2, content.width, tr(lang, "还没有播放列表", "No playlists yet"), bold(pal.fg(TokenId::TextPrimary)));
        if content.height > 1 {
            put_text(buf, content.x, content.y + content.height / 2 + 1, content.width, tr(lang, "Ctrl+S 把当前队列保存为播放列表", "Ctrl+S saves the current queue"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    let list_rows = (content.height / 2).max(1) as usize;
    let list_rows = list_rows.min(playlists.len());
    let list_h = (list_rows as u16 * 2).min(content.height);
    for row in 0..list_rows {
        let y = content.y + (row as u16) * 2;
        let is_sel = row == sel.min(playlists.len() - 1);
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
        };
        fill(buf, Rect::new(content.x, y, content.width, 2), base);
        put_text(buf, content.x, y, 2, if is_sel { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
        let pl = &playlists[row];
        let count = format!("{} {}", pl.entries, tr(lang, "首", "tracks"));
        let cw = text::width(&count) as u16;
        put_text(buf, content.x + 2, y, content.width.saturating_sub(2 + cw + 1), &pl.name, bold(base));
        put_text(buf, content.x + content.width - cw, y, cw, &count, pal.fg(TokenId::TextMuted));
        put_text(buf, content.x + 2, y + 1, content.width.saturating_sub(2), tr(lang, "Enter 播放全部", "Enter plays all"), if is_sel { base } else { pal.fg(TokenId::TextMuted) });
    }
    // Detail preview below the list.
    let detail_y = content.y + list_h + 1;
    if detail_y + 1 < content.y + content.height {
        rule(buf, Rect::new(content.x, detail_y, content.width, 1), pal.fg(TokenId::BorderSubtle), "─");
        let mut y = detail_y + 1;
        match detail {
            Some(detail) => {
                let shown = (content.y + content.height).saturating_sub(y) as usize;
                let start = detail_scroll.min(detail.entries.len().saturating_sub(1));
                for (i, entry) in detail.entries.iter().enumerate().skip(start).take(shown) {
                    let line = format!("{:>2}. {}", i + 1, entry.title.clone().unwrap_or_else(|| entry.path.clone()));
                    put_text(buf, content.x, y, content.width, &line, pal.fg(TokenId::TextSecondary));
                    y += 1;
                    if y >= content.y + content.height {
                        break;
                    }
                }
            }
            None => {
                put_text(buf, content.x, y, content.width, tr(lang, "选择左侧播放列表查看曲目", "Select a playlist to preview its tracks"), pal.fg(TokenId::TextMuted));
            }
        }
    }
}

fn downloads_cache_height(content: Rect) -> u16 {
    // Group header + limit line + usage line + dirs (2) + spacing
    if content.height >= 18 {
        8
    } else if content.height >= 10 {
        4
    } else {
        0
    }
}

fn downloads_visible_rows(_model: &Model, content: Rect) -> usize {
    let list_h = content.height.saturating_sub(downloads_cache_height(content));
    (list_h / 2).max(1) as usize
}

fn downloads_offset(model: &Model, visible: usize) -> usize {
    let len = model.online.downloads.len();
    if len == 0 {
        return 0;
    }
    let sel = model.online.downloads_sel.min(len - 1);
    if sel >= visible {
        (sel + 1 - visible).min(len.saturating_sub(visible.max(1)))
    } else {
        0
    }
}

/// Row index under the cursor in the downloads sheet list.
pub fn downloads_row_at(model: &Model, layout: &Layout, y: u16) -> Option<usize> {
    let rect = sheet_rect(model, layout);
    let content = content_rect(rect);
    if content.height == 0 || y < content.y || y >= content.y + content.height {
        return None;
    }
    let visible = downloads_visible_rows(model, content);
    let offset = downloads_offset(model, visible);
    let row = ((y - content.y) / 2) as usize;
    let index = offset + row;
    if index < model.online.downloads.len() {
        Some(index)
    } else {
        None
    }
}

fn draw_downloads(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, rect: Rect, sel: usize, scroll: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let o = &model.online;
    let title = format!("{} {}", tr(lang, "下载与缓存", "Downloads & cache"), o.downloads.len());
    let right = layer_badge(model);
    let hint = tr(
        lang,
        "j/k 选择 · r 重试失败 · c 清缓存 · C 清下载 · o/O 打开目录 · Esc 收起",
        "j/k select · r retry · c clean cache · C clean downloads · o/O folders · Esc close",
    );
    draw_frame(buf, model, rect, &title, &right, hint);
    let content = content_rect(rect);
    let _ = (ctx, sel, scroll);
    if content.height < 2 {
        return;
    }
    let cache_h = downloads_cache_height(content);
    let list_area = Rect::new(content.x, content.y, content.width, content.height.saturating_sub(cache_h));
    let mut y = content.y;
    let active = o.active_download_count();
    let failed = o.failed_download_count();
    let done = o.done_download_count();
    let counts = if active + failed + done == 0 {
        String::new()
    } else {
        format!("  {} {} · {} {} · {} {}", tr(lang, "进行中", "active"), active, tr(lang, "失败", "failed"), failed, tr(lang, "完成", "done"), done)
    };
    put_text(buf, list_area.x, y, list_area.width, &format!("▍{}{}", tr(lang, "下载队列", "Downloads"), counts), bold(pal.fg(TokenId::AccentSecondary)));
    y += 1;
    if list_area.height <= 1 {
        return;
    }
    if o.downloads.is_empty() {
        put_text(buf, list_area.x, y, list_area.width, tr(lang, "暂无下载任务", "No downloads yet"), pal.fg(TokenId::TextMuted));
        if y + 1 < list_area.y + list_area.height {
            put_text(buf, list_area.x, y + 1, list_area.width, tr(lang, "在歌单或专辑详情按 D 下载全部", "Press D on a playlist or album to download"), pal.fg(TokenId::TextMuted));
        }
    } else {
        let list_y = y;
        let list_h = list_area.height.saturating_sub(1);
        let visible = ((list_h / 2).max(1)) as usize;
        let offset = downloads_offset(model, visible);
        let selected_sel = o.downloads_sel.min(o.downloads.len().saturating_sub(1));
        for row in 0..visible {
            let index = offset + row;
            let Some(item) = o.downloads.get(index) else { break; };
            let yy = list_y + (row as u16) * 2;
            if yy >= list_y + list_h {
                break;
            }
            let selected = index == selected_sel;
            let base = if selected {
                pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
            } else {
                pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
            };
            let line_h = (list_y + list_h - yy).min(2);
            fill(buf, Rect::new(list_area.x, yy, list_area.width, line_h), base);
            put_text(buf, list_area.x, yy, 2, if selected { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
            let (state_text, state_token) = match &item.phase {
                crate::tui::online::DownloadPhase::Queued => (tr(lang, "排队中", "queued").to_string(), TokenId::TextMuted),
                crate::tui::online::DownloadPhase::Running { .. } => {
                    let pct = item.percent().unwrap_or(0);
                    (format!("{pct}%"), TokenId::AccentSecondary)
                }
                crate::tui::online::DownloadPhase::Done { .. } => (tr(lang, "完成", "done").to_string(), TokenId::StateSuccess),
                crate::tui::online::DownloadPhase::Failed { needs_login, .. } => {
                    if *needs_login {
                        (tr(lang, "需登录", "sign in").to_string(), TokenId::StateWarning)
                    } else {
                        (tr(lang, "失败", "failed").to_string(), TokenId::StateDanger)
                    }
                }
            };
            let sw = text::width(&state_text) as u16;
            let rx = list_area.x + list_area.width.saturating_sub(sw);
            put_text(buf, rx, yy, sw, &state_text, pal.fg(state_token));
            let tag = tr(lang, "[云]", "[C]");
            let title_line = format!("{tag} {}", item.track.title);
            put_text(buf, list_area.x + 2, yy, rx.saturating_sub(list_area.x + 3), &title_line, bold(base));
            if line_h >= 2 {
                let sub_style = if selected {
                    pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
                } else {
                    pal.fg(TokenId::TextMuted)
                };
                let artist = online::track_label(&item.track);
                let detail = match &item.phase {
                    crate::tui::online::DownloadPhase::Queued => tr(lang, "等待开始", "waiting").to_string(),
                    crate::tui::online::DownloadPhase::Running { bytes_done, total } => {
                        let left = total.map(|t| format!(" / {}", online::format_bytes(t))).unwrap_or_default();
                        format!("{} {}{left}", tr(lang, "已下载", "downloaded"), online::format_bytes(*bytes_done))
                    }
                    crate::tui::online::DownloadPhase::Done { downgraded, actual, .. } => {
                        let mut s = tr(lang, "原格式已保存", "saved in original format").to_string();
                        if let Some(q) = actual {
                            s = format!("{} · {}", s, q.as_str());
                        }
                        if *downgraded {
                            s.push_str(&format!(" · {}", tr(lang, "已降级", "downgraded")));
                        }
                        s
                    }
                    crate::tui::online::DownloadPhase::Failed { message, retryable, needs_login, .. } => {
                        let mut s = format!("{}: {message}", tr(lang, "失败原因", "reason"));
                        if *needs_login {
                            s.push_str(&format!(" · Enter {}", tr(lang, "重新登录", "sign in")));
                        } else if *retryable {
                            s.push_str(&format!(" · r {}", tr(lang, "重试", "retry")));
                        }
                        s
                    }
                };
                put_text(buf, list_area.x + 2, yy + 1, list_area.width.saturating_sub(2), &format!("{artist} · {detail}"), sub_style);
            }
        }
    }
    // Cache stats block at the bottom of the sheet.
    if cache_h >= 4 {
        let cy = content.y + content.height - cache_h;
        rule(buf, Rect::new(content.x, cy, content.width, 1), pal.fg(TokenId::BorderSubtle), "─");
        let mut yy = cy + 1;
        put_text(buf, content.x, yy, content.width, &format!("▍{}", tr(lang, "缓存", "Cache")), bold(pal.fg(TokenId::AccentSecondary)));
        yy += 1;
        let max_mb = if o.cache_max_mb > 0 { o.cache_max_mb } else { model.cfg.providers.netease.cache.max_size_mb as u64 };
        let max_txt = if max_mb >= 1024 { format!("{:.0} GB", max_mb as f64 / 1024.0) } else { format!("{max_mb} MB") };
        let usage = online::format_bytes(o.cache_usage_bytes);
        put_text(
            buf,
            content.x,
            yy,
            content.width,
            &format!("{} {usage} / {max_txt} · {} {} {}", tr(lang, "已用", "used"), tr(lang, "保留", "keep"), o.cache_max_age_days, tr(lang, "天", "days")),
            pal.fg(TokenId::TextSecondary),
        );
        yy += 1;
        let ratio = if max_mb > 0 { (o.cache_usage_bytes as f32 / (max_mb as f32 * 1024.0 * 1024.0)).clamp(0.0, 1.0) } else { 0.0 };
        let bar_w = content.width.min(30).max(8);
        if yy < cy + cache_h {
            let filled = (ratio * bar_w as f32).round() as u16;
            let bar: String = (0..bar_w).map(|i| if i < filled { '━' } else { '─' }).collect();
            put_text(buf, content.x, yy, bar_w, &bar, pal.fg(TokenId::ProgressPlayed));
            yy += 1;
        }
        if yy < cy + cache_h {
            put_text(buf, content.x, yy, content.width, &format!("{}: {}", tr(lang, "缓存", "Cache"), display_dir(&o.cache_directory, &model.cfg.providers.netease.cache.directory, "~/Music/ymp/cache")), pal.fg(TokenId::TextMuted));
            yy += 1;
        }
        let show_dl = if content.height >= 18 { 2 } else { 1 };
        if yy < cy + cache_h && show_dl >= 1 {
            put_text(buf, content.x, yy, content.width, &format!("{}: {}", tr(lang, "下载", "Downloads"), display_dir(&o.download_directory, &model.cfg.providers.netease.download.directory, "~/Music/ymp/downloads")), pal.fg(TokenId::TextMuted));
            yy += 1;
        }
        if show_dl >= 2 && yy < cy + cache_h {
            put_text(buf, content.x, yy, content.width, tr(lang, "下载不自动加入曲库 · 可在设置中开启", "Downloads are not added to the library · toggle in Settings"), pal.fg(TokenId::TextMuted));
        }
    }
}

fn display_dir(live: &str, cfg: &str, default: &str) -> String {
    if !live.is_empty() {
        live.to_string()
    } else if !cfg.is_empty() {
        cfg.to_string()
    } else {
        default.to_string()
    }
}

fn draw_menu(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, rect: Rect, sel: usize, _scroll: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let title = tr(lang, "菜单", "Menu");
    let right = layer_badge(model);
    let hint = tr(lang, "j/k 选择 · Enter 打开 · Esc 收起", "j/k select · Enter open · Esc close");
    draw_frame(buf, model, rect, title, &right, hint);
    let content = content_rect(rect);
    let _ = ctx;
    if content.height < 1 {
        return;
    }
    let total = MenuAction::ALL.len();
    let visible = content.height as usize;
    let offset = if sel >= visible { sel + 1 - visible } else { 0 };
    for row in 0..visible {
        let index = offset + row;
        let Some(action) = MenuAction::ALL.get(index).copied() else {
            break;
        };
        let y = content.y + row as u16;
        let is_sel = index == sel;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
        };
        fill(buf, Rect::new(content.x, y, content.width, 1), base);
        put_text(buf, content.x, y, 2, if is_sel { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
        let key = action.key_hint(model);
        let kw = text::width(key) as u16;
        put_text(buf, content.x + content.width.saturating_sub(kw), y, kw, key, pal.fg(TokenId::TextMuted));
        put_text(buf, content.x + 2, y, content.width.saturating_sub(2 + kw + 1), action.label(lang), bold(base));
    }
    let _ = total;
}

/// Visible window of a scrolling sheet list: returns `(first, visible)` so
/// the selected row (`sel`, zero-based) always stays inside `height` rows.
fn sheet_window(total: usize, height: usize, sel: usize) -> (usize, usize) {
    if total == 0 || height == 0 {
        return (0, 0);
    }
    let visible = height.min(total);
    let sel = sel.min(total - 1);
    let first = if sel >= visible { sel + 1 - visible } else { 0 };
    let first = first.min(total - visible);
    (first, visible)
}

/// Item index under row `y` in the lyric options sheet, using the same
/// scroll window as `draw_lyrics_options` so clicks land on the visible row
/// even after the 7-row list scrolls on small terminals.
pub(crate) fn lyrics_option_row_at(model: &Model, layout: &Layout, y: u16, sel: usize) -> Option<usize> {
    let rect = sheet_rect(model, layout);
    let content = content_rect(rect);
    if y < content.y || y >= content.y + content.height {
        return None;
    }
    let items = settings::lyrics_sheet_items(model);
    let total = items.len().max(settings::LYRICS_SHEET_ROWS);
    let height = content.height as usize;
    // Same note-row reservation as draw_lyrics_options.
    let show_note = height >= total + 2;
    let list_height = if show_note { height - 2 } else { height };
    let (first, visible) = sheet_window(items.len(), list_height, sel.min(total.saturating_sub(1)));
    let row = (y - content.y) as usize;
    if row >= visible {
        return None;
    }
    Some(first + row)
}

fn draw_lyrics_options(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, rect: Rect, sel: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let title = tr(lang, "歌词选项", "Lyric options");
    let right = layer_badge(model);
    let hint = tr(lang, "j/k 选择 · h/l 或 Enter 切换 · Esc 收起", "j/k select · h/l or Enter toggle · Esc close");
    draw_frame(buf, model, rect, &title, &right, hint);
    let content = content_rect(rect);
    let _ = ctx;
    if content.width == 0 || content.height == 0 {
        return;
    }
    let items = settings::lyrics_sheet_items(model);
    let total = items.len().max(settings::LYRICS_SHEET_ROWS);
    let height = content.height as usize;
    // Reserve a gap + note row at the bottom only when every option still fits
    // above it; small sheets (e.g. XS 46×12) scroll instead and skip the note.
    let show_note = height >= total + 2;
    let list_height = if show_note { height - 2 } else { height };
    let (first, visible) = sheet_window(items.len(), list_height, sel.min(total - 1));
    for row in 0..visible {
        let index = first + row;
        let Some((label, value)) = items.get(index) else {
            break;
        };
        let y = content.y + row as u16;
        if y >= content.y + content.height {
            break;
        }
        let is_sel = index == sel;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
        };
        fill(buf, Rect::new(content.x, y, content.width, 1), base);
        put_text(buf, content.x, y, 2, if is_sel { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
        put_text(buf, content.x + 2, y, content.width.saturating_sub(2), label, bold(base));
        let vw = text::width(value).min((content.width / 2) as usize) as u16;
        put_text(buf, content.x + content.width - vw, y, vw, value, pal.fg(TokenId::AccentSecondary));
    }
    if show_note {
        let y = content.y + visible as u16 + 1;
        if y < content.y + content.height {
            let note = tr(lang, "改动即时生效并写回配置", "Changes apply at once and are saved");
            put_text(buf, content.x, y, content.width, note, pal.fg(TokenId::TextMuted));
        }
    }
}

fn draw_spectrum_options(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, rect: Rect, sel: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let title = tr(lang, "频谱选项", "Spectrum options");
    let right = layer_badge(model);
    let hint = tr(lang, "j/k 选择 · h/l/Enter 切换 · z 样式 · Esc 收起", "j/k select · h/l/Enter change · z style · Esc close");
    draw_frame(buf, model, rect, &title, &right, hint);
    let content = content_rect(rect);
    if content.height < 2 {
        return;
    }
    let items = settings::spectrum_sheet_items(model);
    // Reserve bottom rows for the live preview.
    let preview_h = content.height.min(6).max(2).min(content.height.saturating_sub(4).max(0));
    let list_budget = content.height.saturating_sub(preview_h + 1);
    let mut y = content.y;
    let mut first = 0usize;
    if sel >= list_budget as usize && list_budget > 0 {
        first = sel + 1 - list_budget as usize;
    }
    for (i, (label, value)) in items.iter().enumerate().skip(first) {
        if y >= content.y + list_budget {
            break;
        }
        let is_sel = i == sel;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            pal.pair(TokenId::TextPrimary, TokenId::BgElevated)
        };
        fill(buf, Rect::new(content.x, y, content.width, 1), base);
        put_text(buf, content.x, y, 2, if is_sel { "▸ " } else { "  " }, bold(pal.fg(TokenId::AccentPrimary)));
        put_text(buf, content.x + 2, y, content.width.saturating_sub(2), label, bold(base));
        let vw = text::width(value).min((content.width / 2) as usize) as u16;
        put_text(buf, content.x + content.width - vw, y, vw, value, pal.fg(TokenId::AccentSecondary));
        y += 1;
    }
    if preview_h >= 2 {
        let py = content.y + content.height - preview_h;
        if model.show_spectrum {
            let opts = super::stage::spectrum_opts(model, if model.anim.enabled { model.visual_phase } else { 0.0 });
            let area = Rect::new(content.x, py, content.width, preview_h);
            super::super::spectrum::draw_spectrum(buf, area, &model.spectrum.bands, &model.spectrum.peaks, &opts);
        } else {
            put_text(buf, content.x, py + preview_h / 2, content.width, tr(lang, "频谱已关闭", "Spectrum is off"), pal.fg(TokenId::TextMuted));
        }
    }
    let _ = ctx;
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

    #[test]
    fn sheet_window_keeps_the_selection_visible_when_the_list_scrolls() {
        // All rows fit: no offset for any selection.
        for sel in 0..7 {
            assert_eq!(sheet_window(7, 7, sel), (0, 7));
            assert_eq!(sheet_window(7, 12, sel).0, 0);
        }
        // Height 0 / empty list: nothing visible, no panic.
        assert_eq!(sheet_window(7, 0, 3), (0, 0));
        assert_eq!(sheet_window(0, 5, 0), (0, 0));
        // Small sheet (height 4): selection is always inside the window.
        for sel in 0..7 {
            let (first, visible) = sheet_window(7, 4, sel);
            assert_eq!(visible, 4);
            assert!(sel >= first && sel < first + visible, "sel {sel} window {first}..{}", first + visible);
            assert!(first + visible <= 7, "window overflows list: {first}+{visible}");
            assert_eq!(first, if sel >= 4 { sel + 1 - 4 } else { 0 });
        }
        // Height 2 (XS stage base): last row stays reachable and pinned last.
        assert_eq!(sheet_window(7, 2, 0), (0, 2));
        assert_eq!(sheet_window(7, 2, 4), (3, 2));
        assert_eq!(sheet_window(7, 2, 5), (4, 2));
        assert_eq!(sheet_window(7, 2, 6), (5, 2));
        // Out-of-range selection is clamped instead of panicking.
        let (first, visible) = sheet_window(7, 3, 99);
        assert_eq!((first, visible), (4, 3));
    }

    #[test]
    fn sheet_scrim_matches_modal_for_backdrop_state() {
        let mut model = test_model(Lang::Cn);
        model.background_image_active = false;
        let opaque = sheet_scrim(&model);
        assert_eq!(opaque.bg, model.palette.color(TokenId::BgScrim));
        assert!(opaque.add_modifier.contains(Modifier::DIM));

        model.background_image_active = true;
        let transparent = sheet_scrim(&model);
        assert_eq!(transparent.bg, None);
        assert!(transparent.add_modifier.contains(Modifier::DIM));
    }

    fn draw_queue_sheet(background_image_active: bool, cols: u16, rows: u16) -> (Buffer, Rect, Model) {
        let mut model = test_model(Lang::Cn);
        model.background_image_active = background_image_active;
        let layout = layout_for(cols, rows);
        let rect = sheet_rect(&model, &layout);
        let cover = crate::tui::cover::CoverEngine::new(
            crate::graphics::Protocol::Off,
            16,
            32,
            &model.cfg.graphics,
            &crate::term::Caps::default(),
        );
        let now = Instant::now();
        let ctx = super::super::DrawCtx { layout: &layout, cover: &cover, now };
        let mut buf = Buffer::empty(Rect::new(0, 0, cols, rows));
        for y in 0..rows {
            for x in 0..cols {
                buf[(x, y)].set_symbol(".");
            }
        }
        buf[(0, rect.y)].set_symbol("A");
        buf[(rect.x.saturating_sub(1), rect.y + 1)].set_symbol("B");
        draw_sheet(&mut buf, &model, &ctx, &Overlay::Queue);
        (buf, rect, model)
    }

    fn assert_sheet_frame(buf: &Buffer, rect: Rect, model: &Model) {
        let panel_bg = model.palette.color(TokenId::BgElevated).expect("elevated bg");
        let inner = (rect.x + rect.width - 2, rect.y + 3);
        assert_eq!(buf[inner].symbol(), " ", "empty queue top content row is blank at {inner:?}");
        assert_eq!(buf[inner].bg, panel_bg, "sheet interior must stay solid BgElevated");
        assert!(!buf[inner].modifier.contains(Modifier::DIM), "sheet interior must not be dimmed");
        // Sheet frame as drawn by draw_frame: rounded top corners, top rule,
        // header divider and footer divider (no side/bottom glyphs by design).
        assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭");
        assert_eq!(buf[(rect.x + rect.width - 1, rect.y)].symbol(), "╮");
        for x in (rect.x + 1)..(rect.x + rect.width - 1) {
            assert_eq!(buf[(x, rect.y)].symbol(), "─", "top border at x={x}");
            assert_eq!(buf[(x, rect.y + 2)].symbol(), "─", "header divider at x={x}");
            assert_eq!(buf[(x, rect.y + rect.height - 2)].symbol(), "─", "footer divider at x={x}");
        }
        // No cell inside the sheet columns may inherit the left-room scrim
        // (neither its BgScrim tint nor its DIM modifier).
        let scrim_bg = model.palette.color(TokenId::BgScrim).expect("scrim colour");
        for y in rect.y..(rect.y + rect.height) {
            for x in rect.x..(rect.x + rect.width) {
                assert_ne!(buf[(x, y)].bg, scrim_bg, "sheet cell ({x},{y}) must not use BgScrim");
                assert!(
                    !buf[(x, y)].modifier.contains(Modifier::DIM),
                    "sheet cell ({x},{y}) must not be dimmed"
                );
            }
        }
    }

    #[test]
    fn queue_sheet_scrim_tints_left_room_with_bg_scrim() {
        let (cols, rows) = (100u16, 30u16);
        let (buf, rect, model) = draw_queue_sheet(false, cols, rows);
        assert!(rect.x >= 4 && rect.width >= 8 && rect.height >= 5, "sheet geometry: {rect:?}");
        let scrim_bg = model.palette.color(TokenId::BgScrim).expect("scrim colour");
        for (x, y, sym) in [(0u16, rect.y, "A"), (rect.x - 1, rect.y + 1, "B")] {
            assert_eq!(buf[(x, y)].symbol(), sym, "left underlay glyph must survive at ({x},{y})");
            assert_eq!(buf[(x, y)].bg, scrim_bg, "left underlay must be tinted with BgScrim at ({x},{y})");
            assert!(buf[(x, y)].modifier.contains(Modifier::DIM), "left underlay must be dimmed at ({x},{y})");
        }
        for y in rect.y..(rect.y + rect.height) {
            for x in 0..rect.x {
                assert_eq!(buf[(x, y)].bg, scrim_bg, "left room cell ({x},{y}) must use BgScrim");
                assert!(buf[(x, y)].modifier.contains(Modifier::DIM), "left room cell ({x},{y}) not dimmed");
            }
        }
        assert_sheet_frame(&buf, rect, &model);
    }

    #[test]
    fn queue_sheet_scrim_keeps_kitty_backdrop_cells_transparent() {
        let (cols, rows) = (100u16, 30u16);
        let (buf, rect, model) = draw_queue_sheet(true, cols, rows);
        assert!(rect.x >= 4 && rect.width >= 8 && rect.height >= 5, "sheet geometry: {rect:?}");
        for (x, y, sym) in [(0u16, rect.y, "A"), (rect.x - 1, rect.y + 1, "B")] {
            assert_eq!(buf[(x, y)].symbol(), sym, "left underlay glyph must survive at ({x},{y})");
            assert_eq!(buf[(x, y)].bg, Color::Reset, "Kitty backdrop cell must stay transparent at ({x},{y})");
            assert!(buf[(x, y)].modifier.contains(Modifier::DIM), "left underlay must still dim at ({x},{y})");
        }
        for y in rect.y..(rect.y + rect.height) {
            for x in 0..rect.x {
                assert_eq!(buf[(x, y)].bg, Color::Reset, "Kitty backdrop cell ({x},{y}) must not paint BgScrim");
                assert!(buf[(x, y)].modifier.contains(Modifier::DIM), "left room cell ({x},{y}) not dimmed");
            }
        }
        assert_sheet_frame(&buf, rect, &model);
    }
}
