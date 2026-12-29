//! Stage full-window page (design §3.5, v0.0.3 stage update): left column
//! with cover + same-width spectrum and the info / player block; the right
//! column shows lyrics only (lyrics / visualisation tabs were removed).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::{bold, fill, put_center, put_right, put_text, reset_cells, text};
use super::super::layout::{Layout, SizeClass, StageGeom};
use super::super::model::{LyricMode, Model};
use super::super::spectrum::{draw_spectrum, SpectrumDrawOpts, SpectrumKind};
use super::super::strings::{mode_label, tr};
use super::super::text as tw;
use crate::daemon::OnlineQuality;
use crate::i18n::Lang;
use crate::theme::TokenId;

/// Pointer targets drawn by the stage page's info block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageHit {
    Volume,
    Favorite,
    Quality,
}

/// Minimum / maximum widths of the stage volume widget (inside its info row).
const VOLUME_WIDGET_MAX: u16 = 22;
const XS_VOLUME_WIDGET_W: u16 = 10;

/// Row indices of the 5-line compact info block used on XS (rows 1..=5 at
/// 46×12: title+favorite, artist·album, meta+quality, progress+time,
/// controls+mode+volume).
const XS_ROW_TITLE: u16 = 0;
const XS_ROW_ARTIST: u16 = 1;
const XS_ROW_META: u16 = 2;
const XS_ROW_PROGRESS: u16 = 3;
const XS_ROW_CONTROLS: u16 = 4;

pub fn spectrum_opts(model: &Model, phase: f32) -> SpectrumDrawOpts {
    let pal = &model.palette;
    let cfg = &model.cfg.graphics;
    let colors = [
        pal.color(TokenId::SpectrumLow).unwrap_or(Color::Green),
        pal.color(TokenId::SpectrumMid).unwrap_or(Color::Cyan),
        pal.color(TokenId::SpectrumHigh).unwrap_or(Color::Yellow),
        pal.color(TokenId::SpectrumPeak).unwrap_or(Color::White),
    ];
    SpectrumDrawOpts {
        kind: SpectrumKind::from_name(cfg.spectrum_style.as_str()),
        peaks: cfg.spectrum_peaks,
        mirror: cfg.spectrum_mirror,
        colors,
        phase,
    }
}

fn phase_for(model: &Model) -> f32 {
    if model.anim.enabled && model.is_playing() {
        model.visual_phase
    } else {
        0.0
    }
}

/// Clickable / draggable rects on the stage page, in the same coordinates as
/// the drawn widgets. `Volume` is the widget rect passed to
/// `footer::draw_volume_widget` (map the pointer with
/// `footer::volume_bar_rect(rect)` + `volume_at_x`); `Favorite` and
/// `Quality` are the chip rects (icon + label).
pub fn hits(model: &Model, layout: &Layout) -> Vec<(Rect, StageHit)> {
    let Some(g) = layout.stage else {
        return Vec::new();
    };
    let info = g.info;
    let mut out = Vec::new();
    if info.width == 0 || info.height == 0 {
        return out;
    }
    if layout.size == SizeClass::Xs {
        if let Some(row) = info_row_rect(info, XS_ROW_TITLE) {
            let lay = xs_title_layout(model, row);
            if lay.favorite.width > 0 {
                out.push((lay.favorite, StageHit::Favorite));
            }
        }
        if let Some(row) = info_row_rect(info, XS_ROW_META) {
            let lay = xs_meta_layout(model, row);
            if let Some(q) = lay.quality {
                if q.width > 0 {
                    out.push((q, StageHit::Quality));
                }
            }
        }
        if let Some(row) = info_row_rect(info, XS_ROW_CONTROLS) {
            let vol = xs_volume_rect(row);
            if vol.width > 0 {
                out.push((vol, StageHit::Volume));
            }
        }
        return out;
    }
    let map = info_row_map(info);
    if let Some(row) = info_row_rect(info, map.volume) {
        let (_, widget) = volume_row_parts(row);
        if widget.width > 0 {
            out.push((widget, StageHit::Volume));
        }
    }
    if let Some(row) = info_row_rect(info, map.chips) {
        let chips = chips_layout(model, row);
        if chips.favorite.width > 0 {
            out.push((chips.favorite, StageHit::Favorite));
        }
        if let Some(q) = chips.quality {
            if q.width > 0 {
                out.push((q, StageHit::Quality));
            }
        }
    }
    out
}

pub fn draw(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let cols = layout.cols;
    if model.background_image_active {
        fill(buf, layout.full, Style::default());
    } else {
        fill(buf, layout.full, pal.pair(TokenId::TextPrimary, TokenId::BgBase));
    }

    // Row 0: playing bar with layer badge.
    let layer = if layout.size == SizeClass::Xs {
        format!("{} {}/{}", tr(lang, "层", "Layer"), model.layer_number(), model.layer_total())
    } else {
        format!("{} {}/{} · {}", tr(lang, "层", "Layer"), model.layer_number(), model.layer_total(), tr(lang, "Esc 收起", "Esc to close"))
    };
    super::playing_bar(buf, model, ctx, cols, &layer);

    let Some(g) = layout.stage else {
        return;
    };

    // Row 1: breadcrumb (skipped on XS where the layout starts at row 1).
    if layout.size != SizeClass::Xs {
        let crumb = format!("1 {} › {} {}", tr(lang, "首页", "Home"), model.layer_number(), tr(lang, "舞台", "Stage"));
        put_text(buf, 1, 1, cols.saturating_sub(2), &crumb, pal.fg(TokenId::TextMuted));
        let right = format!("Esc {} · q {} · {} {}/{}", tr(lang, "收起", "close"), tr(lang, "后台播放", "background"), tr(lang, "层", "Layer"), model.layer_number(), model.layer_total());
        let rw = text::width(&right).min(cols as usize / 2) as u16;
        put_right(buf, cols.saturating_sub(1), 1, rw, &right, pal.fg(TokenId::TextMuted));
    }

    // ---- left media: cover → spectrum ------------------------------------
    if let Some(cover) = g.cover {
        let shows = model.show_cover && model.stage_cover && model.cfg.graphics.cover;
        if shows {
            if super::image_visible(ctx.cover) {
                // Real Kitty / iTerm2 image: leave the rect empty (hole).
                reset_cells(buf, cover);
            } else {
                let seed = track_seed(model);
                placeholder_cover(buf, cover, model, seed);
            }
        }
    }
    if let Some(spec) = g.spectrum {
        if model.show_spectrum {
            let opts = spectrum_opts(model, phase_for(model));
            draw_spectrum(buf, spec, &model.spectrum.bands, &model.spectrum.peaks, &opts);
        }
    }

    // ---- left info block (non-XS) / top-right compact block (XS) ---------
    if layout.size == SizeClass::Xs {
        draw_xs_info(buf, model, &g);
    } else {
        draw_info(buf, model, &g);
    }

    // ---- right column: lyrics only, from the first free row to hints_y ----
    let lyrics_h = g.hints_y.saturating_sub(g.right_y);
    if lyrics_h > 0 && g.right.width > 0 {
        let area = Rect::new(g.right.x, g.right_y, g.right.width, lyrics_h);
        draw_lyrics(buf, model, layout.size, area);
    }

    // ---- bottom hint line ------------------------------------------------
    draw_hints(buf, model, layout, g.hints_y);
}

// ---- info block geometry (shared by draw + hits) ---------------------------

fn info_row_rect(info: Rect, row: u16) -> Option<Rect> {
    if row >= info.height || info.width == 0 {
        return None;
    }
    Some(Rect::new(info.x, info.y + row, info.width, 1))
}

/// Row indices of the left info block: 8 rows on L/M/S and on roomy C, the
/// compact 6 rows on tight C (source + next dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InfoRowMap {
    title: u16,
    artist: u16,
    source: Option<u16>,
    progress: u16,
    controls: u16,
    volume: u16,
    chips: u16,
    next: Option<u16>,
}

fn info_row_map(info: Rect) -> InfoRowMap {
    if info.height >= 8 {
        InfoRowMap {
            title: 0,
            artist: 1,
            source: Some(2),
            progress: 3,
            controls: 4,
            volume: 5,
            chips: 6,
            next: Some(7),
        }
    } else {
        InfoRowMap {
            title: 0,
            artist: 1,
            source: None,
            progress: 2,
            controls: 3,
            volume: 4,
            chips: 5,
            next: None,
        }
    }
}

/// Split a volume row into the fixed 4-column `音量` / `Vol` label field and
/// the widget rect (4-col readout + 1 gap + slider bar). The widget fills the
/// row minus the label field and one gap, capped at `VOLUME_WIDGET_MAX`.
fn volume_row_parts(row: Rect) -> (Rect, Rect) {
    let label_w = 4u16.min(row.width);
    let widget_x = row.x.saturating_add(label_w).saturating_add(1);
    let remaining = row.x.saturating_add(row.width).saturating_sub(widget_x);
    let widget_w = if row.width > label_w + 1 {
        remaining.min(VOLUME_WIDGET_MAX)
    } else {
        0
    };
    (
        Rect::new(row.x, row.y, label_w, 1),
        Rect::new(widget_x, row.y, widget_w, 1),
    )
}

fn volume_value(model: &Model) -> (u8, bool) {
    let volume = model.drag_volume.unwrap_or_else(|| {
        model
            .status
            .as_ref()
            .map(|s| s.volume)
            .unwrap_or(model.cfg.playback.volume)
    });
    let muted = model.drag_volume.is_none()
        && model.status.as_ref().map(|s| s.muted).unwrap_or(false);
    (volume, muted)
}

fn draw_volume_widget_row(buf: &mut Buffer, model: &Model, rect: Rect) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let (volume, muted) = volume_value(model);
    let label = if muted {
        tr(model.lang, "静音", "MUTE").to_string()
    } else {
        format!("{volume}%")
    };
    super::footer::draw_volume_widget(buf, model, rect, volume, &label);
}

fn draw_volume_row(buf: &mut Buffer, model: &Model, row: Rect) {
    if row.width == 0 {
        return;
    }
    let (label_rect, widget) = volume_row_parts(row);
    if label_rect.width > 0 {
        let label = tr(model.lang, "音量", "Vol");
        put_text(buf, label_rect.x, label_rect.y, label_rect.width, label, model.palette.fg(TokenId::TextMuted));
    }
    draw_volume_widget_row(buf, model, widget);
}

fn xs_volume_rect(row: Rect) -> Rect {
    let w = XS_VOLUME_WIDGET_W.min(row.width);
    Rect::new(row.x + row.width.saturating_sub(w), row.y, w, 1)
}

struct ProgressLayout {
    bar: Option<Rect>,
    time: String,
    time_x: u16,
}

fn progress_time_text(model: &Model, dur: u64, compact: bool) -> String {
    let pos = super::fmt_time_config(model.position_ms(), model.cfg.ui.time_format);
    let total = super::fmt_time_config(dur, model.cfg.ui.time_format);
    if compact {
        format!("{pos}/{total}")
    } else {
        format!("{pos} / {total}")
    }
}

/// Lay out the progress bar + time pair as one centred group inside `row`.
/// The bar gets `bar_pref` columns (clamped 10..=24) when the time text and a
/// bar of at least 4 columns still fit; otherwise only the time is shown,
/// centred.
fn progress_layout(row: Rect, time_text: &str, bar_pref: u16) -> ProgressLayout {
    if row.width == 0 {
        return ProgressLayout { bar: None, time: String::new(), time_x: row.x };
    }
    let time = tw::truncate(time_text, row.width as usize);
    let time_w = tw::width(&time) as u16;
    let want_bar = bar_pref.clamp(10, 24);
    let bar_w = if row.width >= time_w.saturating_add(5) {
        want_bar.min(row.width - time_w - 1)
    } else {
        0
    };
    if bar_w < 4 {
        let total = time_w.min(row.width);
        let cut = tw::truncate(&time, total as usize);
        let w = tw::width(&cut) as u16;
        return ProgressLayout {
            bar: None,
            time: cut,
            time_x: row.x + row.width.saturating_sub(w) / 2,
        };
    }
    let total = bar_w + 1 + time_w;
    let x0 = row.x + row.width.saturating_sub(total) / 2;
    ProgressLayout {
        bar: Some(Rect::new(x0, row.y, bar_w, 1)),
        time,
        time_x: x0 + bar_w + 1,
    }
}

fn draw_progress_row(buf: &mut Buffer, model: &Model, row: Rect, dur: u64, bar_pref: u16, compact: bool) {
    if row.width == 0 || row.height == 0 {
        return;
    }
    let time = progress_time_text(model, dur, compact);
    let lay = progress_layout(row, &time, bar_pref);
    if let Some(bar) = lay.bar {
        super::footer::draw_progress(buf, model, bar, model.position_ms(), model.duration_ms());
    }
    let w = tw::width(&lay.time) as u16;
    if w > 0 {
        put_text(buf, lay.time_x, row.y, w.min(row.width), &lay.time, model.palette.fg(TokenId::TextMuted));
    }
}

fn controls_text(model: &Model) -> (String, &'static str) {
    let playing = model.is_playing();
    let ctrl = format!("⏮  {}  ⏭", if playing { "⏸" } else { "▶" });
    let (order, repeat) = model
        .status
        .as_ref()
        .map(|s| (s.order, s.repeat))
        .unwrap_or((crate::core::PlaybackOrder::Seq, crate::core::Repeat::Off));
    (ctrl, mode_label(model.lang, order, repeat))
}

/// Centred `⏮  ⏸/▶  ⏭` + mode label; the mode label is dropped first when the
/// row is too narrow, keeping the transport buttons visible.
fn draw_controls_centered(buf: &mut Buffer, model: &Model, row: Rect) {
    let pal = &model.palette;
    if row.width == 0 {
        return;
    }
    let (ctrl, mode) = controls_text(model);
    let ctrl_w = tw::width(&ctrl) as u16;
    let mode_w = tw::width(mode) as u16;
    let gap = if ctrl_w.saturating_add(2).saturating_add(mode_w) <= row.width { 2 } else { 1 };
    let total = ctrl_w.saturating_add(gap).saturating_add(mode_w);
    if total <= row.width {
        let x0 = row.x + (row.width - total) / 2;
        put_text(buf, x0, row.y, ctrl_w, &ctrl, bold(pal.fg(TokenId::TextPrimary)));
        put_text(buf, x0 + ctrl_w + gap, row.y, mode_w, mode, pal.fg(TokenId::AccentSecondary));
    } else if ctrl_w <= row.width {
        let x0 = row.x + (row.width - ctrl_w) / 2;
        put_text(buf, x0, row.y, ctrl_w, &ctrl, bold(pal.fg(TokenId::TextPrimary)));
    } else {
        let cut = tw::truncate(&ctrl, row.width as usize);
        let cw = tw::width(&cut) as u16;
        put_text(buf, row.x + row.width.saturating_sub(cw) / 2, row.y, row.width, &cut, bold(pal.fg(TokenId::TextPrimary)));
    }
}

/// Left-aligned controls + mode (XS row: the volume widget shares the row on
/// the right).
fn draw_controls_left(buf: &mut Buffer, model: &Model, row: Rect) {
    let pal = &model.palette;
    if row.width == 0 {
        return;
    }
    let (ctrl, mode) = controls_text(model);
    let ctrl_w = tw::width(&ctrl) as u16;
    let mode_w = tw::width(mode) as u16;
    let gap = if ctrl_w.saturating_add(2).saturating_add(mode_w) <= row.width { 2 } else { 1 };
    let used = put_text(buf, row.x, row.y, row.width, &ctrl, bold(pal.fg(TokenId::TextPrimary)));
    if used == 0 {
        return;
    }
    if used.saturating_add(gap).saturating_add(mode_w) <= row.width {
        put_text(buf, row.x + used + gap, row.y, mode_w, mode, pal.fg(TokenId::AccentSecondary));
    }
}

// ---- favorite / quality chips ---------------------------------------------

/// Bilingual short label for one online quality tier (unknown tiers fall back
/// to `OnlineQuality::as_str` at the call site).
fn quality_label(lang: Lang, quality: OnlineQuality) -> &'static str {
    match (quality, lang) {
        (OnlineQuality::Standard, Lang::Cn) => "标准",
        (OnlineQuality::Standard, Lang::En) => "Standard",
        (OnlineQuality::Higher, Lang::Cn) => "较高",
        (OnlineQuality::Higher, Lang::En) => "Higher",
        (OnlineQuality::Exhigh, Lang::Cn) => "极高",
        (OnlineQuality::Exhigh, Lang::En) => "Ex-high",
        (OnlineQuality::Lossless, Lang::Cn) => "无损",
        (OnlineQuality::Lossless, Lang::En) => "Lossless",
        (OnlineQuality::Hires, Lang::Cn) => "高解析",
        (OnlineQuality::Hires, Lang::En) => "Hi-Res",
        (OnlineQuality::Jyeffect, Lang::Cn) => "沉浸声",
        (OnlineQuality::Jyeffect, Lang::En) => "Immersive",
        (OnlineQuality::Vivid, Lang::Cn) => "超清母带",
        (OnlineQuality::Vivid, Lang::En) => "Vivid",
        (OnlineQuality::Sky, Lang::Cn) => "天空声",
        (OnlineQuality::Sky, Lang::En) => "Sky",
        (OnlineQuality::Dolby, Lang::Cn) => "杜比全景声",
        (OnlineQuality::Dolby, Lang::En) => "Dolby",
        (OnlineQuality::Jymaster, Lang::Cn) => "母带",
        (OnlineQuality::Jymaster, Lang::En) => "Master",
    }
}

/// Quality chip text: `音质 {label}` / `Quality {label}`. The current tier is
/// resolved inside `online.quality_options(...)` (the same list the click
/// handler cycles); unparsable config values fall back to their raw string.
fn quality_chip_text(model: &Model) -> String {
    let lang = model.lang;
    let cfg_quality = model.cfg.providers.netease.quality;
    let parsed = OnlineQuality::parse_from_str(cfg_quality.as_str());
    let label = match parsed {
        Some(current) => {
            let options = model.online.quality_options(cfg_quality);
            let shown = options
                .iter()
                .copied()
                .find(|q| *q == current)
                .unwrap_or(current);
            quality_label(lang, shown).to_string()
        }
        None => cfg_quality.as_str().to_string(),
    };
    match lang {
        Lang::Cn => format!("音质 {label}"),
        Lang::En => format!("Quality {label}"),
    }
}

/// Favorite chip text: `♥ 已收藏` / `♡ 收藏` (English `♥ Liked` / `♡ Like`).
/// A pending toggle keeps the optimistic desired state and appends `…`.
fn favorite_chip_text(model: &Model) -> String {
    let lang = model.lang;
    let remote = model.online.current_remote;
    let liked = remote.map(|id| model.online.song_liked(id)).unwrap_or(false);
    let pending = remote
        .map(|id| model.online.song_like_pending(id))
        .unwrap_or(false);
    let base = match (liked, lang) {
        (true, Lang::Cn) => "♥ 已收藏",
        (false, Lang::Cn) => "♡ 收藏",
        (true, Lang::En) => "♥ Liked",
        (false, Lang::En) => "♡ Like",
    };
    if pending {
        format!("{base}…")
    } else {
        base.to_string()
    }
}

fn favorite_style(model: &Model) -> Style {
    let pal = &model.palette;
    match model.online.current_remote {
        Some(id) if model.online.logged_in() => {
            if model.online.song_liked(id) {
                pal.fg(TokenId::AccentPrimary)
            } else {
                pal.fg(TokenId::TextSecondary)
            }
        }
        _ => pal.fg(TokenId::TextMuted),
    }
}

fn quality_style(model: &Model) -> Style {
    model.palette.fg(TokenId::AccentSecondary)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChipLayout {
    favorite_text: String,
    favorite: Rect,
    quality_text: Option<String>,
    quality: Option<Rect>,
}

/// Lay out the favorite + quality chips on one info row: centred as a pair
/// with a 2-column gap when both fit; otherwise the favorite keeps its full
/// width and the quality chip takes the remaining columns (truncated with an
/// ellipsis) or is omitted when fewer than 4 columns remain.
fn chips_layout(model: &Model, row: Rect) -> ChipLayout {
    let fav_full = favorite_chip_text(model);
    let quality_full = quality_chip_text(model);
    if row.width == 0 {
        return ChipLayout {
            favorite_text: String::new(),
            favorite: Rect::default(),
            quality_text: None,
            quality: None,
        };
    }
    let fav_w = tw::width(&fav_full) as u16;
    let q_w = tw::width(&quality_full) as u16;
    let gap = if fav_w.saturating_add(2).saturating_add(q_w) <= row.width { 2 } else { 1 };
    if fav_w.saturating_add(gap).saturating_add(q_w) <= row.width {
        let total = fav_w + gap + q_w;
        let x0 = row.x + (row.width - total) / 2;
        return ChipLayout {
            favorite_text: fav_full,
            favorite: Rect::new(x0, row.y, fav_w, 1),
            quality_text: Some(quality_full),
            quality: Some(Rect::new(x0 + fav_w + gap, row.y, q_w, 1)),
        };
    }
    if fav_w >= row.width {
        let text = tw::truncate(&fav_full, row.width as usize);
        let w = tw::width(&text) as u16;
        return ChipLayout {
            favorite_text: text,
            favorite: Rect::new(row.x, row.y, w, 1),
            quality_text: None,
            quality: None,
        };
    }
    let avail = row.width.saturating_sub(fav_w.saturating_add(gap));
    if avail >= 4 {
        let q_text = tw::truncate(&quality_full, avail as usize);
        let q_w2 = tw::width(&q_text) as u16;
        let total = fav_w + gap + q_w2;
        let x0 = row.x + row.width.saturating_sub(total) / 2;
        return ChipLayout {
            favorite_text: fav_full,
            favorite: Rect::new(x0, row.y, fav_w, 1),
            quality_text: Some(q_text),
            quality: Some(Rect::new(x0 + fav_w + gap, row.y, q_w2, 1)),
        };
    }
    ChipLayout {
        favorite_text: fav_full,
        favorite: Rect::new(row.x + row.width.saturating_sub(fav_w) / 2, row.y, fav_w, 1),
        quality_text: None,
        quality: None,
    }
}

fn draw_chips_row(buf: &mut Buffer, model: &Model, row: Rect) {
    if row.width == 0 {
        return;
    }
    let chips = chips_layout(model, row);
    if chips.favorite.width > 0 {
        put_text(
            buf,
            chips.favorite.x,
            chips.favorite.y,
            chips.favorite.width,
            &chips.favorite_text,
            favorite_style(model),
        );
    }
    if let (Some(rect), Some(text)) = (chips.quality, chips.quality_text.as_deref()) {
        put_text(buf, rect.x, rect.y, rect.width, text, quality_style(model));
    }
}

// ---- left info block (non-XS) ---------------------------------------------

fn draw_info(buf: &mut Buffer, model: &Model, g: &StageGeom) {
    let pal = &model.palette;
    let lang = model.lang;
    let info = g.info;
    if info.width == 0 || info.height == 0 {
        return;
    }
    let map = info_row_map(info);
    let track = model.status.as_ref().and_then(|s| s.track.as_ref());
    let (title, artist, album, dur) = match track {
        Some(t) => (t.title.clone(), t.artist.clone(), t.album.clone(), t.duration_ms),
        None => (
            tr(lang, "未在播放", "Nothing playing").to_string(),
            String::new(),
            String::new(),
            0,
        ),
    };
    if let Some(r) = info_row_rect(info, map.title) {
        put_center(buf, r, r.y, &title, bold(pal.fg(TokenId::TextPrimary)));
    }
    if let Some(r) = info_row_rect(info, map.artist) {
        let line = if album.is_empty() {
            artist.clone()
        } else if artist.is_empty() {
            album.clone()
        } else {
            format!("{artist} · {album}")
        };
        if !line.is_empty() {
            put_center(buf, r, r.y, &line, pal.fg(TokenId::TextSecondary));
        }
    }
    if let Some(source_row) = map.source {
        if let Some(r) = info_row_rect(info, source_row) {
            if track.is_some() {
                let q = match model.online.current_remote {
                    Some(id) => super::super::online::remote_stage_info(lang, model, id),
                    None => format!("{} · {}", model.format_badge(), tr(lang, "本地", "Local")),
                };
                put_center(buf, r, r.y, &q, pal.fg(TokenId::TextMuted));
            }
        }
    }
    if let Some(r) = info_row_rect(info, map.progress) {
        draw_progress_row(buf, model, r, dur, g.cover_w, false);
    }
    if let Some(r) = info_row_rect(info, map.controls) {
        draw_controls_centered(buf, model, r);
    }
    if let Some(r) = info_row_rect(info, map.volume) {
        draw_volume_row(buf, model, r);
    }
    if let Some(r) = info_row_rect(info, map.chips) {
        draw_chips_row(buf, model, r);
    }
    if let Some(next_row) = map.next {
        if let Some(r) = info_row_rect(info, next_row) {
            let total = model.queue.queue_len.max(model.queue.items.len());
            let pos = model.queue.queue_pos.map(|p| p + 1).unwrap_or(0);
            if let Some(next) = model.next_queue_track() {
                let line = format!("{}/{} · {} {} — {}", pos, total, tr(lang, "下一首", "Next"), next.title, next.artist);
                put_center(buf, r, r.y, &line, pal.fg(TokenId::TextMuted));
            } else if total > 0 {
                let line = format!("{}/{} · {}", pos, total, tr(lang, "队列末尾", "End of queue"));
                put_center(buf, r, r.y, &line, pal.fg(TokenId::TextMuted));
            }
        }
    }
}

// ---- XS compact info block (right column, rows 1..=5) ----------------------

struct XsTitleLayout {
    favorite_text: String,
    favorite: Rect,
    title_w: u16,
}

/// XS title row: title on the left truncated to leave room for the favorite
/// chip pinned to the row's right edge.
fn xs_title_layout(model: &Model, row: Rect) -> XsTitleLayout {
    let full = favorite_chip_text(model);
    if row.width == 0 {
        return XsTitleLayout {
            favorite_text: String::new(),
            favorite: Rect::default(),
            title_w: 0,
        };
    }
    let text = if tw::width(&full) as u16 > row.width {
        tw::truncate(&full, row.width as usize)
    } else {
        full
    };
    let w = tw::width(&text) as u16;
    if w == 0 {
        return XsTitleLayout {
            favorite_text: text,
            favorite: Rect::default(),
            title_w: row.width,
        };
    }
    let fav_x = row.x + row.width.saturating_sub(w);
    let title_w = fav_x.saturating_sub(row.x).saturating_sub(1);
    XsTitleLayout {
        favorite_text: text,
        favorite: Rect::new(fav_x, row.y, w, 1),
        title_w,
    }
}

struct XsMetaLayout {
    quality_text: String,
    quality: Option<Rect>,
    meta_w: u16,
}

/// XS meta row: source/format text truncated on the left, quality chip pinned
/// to the right edge.
fn xs_meta_layout(model: &Model, row: Rect) -> XsMetaLayout {
    let full = quality_chip_text(model);
    if row.width == 0 {
        return XsMetaLayout {
            quality_text: String::new(),
            quality: None,
            meta_w: 0,
        };
    }
    let text = if tw::width(&full) as u16 > row.width {
        tw::truncate(&full, row.width as usize)
    } else {
        full
    };
    let w = tw::width(&text) as u16;
    if w == 0 {
        return XsMetaLayout {
            quality_text: text,
            quality: None,
            meta_w: row.width,
        };
    }
    if w >= row.width {
        return XsMetaLayout {
            quality_text: text,
            quality: Some(Rect::new(row.x, row.y, row.width, 1)),
            meta_w: 0,
        };
    }
    let quality = Rect::new(row.x + row.width - w, row.y, w, 1);
    let meta_w = quality.x.saturating_sub(row.x).saturating_sub(1);
    XsMetaLayout {
        quality_text: text,
        quality: Some(quality),
        meta_w,
    }
}

fn draw_xs_info(buf: &mut Buffer, model: &Model, g: &StageGeom) {
    let pal = &model.palette;
    let lang = model.lang;
    let info = g.info;
    if info.width < 6 || info.height == 0 {
        return;
    }
    let track = model.status.as_ref().and_then(|s| s.track.as_ref());
    let (title, artist, album, dur) = match track {
        Some(t) => (t.title.clone(), t.artist.clone(), t.album.clone(), t.duration_ms),
        None => (
            tr(lang, "未在播放", "Nothing playing").to_string(),
            String::new(),
            String::new(),
            0,
        ),
    };
    // Row 0: title + favorite chip (right).
    if let Some(r) = info_row_rect(info, XS_ROW_TITLE) {
        let lay = xs_title_layout(model, r);
        if lay.title_w > 0 {
            put_text(buf, r.x, r.y, lay.title_w, &title, bold(pal.fg(TokenId::TextPrimary)));
        }
        if lay.favorite.width > 0 {
            put_text(buf, lay.favorite.x, lay.favorite.y, lay.favorite.width, &lay.favorite_text, favorite_style(model));
        }
    }
    // Row 1: artist · album.
    if let Some(r) = info_row_rect(info, XS_ROW_ARTIST) {
        let line = if album.is_empty() {
            artist.clone()
        } else if artist.is_empty() {
            album.clone()
        } else {
            format!("{artist} · {album}")
        };
        if !line.is_empty() {
            put_text(buf, r.x, r.y, r.width, &line, pal.fg(TokenId::TextSecondary));
        }
    }
    // Row 2: meta (left, truncated) + quality chip (right).
    if let Some(r) = info_row_rect(info, XS_ROW_META) {
        let meta = match model.online.current_remote {
            Some(id) => super::super::online::remote_stage_info(lang, model, id),
            None => format!("{} · {}", model.format_badge(), tr(lang, "本地", "Local")),
        };
        let lay = xs_meta_layout(model, r);
        if lay.meta_w > 0 {
            put_text(buf, r.x, r.y, lay.meta_w, &meta, pal.fg(TokenId::TextMuted));
        }
        if let Some(q) = lay.quality {
            put_text(buf, q.x, q.y, q.width, &lay.quality_text, quality_style(model));
        }
    }
    // Row 3: progress + compact time.
    if let Some(r) = info_row_rect(info, XS_ROW_PROGRESS) {
        draw_progress_row(buf, model, r, dur, 12, true);
    }
    // Row 4: controls + mode (left) and the compact volume widget (right).
    if let Some(r) = info_row_rect(info, XS_ROW_CONTROLS) {
        let vol = xs_volume_rect(r);
        let left_w = vol.x.saturating_sub(r.x).saturating_sub(1);
        if left_w > 0 {
            draw_controls_left(buf, model, Rect::new(r.x, r.y, left_w, 1));
        }
        draw_volume_widget_row(buf, model, vol);
    }
}

// ---- lyrics ----------------------------------------------------------------

/// Horizontal padding inside the right column: L/M 2 columns each side, S/C
/// 1 column; XS keeps the full right pane (the layout already leaves a gap
/// column to the cover block and one column to the terminal edge).
fn lyrics_pad(size: SizeClass) -> u16 {
    match size {
        SizeClass::L | SizeClass::M => 2,
        SizeClass::S | SizeClass::C => 1,
        SizeClass::Xs | SizeClass::TooSmall => 0,
    }
}

/// One visible lyric entry inside the right column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LyricRow {
    /// Index into `lyrics.lines` (or `lyrics.plain` when untimed).
    index: usize,
    /// Currently playing line: drawn bold and coloured.
    current: bool,
    /// Line above the current one (past colour) vs below / no current.
    past: bool,
    /// Line distance from the current line (0 for current or first line).
    distance: usize,
    /// Outermost visible row: muted + DIM fade.
    edge: bool,
    /// Draw the current line's translation directly under it (no gap).
    translation: bool,
    /// Blank rows after this entry (font-size gap, except after the last row).
    gap_after: u16,
}

/// Choose the visible lyric rows for a right column `area_h` rows tall.
///
/// No fixed window: every non-current entry costs `1 + gap` rows (its text
/// row + `gap` blank rows) and the current entry costs `current_rows` (1, or 2
/// with its translation attached). The rows fill the column around the current
/// line as evenly as possible, bounded by the first / last lyric; the caller
/// then centres the whole block vertically. With no current line (before the
/// first timestamp, or untimed lyrics) lines are shown from the top.
fn build_visible_rows(
    total_lines: usize,
    current: Option<usize>,
    current_rows: u16,
    gap: u16,
    area_h: u16,
) -> Vec<LyricRow> {
    if total_lines == 0 || area_h == 0 {
        return Vec::new();
    }
    let h = area_h as usize;
    let gap_u = gap as usize;
    let unit = 1 + gap_u;
    let mut rows = Vec::new();
    match current.filter(|c| *c < total_lines) {
        Some(cur) => {
            let cur_h = current_rows.max(1) as usize;
            let avail = if h > cur_h { (h - cur_h) / unit } else { 0 };
            let max_up = cur;
            let max_down = total_lines - 1 - cur;
            let mut up = (avail / 2).min(max_up);
            let mut down = (avail - up).min(max_down);
            let mut left = avail - up - down;
            if left > 0 {
                let add = left.min(max_up - up);
                up += add;
                left -= add;
            }
            if left > 0 {
                let add = left.min(max_down - down);
                down += add;
            }
            let start = cur - up;
            let end = cur + down;
            for i in start..cur {
                rows.push(LyricRow {
                    index: i,
                    current: false,
                    past: true,
                    distance: cur - i,
                    edge: false,
                    translation: false,
                    gap_after: gap,
                });
            }
            rows.push(LyricRow {
                index: cur,
                current: true,
                past: false,
                distance: 0,
                edge: false,
                translation: current_rows > 1,
                gap_after: if down > 0 { gap } else { 0 },
            });
            for i in (cur + 1)..=end {
                if i >= total_lines {
                    break;
                }
                rows.push(LyricRow {
                    index: i,
                    current: false,
                    past: false,
                    distance: i - cur,
                    edge: false,
                    translation: false,
                    gap_after: if i < end { gap } else { 0 },
                });
            }
        }
        None => {
            let max_lines = ((h + gap_u) / unit).max(1);
            let count = max_lines.min(total_lines);
            for i in 0..count {
                rows.push(LyricRow {
                    index: i,
                    current: false,
                    past: false,
                    distance: i,
                    edge: false,
                    translation: false,
                    gap_after: if i + 1 < count { gap } else { 0 },
                });
            }
        }
    }
    // Outermost visible rows fade out (muted + DIM).
    let len = rows.len();
    if len > 0 {
        rows[0].edge = true;
        if len > 1 {
            rows[len - 1].edge = true;
        }
    }
    rows
}

fn lyric_rows_height(rows: &[LyricRow]) -> u16 {
    rows.iter()
        .map(|r| 1u16 + u16::from(r.translation) + r.gap_after)
        .sum()
}

/// Style of a non-current lyric row. Only the current entry is bold:
/// distance 1 → LyricsPast / LyricsFuture, distance 2 → TextSecondary,
/// distance ≥ 3 or the outermost visible row → TextMuted + DIM.
fn lyric_line_style(model: &Model, past: bool, distance: usize, edge: bool) -> Style {
    let pal = &model.palette;
    if edge || distance >= 3 {
        pal.fg(TokenId::TextMuted).add_modifier(Modifier::DIM)
    } else if distance == 2 {
        pal.fg(TokenId::TextSecondary)
    } else if past {
        pal.fg(TokenId::LyricsPast)
    } else {
        pal.fg(TokenId::LyricsFuture)
    }
}

/// Styled glyph cells for the current line. Every cell stays bold:
/// - word mode: sung words AccentPrimary, active word AccentPrimary +
///   underlined, unsung words LyricsFuture;
/// - whole-line mode: LyricsCurrent;
/// - line sweep (no word timings): AccentPrimary up to progress, LyricsFuture
///   after it.
fn current_line_cells(model: &Model, index: usize, pos: u64, wordy: bool) -> Vec<(String, Style)> {
    let pal = &model.palette;
    let lyrics = &model.lyrics;
    let Some(line) = lyrics.lines.get(index) else {
        return Vec::new();
    };
    let progress = lyrics.line_progress(index, pos);
    let mut cells: Vec<(String, Style)> = Vec::new();
    if wordy && !line.words.is_empty() {
        let cur_word = lyrics.current_word_index(index, pos);
        for (wi, word) in line.words.iter().enumerate() {
            let style = match cur_word {
                Some(cw) if wi < cw => bold(pal.fg(TokenId::AccentPrimary)),
                Some(cw) if wi == cw => {
                    bold(pal.fg(TokenId::AccentPrimary)).add_modifier(Modifier::UNDERLINED)
                }
                _ => bold(pal.fg(TokenId::LyricsFuture)),
            };
            for ch in word.text.chars() {
                cells.push((ch.to_string(), style));
            }
        }
        return cells;
    }
    if model.lyric_mode == LyricMode::Line {
        let style = bold(pal.fg(TokenId::LyricsCurrent));
        for ch in line.text.chars() {
            cells.push((ch.to_string(), style));
        }
        return cells;
    }
    let total_w = tw::width(&line.text).max(1) as f32;
    let mut used = 0usize;
    for ch in line.text.chars() {
        let cw = tw::char_width(ch);
        let mid = (used as f32 + cw as f32 / 2.0) / total_w;
        let style = if mid <= progress {
            bold(pal.fg(TokenId::AccentPrimary))
        } else {
            bold(pal.fg(TokenId::LyricsFuture))
        };
        cells.push((ch.to_string(), style));
        used += cw;
    }
    cells
}

fn draw_current_line(
    buf: &mut Buffer,
    model: &Model,
    area: Rect,
    y: u16,
    index: usize,
    pos: u64,
    wordy: bool,
    full_motion: bool,
) {
    let pal = &model.palette;
    let cells = current_line_cells(model, index, pos, wordy);
    if cells.is_empty() || area.width == 0 {
        return;
    }
    let progress = model.lyrics.line_progress(index, pos);
    let width = area.width as usize;
    let line_w: usize = cells.iter().map(|(s, _)| tw::width(s)).sum();
    if line_w == 0 {
        return;
    }
    // Long lines: scroll horizontally with progress when motion is on,
    // otherwise truncate with edge markers.
    if line_w > width {
        if full_motion && width > 4 {
            let extra = (line_w - width + 2) as f32;
            let offset = (extra * progress.clamp(0.0, 1.0)).round() as usize;
            let limit = width;
            let mut col = 0usize;
            let mut x = area.x;
            for (sym, style) in &cells {
                let cw = tw::width(sym);
                if col + cw <= offset {
                    col += cw;
                    continue;
                }
                if col < offset {
                    col += cw;
                    continue;
                }
                if col - offset + cw > limit {
                    break;
                }
                let remaining = (limit - (col - offset)) as u16;
                x += put_text(buf, x, y, remaining, sym, *style);
                col += cw;
            }
            return;
        }
        put_text(buf, area.x, y, 1, "‹", pal.fg(TokenId::TextMuted));
        let inner = width.saturating_sub(2) as u16;
        let mut x = area.x + 1;
        let mut used = 0u16;
        for (sym, style) in &cells {
            let cw = tw::width(sym) as u16;
            if used + cw > inner {
                break;
            }
            x += put_text(buf, x, y, inner - used, sym, *style);
            used += cw;
        }
        put_text(buf, area.x + width as u16 - 1, y, 1, "›", pal.fg(TokenId::TextMuted));
        return;
    }
    // Centred.
    let x0 = area.x + (area.width as usize - line_w) as u16 / 2;
    let mut x = x0;
    for (sym, style) in &cells {
        x += put_text(buf, x, y, area.width, sym, *style);
    }
}

fn draw_lyrics(buf: &mut Buffer, model: &Model, size: SizeClass, area: Rect) {
    let pal = &model.palette;
    let lang = model.lang;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pad = lyrics_pad(size).min(area.width / 2);
    let inner = Rect::new(
        area.x + pad,
        area.y,
        area.width.saturating_sub(2 * pad),
        area.height,
    );
    if inner.width == 0 {
        return;
    }
    let center_y = inner.y + inner.height / 2;
    if !model.cfg.lyrics.enabled || model.lyric_mode == LyricMode::Off {
        put_center(buf, inner, center_y.saturating_sub(1), tr(lang, "歌词已关闭 · y 开启", "Lyrics are off · press y"), bold(pal.fg(TokenId::TextPrimary)));
        return;
    }
    let lyrics = &model.lyrics;
    if lyrics.is_empty() {
        if inner.height >= 4 {
            put_center(buf, inner, center_y.saturating_sub(1), tr(lang, "♪ 暂无歌词", "♪ No lyrics"), bold(pal.fg(TokenId::TextPrimary)));
            let hint = if model.current_is_remote() {
                tr(lang, "在线歌词暂不可用 · R 重新获取", "Online lyrics unavailable · R to refresh")
            } else {
                tr(lang, "同目录放同名 .lrc 可显示歌词", "Drop a matching .lrc beside the track")
            };
            put_center(buf, inner, center_y + 1, hint, pal.fg(TokenId::TextMuted));
        } else {
            put_center(buf, inner, center_y.saturating_sub(1), tr(lang, "♪ 暂无歌词", "♪ No lyrics"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    let lines = &lyrics.lines;
    let plain_mode = lines.is_empty();
    let total_lines = if plain_mode { lyrics.plain.len() } else { lines.len() };
    if total_lines == 0 {
        return;
    }
    let pos = model.position_ms();
    let current = if plain_mode {
        None
    } else if model.lyric_follow {
        lyrics.current_index(pos).filter(|c| *c < lines.len())
    } else {
        Some(model.stage_auto_scroll.min(lines.len().saturating_sub(1)))
    };
    let trans = model.lyric_mode.translation() && model.cfg.lyrics.translation;
    let wordy = model.lyric_mode.words() && model.cfg.lyrics.word_lyrics;
    let full_motion = model.anim.enabled;
    let gap = model.cfg.lyrics.font_size.gap_rows();
    let current_rows: u16 = match current {
        Some(cur) if trans && lines.get(cur).and_then(|l| l.translation.as_ref()).is_some() => 2,
        _ => 1,
    };
    let rows = build_visible_rows(total_lines, current, current_rows, gap, inner.height);
    if rows.is_empty() {
        return;
    }
    let total_h = lyric_rows_height(&rows);
    let bottom = inner.y + inner.height;
    let mut y = inner.y + inner.height.saturating_sub(total_h) / 2;
    for row in &rows {
        if y >= bottom {
            break;
        }
        if row.current {
            draw_current_line(buf, model, inner, y, row.index, pos, wordy, full_motion);
            if row.translation && y + 1 < bottom {
                if let Some(tr_line) = lines[row.index].translation.as_ref() {
                    put_center(buf, inner, y + 1, tr_line, pal.fg(TokenId::TextSecondary));
                }
            }
        } else {
            let style = lyric_line_style(model, row.past, row.distance, row.edge);
            let text_line = if plain_mode {
                lyrics.plain.get(row.index).map(String::as_str).unwrap_or("")
            } else {
                lines.get(row.index).map(|l| l.text.as_str()).unwrap_or("")
            };
            put_center(buf, inner, y, text_line, style);
        }
        y = y
            .saturating_add(1)
            .saturating_add(u16::from(row.translation))
            .saturating_add(row.gap_after);
    }
}

fn track_seed(model: &Model) -> u64 {
    model
        .status
        .as_ref()
        .and_then(|s| s.track.as_ref())
        .map(|t| t.path.bytes().fold(11u64, |acc, b| acc.wrapping_mul(37).wrapping_add(b as u64)))
        .unwrap_or(3)
}

/// Default cover art when no real artwork is available (loading / no image /
/// Blocks fallback): the embedded alto-clef icon. The seed is kept for API
/// stability; the icon is identical for every track.
fn placeholder_cover(buf: &mut Buffer, rect: Rect, model: &Model, _seed: u64) {
    super::super::clef_icon::draw_clef_icon(buf, rect, model, false);
}

fn draw_hints(buf: &mut Buffer, model: &Model, layout: &Layout, y: u16) {
    if layout.rows == 0 || y >= layout.rows || !model.cfg.ui.show_help_hints {
        return;
    }
    let pal = &model.palette;
    let lang = model.lang;
    let items: Vec<(String, &'static str)> = if layout.size == SizeClass::Xs {
        vec![
            ("Space".into(), tr(lang, "暂停", "pause")),
            ("c".into(), tr(lang, "封", "cover")),
            ("z".into(), tr(lang, "频", "spec")),
            ("v".into(), tr(lang, "队", "queue")),
            ("Esc".into(), tr(lang, "收", "close")),
        ]
    } else {
        let key = |action: &str, fallback: &str| {
            model
                .keymap
                .primary_key(action)
                .map(super::super::input::pretty_key)
                .unwrap_or_else(|| fallback.to_string())
        };
        vec![
            (key("play_pause", "Space"), tr(lang, "暂停", "pause")),
            ("←/→".into(), tr(lang, "±5s", "±5s")),
            (format!("{}/{}", key("next", "n"), key("prev", "p")), tr(lang, "切歌", "track")),
            (key("toggle_cover", "c"), tr(lang, "封面", "cover")),
            (key("toggle_spectrum", "z"), tr(lang, "频谱", "spectrum")),
            (key("toggle_lyrics", "y"), tr(lang, "歌词", "lyrics")),
            (key("spectrum_style_next", "b"), tr(lang, "样式", "style")),
            (key("lyrics_options", "l"), tr(lang, "歌词选项", "lyric options")),
            (key("queue_view", "v"), tr(lang, "队列", "queue")),
            ("Esc".into(), tr(lang, "收起", "close")),
        ]
    };
    // One row: leading accent bar + hints (keeps the row clean, no mid-text rules).
    super::clear_fill(buf, Rect::new(0, y, layout.cols, 1), pal.pair(TokenId::HintLabel, TokenId::BgBase));
    let mut x = 1u16;
    put_text(buf, 0, y, 1, "▍", pal.fg(TokenId::BorderSubtle));
    let end = layout.cols.saturating_sub(1);
    let last = items.len().saturating_sub(1);
    for (index, (key, label)) in items.into_iter().enumerate() {
        let piece = format!("{key} {label}");
        let w = tw::width(&piece) as u16;
        if x + w > end {
            break;
        }
        let kw = put_text(buf, x, y, w, &key, pal.fg(TokenId::HintKey));
        put_text(buf, x + kw, y, w.saturating_sub(kw), " ", pal.fg(TokenId::HintLabel));
        put_text(buf, x + kw + 1, y, w.saturating_sub(kw + 1), label, pal.fg(TokenId::HintLabel));
        x += w;
        if index < last && x + 3 <= end {
            put_text(buf, x, y, 3, " · ", pal.fg(TokenId::TextMuted));
            x += 3;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, NeteaseQuality};
    use crate::core::lyrics::{LyricLine, Lyrics, LyricWord};
    use crate::core::{PlaybackOrder, Repeat};
    use crate::daemon::{
        OnlineAccountInfo, OnlineAuthState, PlaybackState, StatusSnapshot, TrackInfo,
    };
    use crate::theme::{self, ColorDepth};
    use crate::tui::input::KeyMap;
    use crate::tui::layout::LayoutOpts;
    use crate::tui::model::ModelInit;
    use crate::tui::style::{Glyphs, Palette};
    use ratatui::style::Modifier;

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

    fn demo_track() -> TrackInfo {
        TrackInfo {
            path: "/music/demo/track.flac".into(),
            title: "晚风把街灯吹亮".into(),
            artist: "夜航电台".into(),
            album: "夜航".into(),
            duration_ms: 180_000,
        }
    }

    fn demo_status(track: Option<TrackInfo>) -> StatusSnapshot {
        StatusSnapshot {
            session: "test".into(),
            state: PlaybackState::Playing,
            track,
            position_ms: 75_500,
            volume: 70,
            muted: false,
            order: PlaybackOrder::Seq,
            repeat: Repeat::Off,
            queue_len: 1,
            queue_pos: Some(0),
            shuffle: false,
            ui_clients: 1,
            pid: 1,
            buffering: false,
        }
    }

    fn demo_lyrics() -> Lyrics {
        let mut lyrics = Lyrics::empty(0);
        lyrics.lines = vec![
            LyricLine {
                time_ms: 60_000,
                text: "晚风把街灯吹亮".into(),
                end_ms: Some(72_000),
                words: vec![],
                translation: Some("The breeze lights the lamps".into()),
            },
            LyricLine {
                time_ms: 72_000,
                text: "把没说完的话写进歌里".into(),
                end_ms: Some(82_000),
                words: vec![
                    LyricWord { text: "把".into(), start_ms: 72_000, end_ms: 72_500 },
                    LyricWord { text: "没说完的".into(), start_ms: 72_500, end_ms: 75_000 },
                    LyricWord { text: "话".into(), start_ms: 75_000, end_ms: 76_500 },
                    LyricWord { text: "写进歌里".into(), start_ms: 76_500, end_ms: 82_000 },
                ],
                translation: Some("Write the unsaid words into this song".into()),
            },
            LyricLine {
                time_ms: 82_000,
                text: "等潮水把回声带回来".into(),
                end_ms: Some(90_000),
                words: vec![],
                translation: None,
            },
        ];
        lyrics
    }

    fn stage_layout(cols: u16, rows: u16) -> Layout {
        Layout::compute(
            cols,
            rows,
            7,
            LayoutOpts {
                stage_base: true,
                stage_show_cover: true,
                stage_show_spectrum: true,
            },
        )
    }

    /// Text inside `rect`, skipping the continuation cells of wide glyphs
    /// (a CJK glyph occupies its cell + a blank cell of the same width).
    fn buf_text(buf: &Buffer, rect: Rect) -> String {
        let area = rect.intersection(*buf.area());
        let mut out = String::new();
        for y in area.top()..area.bottom() {
            let mut x = area.left();
            while x < area.right() {
                let sym = buf[(x, y)].symbol();
                out.push_str(sym);
                x += tw::width(sym).max(1) as u16;
            }
        }
        out
    }

    fn hits_by_kind(hits: &[(Rect, StageHit)], kind: StageHit) -> Vec<Rect> {
        hits.iter()
            .filter(|(_, k)| *k == kind)
            .map(|(r, _)| *r)
            .collect()
    }

    // ---- lyric windowing / spacing -----------------------------------------

    #[test]
    fn visible_rows_fill_the_height_and_respect_the_font_gap() {
        // Small (gap 0): 7 rows centred on the current line.
        let rows = build_visible_rows(20, Some(10), 1, 0, 7);
        assert_eq!(
            rows.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![7, 8, 9, 10, 11, 12, 13]
        );
        assert!(rows.iter().all(|r| r.gap_after == 0));
        let cur = rows.iter().position(|r| r.current).unwrap();
        assert_eq!(cur, 3);
        assert_eq!(rows[cur].distance, 0);
        assert!(rows[0].past && rows[1].past && rows[2].past);
        assert!(!rows[4].past && !rows[6].past);
        assert!(rows[0].edge && rows[6].edge);
        assert!(!rows[1].edge && !rows[5].edge);
        assert_eq!(lyric_rows_height(&rows), 7);

        // Medium (gap 1) + current translation: 12 rows hold 6 entries.
        let rows = build_visible_rows(20, Some(10), 2, 1, 12);
        assert_eq!(
            rows.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![8, 9, 10, 11, 12, 13]
        );
        let cur = rows.iter().position(|r| r.current).unwrap();
        assert!(rows[cur].translation);
        assert_eq!(
            rows.iter().map(|r| r.gap_after).collect::<Vec<_>>(),
            vec![1, 1, 1, 1, 1, 0]
        );
        assert_eq!(lyric_rows_height(&rows), 12);
        assert_eq!(rows[cur].distance, 0);
        assert_eq!(rows[cur - 1].distance, 1);
        assert_eq!(rows[cur - 2].distance, 2);

        // Large (gap 2) + translation: 12 rows hold fewer entries, never over.
        let rows = build_visible_rows(20, Some(10), 2, 2, 12);
        assert_eq!(
            rows.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![9, 10, 11, 12]
        );
        assert_eq!(
            rows.iter().map(|r| r.gap_after).collect::<Vec<_>>(),
            vec![2, 2, 2, 0]
        );
        assert_eq!(lyric_rows_height(&rows), 11);
        assert!(lyric_rows_height(&rows) <= 12);

        // Larger font steps show fewer lines in the same height.
        let n_small = build_visible_rows(30, Some(15), 1, 0, 15).len();
        let n_med = build_visible_rows(30, Some(15), 1, 1, 15).len();
        let n_large = build_visible_rows(30, Some(15), 1, 2, 15).len();
        assert_eq!((n_small, n_med, n_large), (15, 8, 5));
        for gap in 0..=2 {
            let rows = build_visible_rows(30, Some(15), 2, gap, 15);
            assert!(lyric_rows_height(&rows) <= 15, "gap {gap} overflows");
        }
    }

    #[test]
    fn visible_rows_handle_first_last_few_and_no_current_line() {
        // First line: everything below, current at the top.
        let first = build_visible_rows(5, Some(0), 1, 1, 9);
        assert_eq!(first.iter().map(|r| r.index).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4]);
        assert!(first[0].current);
        assert!(first[4].edge);
        assert_eq!(lyric_rows_height(&first), 9);

        // Last line: everything above, current at the bottom.
        let last = build_visible_rows(5, Some(4), 1, 1, 9);
        assert_eq!(last.iter().map(|r| r.index).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4]);
        assert!(last[4].current);
        assert!(last[0].edge);

        // Few lines: show them all, no phantom rows.
        let few = build_visible_rows(3, Some(1), 1, 1, 20);
        assert_eq!(few.iter().map(|r| r.index).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(lyric_rows_height(&few), 5);

        // No current line (before the first timestamp / untimed): fill from 0.
        let none = build_visible_rows(10, None, 1, 1, 7);
        assert_eq!(none.iter().map(|r| r.index).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        assert_eq!(lyric_rows_height(&none), 7);
        assert!(none.iter().all(|r| !r.current && !r.past));
        assert!(none[0].edge && none[3].edge);
        assert_eq!(none[1].distance, 1);
        assert_eq!(none[2].distance, 2);

        // Out-of-range current behaves like None; empty inputs stay empty.
        let oob = build_visible_rows(4, Some(99), 1, 1, 20);
        assert_eq!(oob.len(), 4);
        assert!(oob.iter().all(|r| !r.current));
        assert!(build_visible_rows(0, None, 1, 1, 7).is_empty());
        assert!(build_visible_rows(10, Some(1), 1, 1, 0).is_empty());

        // Current never gets cut off by a tiny height (even with a translation).
        let tiny = build_visible_rows(10, Some(5), 2, 1, 1);
        assert_eq!(tiny.len(), 1);
        assert!(tiny[0].current);
        assert_eq!(tiny[0].index, 5);
        assert!(tiny[0].translation);
        assert_eq!(tiny[0].gap_after, 0);
    }

    // ---- lyric styles -------------------------------------------------------

    #[test]
    fn lyric_styles_fade_by_distance_and_edge() {
        let model = test_model(Lang::Cn);
        let pal = &model.palette;
        let near_past = lyric_line_style(&model, true, 1, false);
        assert_eq!(near_past.fg, pal.color(TokenId::LyricsPast));
        assert!(!near_past.add_modifier.contains(Modifier::BOLD));
        assert!(!near_past.add_modifier.contains(Modifier::DIM));
        let near_future = lyric_line_style(&model, false, 1, false);
        assert_eq!(near_future.fg, pal.color(TokenId::LyricsFuture));
        let mid = lyric_line_style(&model, true, 2, false);
        assert_eq!(mid.fg, pal.color(TokenId::TextSecondary));
        assert!(!mid.add_modifier.contains(Modifier::BOLD));
        let far = lyric_line_style(&model, true, 3, false);
        assert_eq!(far.fg, pal.color(TokenId::TextMuted));
        assert!(far.add_modifier.contains(Modifier::DIM));
        let edge = lyric_line_style(&model, false, 1, true);
        assert_eq!(edge.fg, pal.color(TokenId::TextMuted));
        assert!(edge.add_modifier.contains(Modifier::DIM));
        assert!(!edge.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn current_line_cells_are_bold_and_word_states_are_kept() {
        let mut model = test_model(Lang::Cn);
        model.lyrics = demo_lyrics();
        let pal = model.palette.clone();

        // Word mode, inside the word "话" (75_000..76_500): line 1 current.
        model.lyric_mode = LyricMode::Both;
        let cells = current_line_cells(&model, 1, 75_500, true);
        assert!(!cells.is_empty());
        assert!(
            cells.iter().all(|(_, s)| s.add_modifier.contains(Modifier::BOLD)),
            "all current-line cells must be bold"
        );
        let ba = cells.iter().find(|(sym, _)| sym == "把").expect("first word");
        assert_eq!(ba.1.fg, pal.color(TokenId::AccentPrimary));
        assert!(!ba.1.add_modifier.contains(Modifier::UNDERLINED));
        let hua = cells.iter().find(|(sym, _)| sym == "话").expect("active word");
        assert_eq!(hua.1.fg, pal.color(TokenId::AccentPrimary));
        assert!(hua.1.add_modifier.contains(Modifier::UNDERLINED));
        let xie = cells.iter().find(|(sym, _)| sym == "写").expect("unsung word");
        assert_eq!(xie.1.fg, pal.color(TokenId::LyricsFuture));
        assert!(xie.1.add_modifier.contains(Modifier::BOLD));

        // Whole-line mode: bold + LyricsCurrent on every cell (draw_lyrics
        // passes wordy=false because LyricMode::Line disables word styling).
        model.lyric_mode = LyricMode::Line;
        let cells = current_line_cells(&model, 1, 75_500, false);
        assert!(!cells.is_empty());
        for (_, style) in &cells {
            assert_eq!(style.fg, pal.color(TokenId::LyricsCurrent));
            assert!(style.add_modifier.contains(Modifier::BOLD));
        }

        // Line sweep (no word timings, Both mode) on line 0 at 66_000 (~50%):
        // both halves bold, AccentPrimary before progress, LyricsFuture after.
        model.lyric_mode = LyricMode::Both;
        let cells = current_line_cells(&model, 0, 66_000, true);
        assert!(cells.iter().all(|(_, s)| s.add_modifier.contains(Modifier::BOLD)));
        assert!(cells.iter().any(|(_, s)| s.fg == pal.color(TokenId::AccentPrimary)));
        assert!(cells.iter().any(|(_, s)| s.fg == pal.color(TokenId::LyricsFuture)));
    }

    #[test]
    fn lyrics_render_with_font_gap_and_centred_translation() {
        let mut model = test_model(Lang::Cn);
        model.status = Some(demo_status(Some(demo_track())));
        model.lyrics = demo_lyrics();
        model.lyric_follow = true;
        model.lyric_mode = LyricMode::Both;
        let area = Rect::new(60, 2, 44, 20);
        let mut buf = Buffer::empty(Rect::new(0, 0, 132, 44));
        draw_lyrics(&mut buf, &model, SizeClass::L, area);
        let rows: Vec<String> = (0..20)
            .map(|y| buf_text(&buf, Rect::new(60, 2 + y, 44, 1)))
            .collect();
        let cur_row = rows
            .iter()
            .position(|r| r.contains("把没说完的话写进歌里"))
            .expect("current line rendered");
        let tr_row = rows
            .iter()
            .position(|r| r.contains("Write the unsaid words"))
            .expect("translation rendered");
        let prev_row = rows
            .iter()
            .position(|r| r.contains("晚风把街灯吹亮"))
            .expect("previous line rendered");
        let next_row = rows
            .iter()
            .position(|r| r.contains("等潮水把回声带回来"))
            .expect("next line rendered");
        // Medium font: one blank row after every entry; the translation sits
        // directly under the current line without a gap.
        assert_eq!(tr_row, cur_row + 1);
        assert!(rows[cur_row + 2].trim().is_empty(), "gap row: {:?}", rows[cur_row + 2]);
        assert_eq!(prev_row + 2, cur_row);
        assert_eq!(next_row, cur_row + 3);
        // The whole 6-row block (line, gap, cur, translation, gap, line) is
        // vertically centred in the 20-row area: 7 rows above, 7 below.
        assert_eq!(prev_row, 7);
        assert_eq!(next_row, 12);
        // Horizontal padding (L = 2 columns each side): inner = x 62..102;
        // the 20-column current line is centred at x = 72.
        let row = cur_row;
        let mut first_x = None;
        let mut last_x = None;
        for x in 60..104 {
            if !buf[(x, 2 + row as u16)].symbol().trim().is_empty() {
                if first_x.is_none() {
                    first_x = Some(x);
                }
                last_x = Some(x);
            }
        }
        assert_eq!(first_x, Some(72), "current line left edge");
        // The last CJK glyph starts at column 90 and spans 90..92.
        assert_eq!(last_x, Some(90), "current line last glyph column");
        // Current line is bold; translation is not bold; outermost visible
        // rows are DIM + muted.
        for x in 72..92 {
            let cell = &buf[(x, 2 + row as u16)];
            if !cell.symbol().trim().is_empty() {
                assert!(cell.modifier.contains(Modifier::BOLD), "current cell {x} not bold");
            }
        }
        for x in 62..102 {
            let cell = &buf[(x, 2 + tr_row as u16)];
            if !cell.symbol().trim().is_empty() {
                assert!(!cell.modifier.contains(Modifier::BOLD), "translation cell {x} bold");
                assert_eq!(cell.fg, model.palette.color(TokenId::TextSecondary).unwrap());
            }
        }
        let prev_cell = (62..102)
            .map(|x| &buf[(x, 2 + prev_row as u16)])
            .find(|c| !c.symbol().trim().is_empty())
            .expect("previous line glyph");
        assert!(prev_cell.modifier.contains(Modifier::DIM), "edge row not dimmed");
        assert_eq!(prev_cell.fg, model.palette.color(TokenId::TextMuted).unwrap());

        // Large font (gap 2): two blank rows between entries.
        model.cfg.lyrics.font_size = crate::config::LyricFontSize::Large;
        let mut buf = Buffer::empty(Rect::new(0, 0, 132, 44));
        draw_lyrics(&mut buf, &model, SizeClass::L, area);
        let rows: Vec<String> = (0..20)
            .map(|y| buf_text(&buf, Rect::new(60, 2 + y, 44, 1)))
            .collect();
        let cur_row = rows.iter().position(|r| r.contains("把没说完的话写进歌里")).unwrap();
        let tr_row = rows.iter().position(|r| r.contains("Write the unsaid")).unwrap();
        let prev_row = rows.iter().position(|r| r.contains("晚风把街灯吹亮")).unwrap();
        let next_row = rows.iter().position(|r| r.contains("等潮水把回声带回来")).unwrap();
        assert_eq!(tr_row, cur_row + 1);
        assert!(rows[cur_row + 2].trim().is_empty() && rows[cur_row + 3].trim().is_empty());
        assert_eq!(prev_row + 3, cur_row);
        assert_eq!(next_row, cur_row + 4);
    }

    // ---- stage info block / hits -------------------------------------------

    #[test]
    fn large_stage_hits_match_drawn_widgets() {
        let mut model = test_model(Lang::Cn);
        model.status = Some(demo_status(Some(demo_track())));
        model.queue.queue_len = 3;
        model.queue.queue_pos = Some(0);
        let layout = stage_layout(132, 44);
        let g = layout.stage.expect("stage");
        let mut buf = Buffer::empty(Rect::new(0, 0, 132, 44));
        draw_info(&mut buf, &model, &g);
        let hits = hits(&model, &layout);
        for kind in [StageHit::Volume, StageHit::Favorite, StageHit::Quality] {
            let rects = hits_by_kind(&hits, kind);
            assert_eq!(rects.len(), 1, "{kind:?} rects: {rects:?}");
            let r = rects[0];
            assert!(r.width > 0 && r.height > 0, "{kind:?} {r:?}");
            assert!(r.x >= g.info.x && r.x + r.width <= g.info.x + g.info.width, "{kind:?} {r:?} outside {:?}", g.info);
            assert!(r.y >= g.info.y && r.y < g.info.y + g.info.height, "{kind:?} {r:?}");
        }
        let volume = hits_by_kind(&hits, StageHit::Volume)[0];
        let favorite = hits_by_kind(&hits, StageHit::Favorite)[0];
        let quality = hits_by_kind(&hits, StageHit::Quality)[0];
        // 8-line map: title 0, artist 1, source 2, progress 3, controls 4,
        // volume 5, chips 6, next 7.
        assert_eq!(volume.y, g.info.y + 5);
        assert_eq!(favorite.y, g.info.y + 6);
        assert_eq!(quality.y, g.info.y + 6);
        // Volume row: 4-col label + 1 gap, widget capped at 22 columns.
        assert_eq!(volume.x, g.info.x + 5);
        assert_eq!(volume.width, 22);
        let bar = super::super::footer::volume_bar_rect(volume).expect("volume bar");
        assert!(bar.x >= volume.x && bar.x + bar.width <= volume.x + volume.width);
        assert_eq!(bar.width, volume.width - 5);
        // Drawn cells inside the hit rects: percentage + slider in the widget,
        // chip texts equal the hit rect contents.
        let vol_text = buf_text(&buf, volume);
        assert!(vol_text.contains('%'), "volume text {vol_text:?}");
        assert!(
            vol_text.chars().any(|c| matches!(c, '━' | '●' | '─')),
            "slider glyph missing: {vol_text:?}"
        );
        assert_eq!(buf_text(&buf, favorite), "♡ 收藏");
        assert_eq!(buf_text(&buf, quality), "音质 高解析");
        // Local track (no login): favorite is muted but still drawn.
        let heart = (favorite.left()..favorite.right())
            .map(|x| &buf[(x, favorite.y)])
            .find(|c| c.symbol() == "♡")
            .expect("heart glyph");
        assert_eq!(heart.fg, model.palette.color(TokenId::TextMuted).unwrap());
        // Chips sit on the same row and do not overlap each other.
        assert!(favorite.x + favorite.width < quality.x);
        // Title row drawn bold and centred above the artist row.
        let title_text = buf_text(&buf, Rect::new(g.info.x, g.info.y, g.info.width, 1));
        assert!(title_text.contains("晚风把街灯吹亮"), "title row: {title_text:?}");
        let artist_text = buf_text(&buf, Rect::new(g.info.x, g.info.y + 1, g.info.width, 1));
        assert!(artist_text.contains("夜航电台 · 夜航"), "artist row: {artist_text:?}");
        let source_text = buf_text(&buf, Rect::new(g.info.x, g.info.y + 2, g.info.width, 1));
        assert!(source_text.contains("FLAC · 本地"), "source row: {source_text:?}");
        let next_text = buf_text(&buf, Rect::new(g.info.x, g.info.y + 7, g.info.width, 1));
        assert!(next_text.contains("队列末尾"), "next row: {next_text:?}");
        // Progress row is drawn (has a slider head) and controls row carries
        // the transport glyphs.
        let progress_text = buf_text(&buf, Rect::new(g.info.x, g.info.y + 3, g.info.width, 1));
        assert!(progress_text.contains('●') || progress_text.contains('━'), "progress: {progress_text:?}");
        let controls_text = buf_text(&buf, Rect::new(g.info.x, g.info.y + 4, g.info.width, 1));
        assert!(
            controls_text.contains('⏮') && controls_text.contains('⏸') && controls_text.contains('⏭'),
            "controls: {controls_text:?}"
        );
        assert!(controls_text.contains("顺序"), "mode: {controls_text:?}");
        // Muted status swaps the volume label to 静音 without moving the rect.
        model.status.as_mut().unwrap().muted = true;
        let mut buf = Buffer::empty(Rect::new(0, 0, 132, 44));
        draw_info(&mut buf, &model, &g);
        let muted_text = buf_text(&buf, volume);
        assert!(muted_text.contains("静音"), "muted volume text: {muted_text:?}");
        assert_eq!(super::hits(&model, &layout), hits);
    }

    #[test]
    fn xs_stage_hits_match_drawn_widgets() {
        let mut model = test_model(Lang::Cn);
        model.status = Some(demo_status(Some(demo_track())));
        let layout = stage_layout(46, 12);
        let g = layout.stage.expect("stage");
        assert_eq!(g.info, Rect::new(12, 1, 33, 5));
        assert_eq!(g.right_y, 6);
        let mut buf = Buffer::empty(Rect::new(0, 0, 46, 12));
        draw_xs_info(&mut buf, &model, &g);
        let hits = hits(&model, &layout);
        let volume = hits_by_kind(&hits, StageHit::Volume)[0];
        let favorite = hits_by_kind(&hits, StageHit::Favorite)[0];
        let quality = hits_by_kind(&hits, StageHit::Quality)[0];
        // Rows: title 1, artist 2, meta 3, progress 4, controls+volume 5.
        assert_eq!(favorite.y, 1);
        assert_eq!(quality.y, 3);
        assert_eq!(volume.y, 5);
        // Favorite pinned to the right edge of the title row.
        assert_eq!(favorite.x + favorite.width, g.info.x + g.info.width);
        assert_eq!(buf_text(&buf, favorite), "♡ 收藏");
        // Quality pinned to the right edge of the meta row.
        assert_eq!(quality.x + quality.width, g.info.x + g.info.width);
        assert_eq!(buf_text(&buf, quality), "音质 高解析");
        // Compact volume widget (10 cols) on the right of the controls row.
        assert_eq!(volume.width, 10);
        assert_eq!(volume.x + volume.width, g.info.x + g.info.width);
        let bar = super::super::footer::volume_bar_rect(volume).expect("xs volume bar");
        assert_eq!(bar.width, 5);
        let vol_text = buf_text(&buf, volume);
        assert!(vol_text.contains('%'), "xs volume text: {vol_text:?}");
        assert!(
            vol_text.chars().any(|c| matches!(c, '━' | '●' | '─')),
            "xs slider glyph missing: {vol_text:?}"
        );
        // Every hit stays above hints_y and above the lyrics area (row 6+).
        for (rect, kind) in &hits {
            assert!(rect.y < g.hints_y, "{kind:?} {rect:?} hits hints");
            assert!(rect.y < g.right_y, "{kind:?} {rect:?} overlaps lyrics");
        }
        // Controls + mode stay on the left of the volume widget.
        let controls_row = Rect::new(g.info.x, 5, volume.x - g.info.x - 1, 1);
        let ctrl_text = buf_text(&buf, controls_row);
        assert!(
            ctrl_text.contains('⏮') && ctrl_text.contains('⏸') && ctrl_text.contains('⏭'),
            "xs controls: {ctrl_text:?}"
        );
        assert!(ctrl_text.contains("顺序"), "xs mode: {ctrl_text:?}");
        // Title row is truncated before the favorite chip (no overlap).
        let title_row = Rect::new(g.info.x, 1, favorite.x - g.info.x - 1, 1);
        let title_text = buf_text(&buf, title_row);
        assert!(!title_text.contains('♡') && !title_text.contains('♥'), "title overlaps chip: {title_text:?}");
        // Meta row is truncated before the quality chip.
        let meta_row = Rect::new(g.info.x, 3, quality.x - g.info.x - 1, 1);
        let meta_text = buf_text(&buf, meta_row);
        assert!(!meta_text.contains("音质"), "meta overlaps chip: {meta_text:?}");
        assert!(meta_text.contains("FLAC"), "meta text: {meta_text:?}");
    }

    #[test]
    fn compact_c_info_rows_keep_controls_above_hints() {
        let mut model = test_model(Lang::Cn);
        model.status = Some(demo_status(Some(demo_track())));
        let layout = stage_layout(52, 15);
        let g = layout.stage.expect("stage");
        assert_eq!(g.info.height, 6);
        assert_eq!(g.info.y + g.info.height, g.hints_y);
        let mut buf = Buffer::empty(Rect::new(0, 0, 52, 15));
        draw_info(&mut buf, &model, &g);
        let hits = hits(&model, &layout);
        let volume = hits_by_kind(&hits, StageHit::Volume);
        let favorite = hits_by_kind(&hits, StageHit::Favorite);
        let quality = hits_by_kind(&hits, StageHit::Quality);
        assert_eq!((volume.len(), favorite.len(), quality.len()), (1, 1, 1));
        // Compact 6-row map: title 0, artist 1, progress 2, controls 3,
        // volume 4, chips 5.
        assert_eq!(volume[0].y, g.info.y + 4);
        assert_eq!(favorite[0].y, g.info.y + 5);
        assert_eq!(favorite[0].y, g.hints_y - 1);
        assert_eq!(buf_text(&buf, favorite[0]), "♡ 收藏");
        // The 16-column info row truncates the quality chip but it stays
        // drawn inside its hit rect and clickable.
        let qt = buf_text(&buf, quality[0]);
        assert!(qt.starts_with("音质"), "quality chip text: {qt:?}");
        assert!(quality[0].x + quality[0].width <= g.info.x + g.info.width);
        assert!(favorite[0].x + favorite[0].width < quality[0].x);
        // Volume widget keeps at least 9 columns and a real slider bar.
        assert!(volume[0].width >= 9, "volume widget: {:?}", volume[0]);
        assert!(super::super::footer::volume_bar_rect(volume[0]).is_some());
        let vt = buf_text(&buf, volume[0]);
        assert!(vt.contains('%'), "compact volume text: {vt:?}");
        // Controls row (index 3) carries buttons + mode inside the row.
        let ctrl_text = buf_text(&buf, Rect::new(g.info.x, g.info.y + 3, g.info.width, 1));
        assert!(ctrl_text.contains('⏮') && ctrl_text.contains('⏸') && ctrl_text.contains('⏭'), "{ctrl_text:?}");
    }

    #[test]
    fn volume_and_progress_helpers_stay_in_bounds() {
        let row = Rect::new(10, 5, 16, 1);
        let (label, widget) = volume_row_parts(row);
        assert_eq!(label, Rect::new(10, 5, 4, 1));
        assert_eq!(widget, Rect::new(15, 5, 11, 1));
        let bar = super::super::footer::volume_bar_rect(widget).unwrap();
        assert_eq!(bar, Rect::new(20, 5, 6, 1));
        // Wide rows cap the widget at 22 columns; tiny rows drop it safely.
        let (_, wide) = volume_row_parts(Rect::new(0, 0, 80, 1));
        assert_eq!(wide.width, 22);
        let (_, exact) = volume_row_parts(Rect::new(0, 0, 8, 1));
        assert_eq!(exact.width, 3);
        let (_, tiny) = volume_row_parts(Rect::new(0, 0, 4, 1));
        assert_eq!(tiny.width, 0);
        let (_, zero) = volume_row_parts(Rect::new(0, 0, 0, 1));
        assert_eq!(zero.width, 0);

        // Progress: bar + time group fits and is centred.
        let row = Rect::new(3, 9, 16, 1);
        let lay = progress_layout(row, "1:13 / 3:00", 32);
        let bar = lay.bar.expect("progress bar");
        assert_eq!(bar.width, 4);
        assert_eq!(bar.x, row.x);
        assert_eq!(lay.time_x, bar.x + bar.width + 1);
        let total = bar.width + 1 + tw::width(&lay.time) as u16;
        assert_eq!(total, row.width);
        let left = bar.x - row.x;
        let right = (row.x + row.width) - (lay.time_x + tw::width(&lay.time) as u16);
        assert!(left.abs_diff(right) <= 1);
        // Wide rows cap the bar at 24 columns and centre the pair.
        let wide = progress_layout(Rect::new(10, 4, 46, 1), "1:13 / 3:00", 32);
        let bar = wide.bar.expect("wide bar");
        assert_eq!(bar.width, 24);
        let used = 24 + 1 + tw::width(&wide.time) as u16;
        assert_eq!(bar.x, 10 + (46 - used) / 2);
        // Extremely narrow row: time only, truncated, no bar, no overflow.
        let lay = progress_layout(Rect::new(0, 0, 6, 1), "1:13 / 3:00", 32);
        assert!(lay.bar.is_none());
        assert!(tw::width(&lay.time) <= 6);
        assert!(lay.time_x + tw::width(&lay.time) as u16 <= 6);
        // Zero-width row never panics.
        let lay = progress_layout(Rect::new(0, 0, 0, 1), "1:13 / 3:00", 32);
        assert!(lay.bar.is_none());
    }

    // ---- favorite / quality chips ------------------------------------------

    #[test]
    fn favorite_chip_reflects_online_state_and_pending() {
        let mut model = test_model(Lang::Cn);
        model.online.current_remote = Some(101);
        assert_eq!(favorite_chip_text(&model), "♡ 收藏");
        // Logged out / local: muted.
        assert_eq!(favorite_style(&model).fg, model.palette.color(TokenId::TextMuted));

        model.online.auth = OnlineAuthState::LoggedIn {
            account: OnlineAccountInfo::default(),
        };
        model.online.liked_ids.insert(101);
        assert_eq!(favorite_chip_text(&model), "♥ 已收藏");
        assert_eq!(favorite_style(&model).fg, model.palette.color(TokenId::AccentPrimary));

        // Pending unlike: optimistic desired state false wins over liked_ids,
        // with an ellipsis marker; logged in → secondary colour.
        model.online.like_pending.insert(101, false);
        assert_eq!(favorite_chip_text(&model), "♡ 收藏…");
        assert_eq!(favorite_style(&model).fg, model.palette.color(TokenId::TextSecondary));
        assert!(model.online.song_like_pending(101));

        // Pending like from unliked shows the liked heart immediately.
        model.online.like_pending.clear();
        model.online.liked_ids.clear();
        model.online.like_pending.insert(101, true);
        assert_eq!(favorite_chip_text(&model), "♥ 已收藏…");

        // Logged out: muted but still drawn.
        model.online.like_pending.clear();
        model.online.auth = OnlineAuthState::LoggedOut;
        assert_eq!(favorite_style(&model).fg, model.palette.color(TokenId::TextMuted));

        // English labels.
        model.lang = Lang::En;
        model.online.liked_ids.insert(101);
        assert_eq!(favorite_chip_text(&model), "♥ Liked");
        model.online.liked_ids.clear();
        assert_eq!(favorite_chip_text(&model), "♡ Like");

        // No remote track (local): never liked, muted, no pending marker.
        model.online.current_remote = None;
        assert_eq!(favorite_chip_text(&model), "♡ Like");
        assert_eq!(favorite_style(&model).fg, model.palette.color(TokenId::TextMuted));
    }

    #[test]
    fn quality_chip_and_labels_are_bilingual() {
        let cases = [
            (OnlineQuality::Standard, "标准", "Standard"),
            (OnlineQuality::Higher, "较高", "Higher"),
            (OnlineQuality::Exhigh, "极高", "Ex-high"),
            (OnlineQuality::Lossless, "无损", "Lossless"),
            (OnlineQuality::Hires, "高解析", "Hi-Res"),
            (OnlineQuality::Jyeffect, "沉浸声", "Immersive"),
            (OnlineQuality::Vivid, "超清母带", "Vivid"),
            (OnlineQuality::Sky, "天空声", "Sky"),
            (OnlineQuality::Dolby, "杜比全景声", "Dolby"),
            (OnlineQuality::Jymaster, "母带", "Master"),
        ];
        for (quality, cn, en) in cases {
            assert_eq!(quality_label(Lang::Cn, quality), cn);
            assert_eq!(quality_label(Lang::En, quality), en);
        }
        let mut model = test_model(Lang::Cn);
        model.cfg.providers.netease.quality = NeteaseQuality::Lossless;
        assert_eq!(quality_chip_text(&model), "音质 无损");
        model.lang = Lang::En;
        assert_eq!(quality_chip_text(&model), "Quality Lossless");
        model.cfg.providers.netease.quality = NeteaseQuality::Hires;
        assert_eq!(quality_chip_text(&model), "Quality Hi-Res");
        model.lang = Lang::Cn;
        assert_eq!(quality_chip_text(&model), "音质 高解析");
        model.cfg.providers.netease.quality = NeteaseQuality::Dolby;
        assert_eq!(quality_chip_text(&model), "音质 杜比全景声");
    }

    #[test]
    fn chips_layout_truncates_quality_before_dropping_it() {
        let model = test_model(Lang::Cn);
        let full = chips_layout(&model, Rect::new(0, 0, 46, 1));
        assert_eq!(full.favorite.width, 6);
        assert_eq!(full.quality.unwrap().width, 11);
        // Narrow row: favorite keeps its width, quality truncates.
        let tight = chips_layout(&model, Rect::new(0, 0, 16, 1));
        assert_eq!(tight.favorite.width, 6);
        let q = tight.quality.expect("quality kept truncated");
        assert!(q.width >= 4 && q.width < 11, "quality rect {q:?}");
        assert!(tight.favorite.x + tight.favorite.width < q.x);
        assert!(q.x + q.width <= 16);
        // Extremely narrow row: only a safe favorite chip.
        let tiny = chips_layout(&model, Rect::new(0, 0, 4, 1));
        assert!(tiny.favorite.width <= 4);
        assert!(tiny.quality.is_none());
        // Zero width never panics.
        let zero = chips_layout(&model, Rect::new(0, 0, 0, 1));
        assert_eq!(zero.favorite.width, 0);
        assert!(zero.quality.is_none());
    }
}
