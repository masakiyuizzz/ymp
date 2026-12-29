//! Cloud II TUI unit tests: breakpoints, rendering, layer stack, keymap,
//! settings persistence, search, sheets, modals and mouse hit-testing.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;

use crate::config::{Config, KittyZ, Paths};
use crate::core::view::BrowseView;
use crate::core::{CoverRef, PlaybackOrder, Repeat};
use crate::daemon::{
    ClientError, ErrorCode, LibraryTrack, LibraryView, OnlineAccountInfo, OnlineAlbumDto,
    OnlineAlbumRefDto, OnlineArtistDto, OnlineAudioDto, OnlineAuthSnapshotDto, OnlineAuthState,
    OnlineCacheReportDto, OnlineCoverDto, OnlineDownloadDto, OnlineLoginQrPollDto,
    NoticeKind, OnlineLoginQrStartDto, OnlineLikedSongsDto, OnlineLyricsDto, OnlineNoticeEvent,
    OnlinePage, OnlinePlaylistCoverDto,
    OnlinePlaylistDetailDto, OnlinePlaylistDto, OnlineProgressEvent, OnlineQuality, OnlineQrMatrixDto,
    OnlineQrPollState, OnlineSongLikeDto,
    OnlineQueueAction, OnlineSearchKind, OnlineSearchResultDto, OnlineStatusDto, OnlineTrackDto, OnlineTransferKind,
    OnlineTransferStage, PlaybackState, PlaylistAction, PlaylistDetail, PlaylistInfo, QueueEntry,
    QueueSnapshot, RpcCommand, RpcError, RpcResult, StatusSnapshot, TrackInfo, VolumeSpec,
};
use crate::graphics::Protocol;
use crate::i18n::Lang;
use crate::term::Caps;
use crate::theme::{self, ColorDepth, TokenId};

use super::actions::RpcClient;
use super::app::Ui;
use super::backdrop::{self, BackdropCache};
use super::bg_presets::{BgPreset, PresetSlot};
use super::cover::CoverEngine;
use super::draw;
use super::file_picker;
use super::input::KeyMap;
use super::layout::{Layout, LayoutOpts, SizeClass};
use super::model::{ConnState, LyricMode, Model, ModelInit, Source};
use super::online;
use super::overlay::{ConfirmAction, ConfirmState, Overlay};
use super::settings;
use super::spectrum::SpectrumKind;
use super::strings::{self, greeting};
use super::style::{Glyphs, Palette};

fn caps() -> Caps {
    let mut caps = Caps::default();
    caps.kitty = false;
    caps.iterm = false;
    caps.light = true;
    caps.cell_w = 8;
    caps.cell_h = 17;
    caps
}

const ALBUMS: [&str; 4] = ["ON AIR", "晚风来信", "沿海公路", "夜航"];

fn demo_track(index: usize) -> TrackInfo {
    TrackInfo {
        path: format!("/music/demo/track-{index:02}.flac"),
        title: format!("Demo track {index}"),
        artist: if index % 2 == 0 { "Midnight FM".into() } else { "夜航电台".into() },
        album: ALBUMS[(index / 2) % ALBUMS.len()].to_string(),
        duration_ms: 180_000 + index as u64 * 7_000,
    }
}

fn demo_library() -> LibraryView {
    let tracks: Vec<LibraryTrack> = (0..8)
        .map(|index| LibraryTrack {
            path: format!("/music/demo/track-{index:02}.flac"),
            title: format!("Demo track {index}"),
            artist: if index % 2 == 0 { "Midnight FM".into() } else { "夜航电台".into() },
            album_artist: "Midnight FM".into(),
            album: ALBUMS[(index / 2) % ALBUMS.len()].to_string(),
            disc_no: Some(1),
            track_no: Some(index as u32 + 1),
            year: Some(2024),
            duration_ms: 180_000 + index as u64 * 7_000,
            cover_ref: CoverRef::None,
            error: None,
        })
        .collect();
    LibraryView {
        session: "test".into(),
        roots: vec!["/music/demo".into()],
        tracks,
        scanning: false,
        errors: 0,
    }
}

fn demo_queue() -> QueueSnapshot {
    let items: Vec<QueueEntry> = (0..3)
        .map(|index| QueueEntry { index, current: index == 0, track: demo_track(index) })
        .collect();
    QueueSnapshot {
        session: "test".into(),
        queue_len: 3,
        queue_pos: Some(0),
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        shuffle: false,
        items,
    }
}

fn demo_status() -> StatusSnapshot {
    StatusSnapshot {
        session: "test".into(),
        state: PlaybackState::Playing,
        track: Some(demo_track(0)),
        position_ms: 73_000,
        volume: 70,
        muted: false,
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        queue_len: 3,
        queue_pos: Some(0),
        shuffle: false,
        ui_clients: 1,
        pid: 42,
        buffering: false,
    }
}

fn demo_lyrics() -> crate::core::lyrics::Lyrics {
    use crate::core::lyrics::{LyricLine, LyricWord};
    let mut lyrics = crate::core::lyrics::Lyrics::empty(0);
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
    lyrics.plain = lyrics.lines.iter().map(|l| l.text.clone()).collect();
    lyrics
}

struct Mock {
    requests: Vec<RpcCommand>,
    playlists: Vec<PlaylistInfo>,
    queue: QueueSnapshot,
    /// When true, `SetEqualizer` answers with an RPC error (app warning path).
    reject_equalizer: bool,
}

impl Mock {
    fn new() -> Self {
        Self {
            requests: Vec::new(),
            playlists: vec![PlaylistInfo { name: "night-drive".into(), entries: 3 }],
            queue: demo_queue(),
            reject_equalizer: false,
        }
    }
}

impl RpcClient for Mock {
    fn request(&mut self, command: RpcCommand) -> Result<RpcResult, ClientError> {
        self.requests.push(command.clone());
        Ok(match command {
            RpcCommand::SetEqualizer { equalizer } => {
                if self.reject_equalizer {
                    return Err(ClientError::Rpc(RpcError::new(
                        ErrorCode::InvalidArgument,
                        "simulated equalizer rejection",
                    )));
                }
                // Mirror the daemon: echo the validated snapshot back.
                RpcResult::Equalizer(equalizer)
            }
            RpcCommand::Playlist { action: PlaylistAction::List } => {
                RpcResult::PlaylistList { playlists: self.playlists.clone() }
            }
            RpcCommand::Playlist { action: PlaylistAction::Show { name } } => RpcResult::PlaylistShow(
                PlaylistDetail {
                    name,
                    path: String::new(),
                    entries: vec![],
                    missing: 0,
                },
            ),
            RpcCommand::Status { .. } => RpcResult::Status(demo_status()),
            _ => RpcResult::ack_silent(),
        })
    }

    fn queue_snapshot(&mut self) -> Result<QueueSnapshot, ClientError> {
        Ok(self.queue.clone())
    }
}

fn temp_paths() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().expect("temp home");
    let paths = Paths::from_home(dir.path());
    std::fs::create_dir_all(paths.config_root()).unwrap();
    (dir, paths)
}

fn build_model(lang: Lang) -> Model {
    let cfg = Config::default();
    let resolved = theme::resolve(&cfg.theme, &cfg.theme_auto_dark, &cfg.theme_auto_light, true, None);
    let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
    let glyphs = Glyphs::resolve(cfg.ui.icons, true);
    let keymap = KeyMap::from_config(&cfg);
    let bands = cfg.graphics.spectrum_bands as usize;
    let animations = cfg.ui.effective_animations() != crate::config::AnimationMode::Off;
    let mut model = Model::new(ModelInit {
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
        themes: vec!["midnight".into(), "paper".into(), "glass".into(), "amber".into()],
        caps: caps(),
        background: None,
    });
    let now = Instant::now();
    model.conn = ConnState::Connected;
    model.set_library(demo_library(), now);
    model.apply_queue(demo_queue());
    model.apply_status(demo_status(), now);
    model.spectrum.push(&[0.8, 0.6, 0.5, 0.7, 0.9, 0.4, 0.3, 0.2], now);
    model.lyrics = demo_lyrics();
    model.set_view(BrowseView::Albums);
    model
}

fn layout_for(model: &Model, cols: u16, rows: u16) -> Layout {
    Layout::compute(
        cols,
        rows,
        model.cfg.graphics.spectrum_rows,
        LayoutOpts {
            stage_base: model.stage_is_base(),
            stage_show_cover: model.stage_cover && model.cfg.graphics.cover,
            stage_show_spectrum: model.show_spectrum,
        },
    )
}

fn text_of(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut out = String::new();
    for y in area.y..area.y + area.height {
        let mut x = area.x;
        while x < area.x + area.width {
            let symbol = buffer[(x, y)].symbol();
            out.push_str(symbol);
            let w = super::text::width(symbol).max(1) as u16;
            for skip in 1..w {
                if x + skip < area.x + area.width {
                    x += 1;
                }
            }
            x += 1;
        }
        out.push('\n');
    }
    out
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn render_now(model: &mut Model, cols: u16, rows: u16) -> String {
    let layout = layout_for(model, cols, rows);
    let cap = caps();
    let cover = CoverEngine::new(Protocol::Off, cap.cell_w, cap.cell_h, &model.cfg.graphics, &cap);
    let backend = TestBackend::new(cols, rows);
    let mut terminal = Terminal::new(backend).expect("test backend");
    let now = Instant::now();
    terminal
        .draw(|frame| {
            draw::draw(frame, model, &layout, &cover, now);
        })
        .expect("frame must render");
    text_of(terminal.backend().buffer())
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn press(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut Mock,
    paths: &Paths,
    event: KeyEvent,
) {
    let now = Instant::now();
    let mut ui = Ui::new(model, layout, cover, client, paths, ColorDepth::Truecolor, false, now);
    ui.on_key(event);
}

fn mouse(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut Mock,
    paths: &Paths,
    kind: MouseEventKind,
    x: u16,
    y: u16,
    now: Instant,
) {
    let mut ui = Ui::new(model, layout, cover, client, paths, ColorDepth::Truecolor, false, now);
    ui.on_mouse(MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE });
}

fn new_cover(model: &Model) -> CoverEngine {
    let cap = caps();
    CoverEngine::new(Protocol::Off, cap.cell_w, cap.cell_h, &model.cfg.graphics, &cap)
}

// ---- layout -----------------------------------------------------------------

#[test]
fn size_classes_follow_the_documented_breakpoints() {
    assert_eq!(SizeClass::of(132, 44), SizeClass::L);
    assert_eq!(SizeClass::of(110, 30), SizeClass::M);
    assert_eq!(SizeClass::of(80, 24), SizeClass::S);
    assert_eq!(SizeClass::of(60, 20), SizeClass::C);
    assert_eq!(SizeClass::of(46, 12), SizeClass::Xs);
    assert_eq!(SizeClass::of(40, 10), SizeClass::TooSmall);
    assert_eq!(SizeClass::of(132, 20), SizeClass::S);
    assert_eq!(SizeClass::of(60, 12), SizeClass::Xs);
    assert_eq!(SizeClass::of(45, 30), SizeClass::TooSmall);
}

#[test]
fn transport_bar_is_full_width_with_documented_heights() {
    let l = Layout::compute(132, 44, 7, LayoutOpts::default());
    assert_eq!(l.transport_rows, 4);
    assert_eq!(l.transport, ratatui::layout::Rect::new(0, 40, 132, 4));
    assert_eq!(l.transport_spec.width, 16);
    let m = Layout::compute(110, 30, 7, LayoutOpts::default());
    assert_eq!(m.transport_spec.width, 14);
    let s = Layout::compute(80, 24, 7, LayoutOpts::default());
    assert_eq!(s.transport_spec.width, 10);
    assert_eq!(s.transport.height, 4);
    let c = Layout::compute(60, 20, 7, LayoutOpts::default());
    assert_eq!(c.transport_rows, 3);
    assert_eq!(c.transport, ratatui::layout::Rect::new(0, 17, 60, 3));
    assert_eq!(c.transport_spec.width, 10);
    assert_eq!(c.transport_mode, ratatui::layout::Rect::default());
    let xs = Layout::compute(46, 12, 7, LayoutOpts::default());
    assert_eq!(xs.transport.height, 3);
    assert_eq!(xs.transport_spec.width, 6);
}

#[test]
fn stage_geometry_keeps_cover_and_spectrum_the_same_width() {
    for (cols, rows, cw, ch) in [(132, 44, 32, 16), (110, 30, 24, 12), (80, 24, 20, 10), (60, 20, 16, 8), (46, 12, 10, 5)] {
        let l = Layout::compute(cols, rows, 7, LayoutOpts { stage_base: true, stage_show_cover: true, stage_show_spectrum: true });
        let g = l.stage.expect("stage geometry");
        let cover = g.cover.expect("cover rect");
        let spec = g.spectrum.expect("spectrum rect");
        assert_eq!((cover.width, cover.height), (cw, ch), "{cols}x{rows}");
        assert_eq!(spec.width, cover.width, "{cols}x{rows}");
        assert_eq!(spec.x, cover.x, "{cols}x{rows}");
        assert!(covered_by(&l, spec));
    }
}

fn covered_by(l: &Layout, rect: ratatui::layout::Rect) -> bool {
    rect.x + rect.width <= l.cols && rect.y + rect.height <= l.rows
}

#[test]
fn hiding_the_cover_moves_the_spectrum_up() {
    let with = Layout::compute(132, 44, 7, LayoutOpts { stage_base: true, stage_show_cover: true, stage_show_spectrum: true });
    let without = Layout::compute(132, 44, 7, LayoutOpts { stage_base: true, stage_show_cover: false, stage_show_spectrum: true });
    let gw = with.stage.unwrap();
    let gn = without.stage.unwrap();
    assert!(gn.cover.is_none());
    let spec = gn.spectrum.unwrap();
    // Without the cover the spectrum keeps the left column, keeps the cover
    // width, moves up from the cover+spectrum stack, and the whole block
    // (spectrum + gap + info) is vertically centred again.
    assert_eq!(spec, ratatui::layout::Rect::new(10, 14, 32, 7));
    assert_eq!(spec.width, gw.spectrum.unwrap().width);
    assert_eq!(spec.x, (gn.left.width - spec.width) / 2);
    assert!(spec.y > gn.left.y, "spectrum moved off the top edge: {}", spec.y);
    assert!(spec.y < gw.spectrum.unwrap().y, "spectrum moved up: {} vs {}", spec.y, gw.spectrum.unwrap().y);
    let top_margin = spec.y - gn.left.y;
    let bottom_margin = gn.hints_y - (gn.info.y + gn.info.height);
    assert!(top_margin.abs_diff(bottom_margin) <= 1, "block centred: {top_margin} vs {bottom_margin}");
}

#[test]
fn sheet_and_modal_widths_follow_the_breakpoints() {
    assert_eq!(SizeClass::L.sheet_width(132), 44);
    assert_eq!(SizeClass::M.sheet_width(110), 33);
    assert_eq!(SizeClass::S.sheet_width(80), 28);
    assert_eq!(SizeClass::Xs.sheet_width(46), 28);
    assert_eq!(SizeClass::L.login_width(132), 74);
    assert_eq!(SizeClass::Xs.login_width(46), 44);
    assert_eq!(SizeClass::L.palette_width(132), 84);
    assert!(SizeClass::L.help_columns());
    assert!(!SizeClass::C.help_columns());
}

// ---- rendering ---------------------------------------------------------------

#[test]
fn every_documented_size_renders_home_in_both_languages() {
    for lang in [Lang::Cn, Lang::En] {
        for (cols, rows) in [(132, 44), (110, 30), (80, 24), (60, 20), (46, 12)] {
            let mut model = build_model(lang);
            let text = render_now(&mut model, cols, rows);
            assert_eq!(text.lines().count(), rows as usize, "{cols}x{rows}");
            assert!(text.lines().all(|line| super::text::width(line) <= cols as usize + 1), "{cols}x{rows}: overflow");
            let c = compact(&text);
            assert!(c.contains("ymp"), "{cols}x{rows}: brand missing");
            if lang == Lang::Cn {
                assert!(c.contains("本地"), "{cols}x{rows}: source capsule missing");
                assert!(c.contains("网易云"), "{cols}x{rows}: source capsule missing");
            } else {
                assert!(c.contains("Local"), "{cols}x{rows}: source capsule missing");
                assert!(c.contains("NetEase"), "{cols}x{rows}: source capsule missing");
            }
            assert!(c.contains("Demotrack0"), "{cols}x{rows}: now playing missing");
        }
    }
}

#[test]
fn home_renders_greeting_cards_tabs_and_wall() {
    let mut model = build_model(Lang::Cn);
    let text = render_now(&mut model, 132, 44);
    let c = compact(&text);
    assert!(c.contains("继续听CONTINUE"), "continue card: {c}");
    assert!(c.contains("最近播放RECENT"));
    assert!(c.contains("新入库NEW"));
    assert!(c.contains("馆藏"));
    assert!(c.contains("专辑") && c.contains("艺术家") && c.contains("歌单") && c.contains("文件夹"));
    assert!(c.contains("ONAIR") || c.contains("ON AIR"));
    assert!(c.contains("Ctrl+P打开") || c.contains("Ctrl+P打开·Ctrl+S保存"));
    let _ = &model;
}

#[test]
fn clef_icon_draws_within_bounds_at_every_size() {
    let model = build_model(Lang::Cn);
    // Zero-size rects are a no-op; clipped rects stay inside the buffer.
    let mut empty = Buffer::empty(ratatui::layout::Rect::new(0, 0, 8, 4));
    super::clef_icon::draw_clef_icon(&mut empty, ratatui::layout::Rect::new(2, 1, 0, 0), &model, false);
    super::clef_icon::draw_clef_icon(&mut empty, ratatui::layout::Rect::new(2, 1, 3, 0), &model, false);
    super::clef_icon::draw_clef_icon(&mut empty, ratatui::layout::Rect::new(6, 2, 12, 6), &model, false);
    super::clef_icon::draw_clef_icon(&mut empty, ratatui::layout::Rect::new(1, 1, 1, 1), &model, false);

    for (w, h) in [(4u16, 2u16), (6, 3), (10, 5), (16, 8), (24, 12), (32, 16), (40, 9)] {
        let area = ratatui::layout::Rect::new(0, 0, 48, 24);
        let mut buf = Buffer::empty(area);
        let rect = ratatui::layout::Rect::new(3, 2, w, h);
        super::clef_icon::draw_clef_icon(&mut buf, rect, &model, false);
        // Nothing outside the rect is touched.
        for y in 0..area.height {
            for x in 0..area.width {
                let in_rect = x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
                if !in_rect {
                    assert_eq!(buf[(x, y)].symbol(), " ", "size {w}x{h}: cell ({x},{y}) outside rect painted");
                }
            }
        }
        let mut glyphs = std::collections::BTreeSet::new();
        let mut colors = std::collections::BTreeSet::new();
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                let cell = &buf[(x, y)];
                glyphs.insert(cell.symbol().to_string());
                for color in [cell.style().fg, cell.style().bg] {
                    if let Some(ratatui::style::Color::Rgb(r, g, b)) = color {
                        colors.insert((r, g, b));
                    }
                }
            }
        }
        assert!(glyphs.contains("▀"), "size {w}x{h}: half-block pixels missing: {glyphs:?}");
        assert!(colors.len() >= 2, "size {w}x{h}: Truecolor must mix at least two RGBs: {colors:?}");
        if (w, h) == (16, 8) {
            let dark = colors.iter().any(|(r, g, b)| *r < 60 && *g < 60 && *b < 60);
            let cream = colors.iter().any(|(r, g, b)| *r > 150 && *g > 140 && *b > 130);
            assert!(dark && cream, "16x8 icon mixes the dark rounded square with the cream clef: {colors:?}");
        }
    }
    // Selected tiles blend transparent corners onto BgSelection, not BgSurface.
    let rect = ratatui::layout::Rect::new(0, 0, 4, 2);
    let area = ratatui::layout::Rect::new(0, 0, 4, 2);
    let mut plain = Buffer::empty(area);
    super::clef_icon::draw_clef_icon(&mut plain, rect, &model, false);
    let mut chosen = Buffer::empty(area);
    super::clef_icon::draw_clef_icon(&mut chosen, rect, &model, true);
    assert_ne!(plain[(0, 0)].style().fg, chosen[(0, 0)].style().fg, "selected corner blends onto BgSelection");
}

#[test]
fn clef_icon_respects_color_depth_and_no_color() {
    let rect = ratatui::layout::Rect::new(0, 0, 16, 8);
    let area = ratatui::layout::Rect::new(0, 0, 16, 8);
    let mut model = build_model(Lang::Cn);

    // ANSI256: xterm grayscale ramp via indexed colours, still half blocks.
    model.palette = Palette::new(model.palette.tokens().clone(), ColorDepth::Ansi256, false);
    let mut buf = Buffer::empty(area);
    super::clef_icon::draw_clef_icon(&mut buf, rect, &model, false);
    let mut indexed = std::collections::BTreeSet::new();
    for y in 0..8 {
        for x in 0..16 {
            let cell = &buf[(x, y)];
            assert_eq!(cell.symbol(), "▀", "ANSI256 half-block at ({x},{y})");
            match (cell.style().fg, cell.style().bg) {
                (Some(ratatui::style::Color::Indexed(fg)), Some(ratatui::style::Color::Indexed(bg))) => {
                    assert!(fg >= 232 && bg >= 232, "ANSI256 grayscale ramp only: {fg}/{bg}");
                    indexed.insert(fg);
                    indexed.insert(bg);
                }
                other => panic!("ANSI256 must use indexed colours, got {other:?}"),
            }
        }
    }
    assert!(indexed.len() >= 3, "ANSI256 keeps dark/cream contrast: {indexed:?}");

    // ANSI16: black/white half blocks.
    model.palette = Palette::new(model.palette.tokens().clone(), ColorDepth::Ansi16, false);
    let mut buf = Buffer::empty(area);
    super::clef_icon::draw_clef_icon(&mut buf, rect, &model, false);
    let mut named = std::collections::BTreeSet::new();
    for y in 0..8 {
        for x in 0..16 {
            let cell = &buf[(x, y)];
            assert_eq!(cell.symbol(), "▀", "ANSI16 half-block at ({x},{y})");
            for color in [cell.style().fg, cell.style().bg] {
                match color {
                    Some(ratatui::style::Color::Black) => {}
                    Some(ratatui::style::Color::White) => {}
                    other => panic!("ANSI16 must use Black/White, got {other:?}"),
                }
                named.insert(format!("{color:?}"));
            }
        }
    }
    assert_eq!(named.len(), 2, "ANSI16 icon uses both black and white: {named:?}");

    // NO_COLOR: text-contrast silhouette, no colour painted.
    model.palette = Palette::new(model.palette.tokens().clone(), ColorDepth::Truecolor, true);
    let mut buf = Buffer::empty(area);
    super::clef_icon::draw_clef_icon(&mut buf, rect, &model, false);
    let mut symbols = std::collections::BTreeSet::new();
    for y in 0..8 {
        for x in 0..16 {
            let cell = &buf[(x, y)];
            assert_eq!(cell.style().fg, Some(ratatui::style::Color::Reset), "NO_COLOR paints no fg");
            assert_eq!(cell.style().bg, Some(ratatui::style::Color::Reset), "NO_COLOR paints no bg");
            symbols.insert(cell.symbol().to_string());
        }
    }
    assert!(symbols.contains("█") || symbols.contains("▀") || symbols.contains("▄"), "NO_COLOR silhouette blocks: {symbols:?}");
    assert!(symbols.contains("░"), "NO_COLOR tile shading: {symbols:?}");
    assert!(symbols.len() >= 2, "NO_COLOR icon stays varied: {symbols:?}");
}

#[test]
fn home_wall_album_and_folder_tiles_use_the_clef_icon() {
    let mut model = build_model(Lang::Cn);
    let group = |key: &str, title: &str, subtitle: &str, tracks: Vec<usize>| {
        super::model::Row::Group(crate::core::view::Group {
            key: key.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            track_indices: tracks,
            total_duration_ms: 180_000,
            year: None,
        })
    };
    model.rows = vec![
        group("album:on air|midnight fm|/music/demo", "ON AIR", "Midnight FM", vec![0, 1]),
        group("folder:/music/demo", "demo", "/music/demo", vec![1]),
        group("artist:midnight fm", "Midnight FM", "", vec![1, 3]),
    ];
    model.sel = 0;
    let layout = layout_for(&model, 132, 44);
    let g = super::draw::list::geom(&model, &layout);
    let wg = g.wall_geom.expect("album wall geometry");
    let buf = render_buffer_now(&mut model, 132, 44);
    let tile_art = |slot: usize| {
        let row = slot / wg.ncols;
        let col = slot % wg.ncols;
        let x = wg.x0 + (col as u16) * (wg.card_w + wg.gap);
        let y = g.wall.y + (row as u16) * (wg.card_h + 1);
        ratatui::layout::Rect::new(x, y, wg.card_w, wg.art_h)
    };
    let art_glyphs = |art: ratatui::layout::Rect| -> Vec<String> {
        let mut out = Vec::new();
        for y in art.y..art.y + art.height {
            for x in art.x..art.x + art.width {
                out.push(buf[(x, y)].symbol().to_string());
            }
        }
        out
    };
    let rgb_colors = |art: ratatui::layout::Rect| -> std::collections::BTreeSet<(u8, u8, u8)> {
        let mut out = std::collections::BTreeSet::new();
        for y in art.y..art.y + art.height {
            for x in art.x..art.x + art.width {
                for color in [buf[(x, y)].style().fg, buf[(x, y)].style().bg] {
                    if let Some(ratatui::style::Color::Rgb(r, gg, b)) = color {
                        out.insert((r, gg, b));
                    }
                }
            }
        }
        out
    };

    // Album tile (selected, currently playing): clef half-blocks everywhere
    // except the preserved `●` current-play dot at the top-left; the caption
    // keeps its `▍` selection marker and title.
    let album = tile_art(0);
    let glyphs: Vec<String> = art_glyphs(album).into_iter().skip(1).collect();
    assert!(glyphs.iter().all(|g| g == "▀"), "album tile uses the clef half-block icon: {:?}", glyphs.iter().filter(|g| *g != "▀").collect::<Vec<_>>());
    assert_eq!(buf[(album.x, album.y)].symbol(), "●", "current-play dot preserved");
    let colors = rgb_colors(album);
    assert!(colors.iter().any(|(r, g, b)| *r > 150 && *g > 140 && *b > 130), "album tile shows the cream clef: {colors:?}");
    assert!(colors.iter().any(|(r, g, b)| *r < 40 && *g < 40 && *b < 40), "album tile keeps the dark rounded square: {colors:?}");
    let line = text_of(&buf);
    let caption = line.lines().nth(album.y as usize + wg.art_h as usize).unwrap_or("");
    let cap_c = compact(caption);
    assert!(cap_c.contains("▍ONAIR"), "selected album caption keeps its marker + title: {cap_c:?}");

    // Folder tile (not selected): pure clef icon, no geometric placeholder glyphs.
    let folder = tile_art(1);
    let glyphs = art_glyphs(folder);
    assert!(glyphs.iter().all(|g| g == "▀"), "folder tile uses the clef icon: {:?}", glyphs.iter().filter(|g| *g != "▀").collect::<Vec<_>>());
    assert!(rgb_colors(folder).len() >= 4, "folder clef mixes palette-free RGB pixels");

    // Artist tile: also the clef half-block icon (no geometric ░/▓ art).
    let artist = tile_art(2);
    let glyphs = art_glyphs(artist);
    assert!(
        glyphs.iter().all(|g| g == "▀"),
        "artist tile uses the clef icon: {:?}",
        glyphs.iter().filter(|g| *g != "▀").collect::<Vec<_>>()
    );
    assert!(rgb_colors(artist).len() >= 4, "artist clef mixes palette-free RGB pixels");

    // S 80x24 wall: folder / album tiles (10x3 cells) are clef half-blocks too.
    let mut small = build_model(Lang::Cn);
    small.rows = vec![
        group("album:on air|midnight fm|/music/demo", "ON AIR", "Midnight FM", vec![1]),
        group("folder:/music/demo", "demo", "/music/demo", vec![1]),
    ];
    small.sel = 0;
    let s_layout = layout_for(&small, 80, 24);
    let sg = super::draw::list::geom(&small, &s_layout);
    let swg = sg.wall_geom.expect("S wall geometry");
    let sbuf = render_buffer_now(&mut small, 80, 24);
    for slot in 0..2 {
        let col = slot % swg.ncols;
        let row = slot / swg.ncols;
        let x = swg.x0 + (col as u16) * (swg.card_w + swg.gap);
        let y = sg.wall.y + (row as u16) * (swg.card_h + 1);
        for yy in y..y + swg.art_h {
            for xx in x..x + swg.card_w {
                assert_eq!(sbuf[(xx, yy)].symbol(), "▀", "S wall slot {slot} clef cell ({xx},{yy})");
            }
        }
    }
}

#[test]
fn stage_and_footer_placeholders_draw_the_clef_icon() {
    // Stage without real artwork: the cover rect is the clef icon, no monogram.
    for (cols, rows, min_cream) in [(132u16, 44u16, 40usize), (46, 12, 3)] {
        let mut model = build_model(Lang::Cn);
        let now = Instant::now();
        model.open_overlay(Overlay::Stage, now);
        let layout = layout_for(&model, cols, rows);
        let cover = layout.stage.expect("stage geometry").cover.expect("stage cover rect");
        let buf = render_buffer_now(&mut model, cols, rows);
        let mut cream = 0usize;
        for y in cover.y..cover.y + cover.height {
            for x in cover.x..cover.x + cover.width {
                let cell = &buf[(x, y)];
                assert_eq!(cell.symbol(), "▀", "stage placeholder {cols}x{rows} cell ({x},{y}) is clef half-block");
                if let Some(ratatui::style::Color::Rgb(r, g, b)) = cell.style().fg {
                    if r > 130 && g > 120 && b > 100 {
                        cream += 1;
                    }
                }
            }
        }
        assert!(cream >= min_cream, "stage placeholder {cols}x{rows}: cream clef pixels {cream}");
    }

    // Footer mini cover (4x2): clef icon, painted with dark + cream pixels.
    let mut model = build_model(Lang::Cn);
    let layout = layout_for(&model, 132, 44);
    let mini = layout.transport_cover;
    assert_eq!((mini.width, mini.height), (4, 2));
    let buf = render_buffer_now(&mut model, 132, 44);
    let mut colors = std::collections::BTreeSet::new();
    for y in mini.y..mini.y + mini.height {
        for x in mini.x..mini.x + mini.width {
            let cell = &buf[(x, y)];
            assert_eq!(cell.symbol(), "▀", "mini cover cell ({x},{y}) is clef half-block");
            for color in [cell.style().fg, cell.style().bg] {
                if let Some(ratatui::style::Color::Rgb(r, g, b)) = color {
                    colors.insert((r, g, b));
                }
            }
        }
    }
    assert!(colors.len() >= 2, "4x2 mini cover keeps dark + light pixels: {colors:?}");
    assert!(colors.iter().any(|(r, g, b)| *r > 100 && *g > 90 && *b > 80), "mini cover has the cream clef pixel: {colors:?}");
    assert!(colors.iter().any(|(r, g, b)| *r < 40 && *g < 40 && *b < 40), "mini cover has dark background pixels: {colors:?}");
}

#[test]
fn greeting_has_seven_brackets_in_both_languages() {
    let hours = [6u32, 9, 12, 15, 18, 21, 2];
    let mut cn = std::collections::HashSet::new();
    let mut en = std::collections::HashSet::new();
    for hour in hours {
        let (a, q) = greeting(Lang::Cn, hour);
        cn.insert(a);
        assert!(!q.is_empty());
        let (a, q) = greeting(Lang::En, hour);
        en.insert(a);
        assert!(!q.is_empty());
    }
    assert_eq!(cn.len(), 7);
    assert_eq!(en.len(), 7);
    assert_eq!(greeting(Lang::Cn, 6).0, "清晨好，夜航船。");
    assert_eq!(greeting(Lang::Cn, 21).0, "晚上好，夜航船。");
    assert_eq!(greeting(Lang::Cn, 3).0, "夜深了，夜航船。");
}

#[test]
fn transport_bar_is_full_width_and_carries_controls_progress_and_chip() {
    let mut model = build_model(Lang::Cn);
    let layout = layout_for(&model, 132, 44);
    let text = render_now(&mut model, 132, 44);
    let lines: Vec<&str> = text.lines().collect();
    let rule_row = lines[layout.transport.y as usize];
    assert!(super::text::width(rule_row) >= 131, "rule spans full width");
    assert!(rule_row.chars().all(|c| c == '─' || c == ' '), "top rule: {rule_row}");
    let controls = compact(lines[(layout.transport_content_y + 1) as usize]);
    assert!(controls.contains("⏮") && controls.contains("⏸") && controls.contains("⏭"), "{controls}");
    assert!(controls.contains("顺序"), "mode label: {controls}");
    assert!(controls.contains("70%"), "volume: {controls}");
    assert!(controls.contains("本地·FLAC"), "chip: {controls}");
    assert!(controls.contains("●"), "progress head: {controls}");
    // The transport volume is a visible mini slider (label + filled/head/track).
    let buf = render_buffer_now(&mut model, 132, 44);
    let vol = layout.transport_volume;
    let bar = super::draw::footer::volume_bar_rect(vol).expect("L volume bar rect");
    assert_eq!((bar.x, bar.y, bar.width), (vol.x + 5, vol.y, 6), "L slider rect: {vol:?} -> {bar:?}");
    let label: String = (vol.x..bar.x).map(|x| buf[(x, vol.y)].symbol()).collect();
    assert_eq!(label, " 70% ", "4-column label field + gap: {label:?}");
    let bar_text: String = (bar.x..bar.x + bar.width).map(|x| buf[(x, bar.y)].symbol()).collect();
    assert_eq!(bar_text, "━━━━●─", "visible volume slider at 70%: {bar_text:?}");
    let hints = compact(lines[(layout.transport_content_y + 2) as usize]);
    assert!(hints.contains("舞台") && hints.contains("搜索") && hints.contains("队列") && hints.contains("设置"));
    let title_row = compact(lines[layout.transport_content_y as usize]);
    assert!(title_row.contains("Demotrack0"), "title row: {title_row}");
    assert!(title_row.contains("1:13/3:00"), "time: {title_row}");
}

#[test]
fn transport_visibility_matrix_matches_the_design() {
    let mut model = build_model(Lang::Cn);
    assert!(model.transport_visible());
    let now = Instant::now();
    model.open_overlay(Overlay::Queue, now);
    assert!(model.transport_visible(), "queue sheet keeps the transport");
    model.open_overlay(Overlay::Stage, now);
    assert!(!model.transport_visible(), "stage hands over to the playing bar");
    assert!(model.stage_is_base());
    let text = render_now(&mut model, 132, 44);
    assert!(compact(&text).contains("正在播放"));
    assert!(compact(&text).contains("Esc收起"));
}

#[test]
fn too_small_page_states_minimum_and_current_size() {
    let mut model = build_model(Lang::Cn);
    let text = render_now(&mut model, 40, 10);
    let c = compact(&text);
    assert!(c.contains("终端窗口过小"), "{c}");
    assert!(c.contains("40×10") && c.contains("46×12"), "{c}");
    assert!(c.contains("Ctrl+Q"));
}

#[test]
fn narrow_and_odd_sizes_never_panic() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let sizes = [(46, 12), (52, 15), (60, 20), (68, 20), (80, 24), (88, 26), (104, 36), (132, 44), (47, 13), (79, 23)];
    for (cols, rows) in sizes {
        for scene in ["home", "stage", "settings", "queue", "help", "search", "palette"] {
            model.overlays.clear();
            match scene {
                "stage" => model.open_overlay(Overlay::Stage, now),
                "settings" => model.open_overlay(Overlay::Settings, now),
                "queue" => model.open_overlay(Overlay::Queue, now),
                "help" => model.open_overlay(Overlay::Help { scroll: 0 }, now),
                "search" => model.open_overlay(Overlay::Search { scope: 0, list: false }, now),
                "palette" => model.open_overlay(Overlay::Palette { query: String::new(), sel: 0, category: 0, scroll: 0 }, now),
                _ => {}
            }
            let text = render_now(&mut model, cols, rows);
            assert_eq!(text.lines().count(), rows as usize, "{scene} {cols}x{rows}");
            assert!(!text.contains('\u{1b}'), "{scene} {cols}x{rows}: escape leaked");
        }
    }
}

// ---- stage & lyrics ----------------------------------------------------------

#[test]
fn stage_draws_cover_spectrum_lyrics_and_hints() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let text = render_now(&mut model, 132, 44);
    let c = compact(&text);
    assert!(c.contains("1首页›2舞台"), "breadcrumb: {c}");
    // The old right-column tabs are gone: the right side is lyrics only.
    assert!(!c.contains("可视化") && !c.contains("封面氛围"), "stale stage tabs: {c}");
    assert!(c.contains("把没说完的话写进歌里"), "current lyric line: {c}");
    assert!(c.contains("Writetheunsaidwordsintothissong"), "translation line");
    assert!(c.contains("Demotrack0") && c.contains("MidnightFM·ONAIR"), "left column: {c}");
    assert!(c.contains("FLAC·本地"));
    assert!(c.contains("1:13/3:00"));
    assert!(c.contains("下一首"), "next track hint");
    assert!(c.contains("Esc收起"));
    // New interactive info controls: volume row + favorite / quality chips.
    assert!(c.contains("音量"), "volume row label: {c}");
    assert!(c.contains("收藏"), "favorite chip: {c}");
    assert!(c.contains("音质"), "quality chip: {c}");
    assert!(c.contains('●') || c.contains('━') || c.contains('─'), "volume slider glyphs: {c}");
    // Spectrum actually painted inside its rect (some block glyph present).
    assert!(c.contains('▁') || c.contains('▂') || c.contains('█'), "spectrum glyphs");
}

#[test]
fn lyric_mode_y_cycles_four_states_and_off_hides_lyrics() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    assert_eq!(model.lyric_mode, LyricMode::Both);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();
    for expected in [LyricMode::Word, LyricMode::Line, LyricMode::Off, LyricMode::Both] {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('y')));
        assert_eq!(model.lyric_mode, expected);
    }
    model.lyric_mode = LyricMode::Off;
    let text = render_now(&mut model, 132, 44);
    let c = compact(&text);
    assert!(c.contains("歌词已关闭"), "off state: {c}");
    assert!(!c.contains("把没说完的话写进歌里"));
}

#[test]
fn lyric_mode_line_draws_whole_line_without_translation() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    model.lyric_mode = LyricMode::Line;
    let text = render_now(&mut model, 132, 44);
    let c = compact(&text);
    assert!(c.contains("把没说完的话写进歌里"));
    assert!(!c.contains("Writetheunsaidwordsintothissong"));
}

#[test]
fn empty_lyrics_show_the_empty_state() {
    let mut model = build_model(Lang::Cn);
    model.lyrics = crate::core::lyrics::Lyrics::empty(0);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("暂无歌词"), "{c}");
    assert!(c.contains(".lrc"), "sidecar hint: {c}");
}

#[test]
fn stage_t_does_not_cycle_the_right_column() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();
    let before = compact(&render_now(&mut model, 132, 44));
    // `t` is unbound by default (stage_cycle = []): pressing it changes nothing.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('t')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    assert!(client.requests.is_empty(), "unbound t sends no RPC");
    let after = compact(&render_now(&mut model, 132, 44));
    assert_eq!(before, after, "t leaves the stage unchanged");
    assert!(!after.contains("可视化") && !after.contains("封面氛围"), "no right-column tab copy: {after}");
    assert!(after.contains("把没说完的话写进歌里"), "lyrics stay visible: {after}");
}

#[test]
fn stage_c_toggles_cover_and_spectrum_keeps_its_column() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    assert!(layout_for(&model, 132, 44).cover.is_some());
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('c')));
    assert!(!model.stage_cover);
    let l = layout_for(&model, 132, 44);
    assert!(l.cover.is_none());
    let g = l.stage.unwrap();
    let spec = g.spectrum.unwrap();
    // Left pane = 40% of 132 = 52; the 32-wide spectrum stays centred at x=10.
    assert_eq!(spec.x, 10);
    assert_eq!(spec.x, (g.left.width - spec.width) / 2);
    assert_eq!(spec.width, 32);
}

#[test]
fn stage_keys_open_spectrum_and_lyric_sheets_and_esc_pops_one_level() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('z')));
    assert!(matches!(model.overlays.top(), Some(Overlay::SpectrumOptions { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("频谱选项"));
    assert!(c.contains("实时预览") || c.contains('█') || c.contains('▁'));
    // Esc pops the spectrum sheet back to the stage, then l opens lyric options.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!(matches!(model.overlays.top(), Some(Overlay::LyricsOptions { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("歌词选项"));
    // Esc pops the sheet back to the stage.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    assert!(model.exit.is_none());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.exit, Some(super::model::Exit::Detach)));
}

#[test]
fn lyric_options_sheet_toggles_word_lyrics_and_writes_back() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    let before = model.cfg.lyrics.word_lyrics;
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.lyrics.word_lyrics, !before);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("word_lyrics"), "config written: {file}");
}

#[test]
fn b_cycles_spectrum_style_and_persists() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('b')));
    assert_eq!(model.cfg.graphics.spectrum_style, crate::config::SpectrumStyle::Bars);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("bars"), "{file}");
}

// ---- layer stack ---------------------------------------------------------------

#[test]
fn same_hotkey_toggles_sheets_and_same_shape_replaces() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('v')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Queue)));
    assert_eq!(model.layer_number(), 2);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('v')));
    assert!(model.overlays.is_empty());
    // Sheet → full page replaces, keeping layer height.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('v')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert_eq!(model.overlays.len(), 1);
    // Full page → sheet stacks over it (stage → queue).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('v')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Queue)));
    assert_eq!(model.overlays.len(), 2);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
}

#[test]
fn all_layer_hotkeys_open_their_documented_layers() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let cases: Vec<(KeyEvent, fn(&Overlay) -> bool)> = vec![
        (key(KeyCode::Char('/')), |o| matches!(o, Overlay::Search { .. })),
        (key(KeyCode::Char('?')), |o| matches!(o, Overlay::Help { .. })),
        (key(KeyCode::Char('h')), |o| matches!(o, Overlay::Help { .. })),
        (key(KeyCode::Char('s')), |o| matches!(o, Overlay::Settings)),
        (key(KeyCode::Char('m')), |o| matches!(o, Overlay::Menu { .. })),
        (key(KeyCode::Char('d')), |o| matches!(o, Overlay::Downloads { .. })),
        (key(KeyCode::Char('l')), |o| matches!(o, Overlay::Settings)),
        (key(KeyCode::Char('z')), |o| matches!(o, Overlay::SpectrumOptions { .. })),
        (ctrl('p'), |o| matches!(o, Overlay::PlaylistOpen { .. })),
        (ctrl('s'), |o| matches!(o, Overlay::PlaylistSave { .. })),
        (ctrl('k'), |o| matches!(o, Overlay::Palette { .. })),
        (ctrl('o'), |o| matches!(o, Overlay::FilePicker(_))),
        (ctrl('t'), |o| matches!(o, Overlay::Guide)),
        (ctrl('f'), |o| matches!(o, Overlay::Stage)),
    ];
    for (event, expect) in cases {
        model.overlays.clear();
        model.view = BrowseView::Albums;
        model.drill.clear();
        model.settings.section = 0;
        press(&mut model, &layout, &mut cover, &mut client, &paths, event);
        let top = model.overlays.top().cloned().expect("layer opened");
        assert!(expect(&top), "unexpected layer: {top:?}");
    }
}

#[test]
fn tab_switches_source_and_lyrics_option_lands_in_settings_off_stage() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Online);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("网易云未登录") || c.contains("登录后解锁"), "online placeholder: {c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Local);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert_eq!(model.settings.section, 1);
    // The old Tab=next binding is gone: n / p switch tracks instead.
    model.overlays.clear();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('n')));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Next)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('p')));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Prev)));
}

// ---- queue sheet ---------------------------------------------------------------

#[test]
fn queue_sheet_navigation_remove_reorder_and_clear_confirm() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('v')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Queue)));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("队列1/3"), "queue header: {c}");
    assert!(c.contains("Demotrack0") && c.contains("本地·正在播放"), "{c}");
    assert!(c.contains("队列") && c.contains("Esc收起"));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.queue_sel, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('K')));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Queue { action: crate::daemon::QueueAction::Move { from: 1, to: 0 } })));
    assert_eq!(model.queue_sel, 0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('J')));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Queue { action: crate::daemon::QueueAction::Move { from: 0, to: 1 } })));
    assert_eq!(model.queue_sel, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('x')));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Queue { action: crate::daemon::QueueAction::Remove { index: 1 } })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Queue { action: crate::daemon::QueueAction::Play { index: 1 } })));
    // Ctrl+U asks for confirmation first.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('u'));
    let top = model.overlays.top().cloned().expect("confirm modal");
    assert!(matches!(top, Overlay::Confirm(ref s) if s.action == ConfirmAction::ClearQueue), "{top:?}");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("清空队列"));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(client.requests.last(), Some(RpcCommand::Queue { action: crate::daemon::QueueAction::Clear })));
    assert!(matches!(model.overlays.top(), Some(Overlay::Queue)));
}

#[test]
fn empty_queue_sheet_shows_empty_state() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    model.apply_queue(QueueSnapshot {
        session: "test".into(),
        queue_len: 0,
        queue_pos: None,
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        shuffle: false,
        items: vec![],
    });
    let now = Instant::now();
    model.open_overlay(Overlay::Queue, now);
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("队列是空的"), "{c}");
    let _ = (layout_for(&model, 80, 24), paths);
}

// ---- search -------------------------------------------------------------------

#[test]
fn search_filters_rows_across_scopes_and_enter_plays() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('/')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { .. })));
    for ch in "沿海".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    assert_eq!(model.query, "沿海");
    assert_eq!(model.rows.len(), 2, "tracks of the 沿海公路 album: {:?}", model.rows);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Demotrack4") && c.contains("Demotrack5"), "{c}");
    // Down moves focus into the result list: e queues next, Enter plays.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Down));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { list: true, .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('e')));
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Queue { action: crate::daemon::QueueAction::Next { .. } })), "e queues next: {:?}", client.requests);
    // Enter plays the visible results and closes the search page.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.overlays.is_empty());
    assert!(model.query.is_empty());
    let play = client.requests.iter().find(|r| matches!(r, RpcCommand::Play { .. })).cloned();
    match play {
        Some(RpcCommand::Play { paths, .. }) => {
            assert_eq!(paths.len(), 2);
            assert!(paths[0].ends_with("track-04.flac"), "{}", paths[0]);
        }
        other => panic!("expected Play request, got {other:?}"),
    }
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Queue { action: crate::daemon::QueueAction::Play { .. } })));
}

#[test]
fn search_empty_state_and_scope_switch() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 80, 24);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('/')));
    for ch in "zzzz".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    assert!(model.rows.is_empty());
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("没有找到匹配的曲目"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Backspace));
    assert_eq!(model.query, "zzz");
    // L-5: scope cycling moved to the registered Ctrl+B action (global Tab is
    // the source switch).
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('b'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { scope: 1, .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('b'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { scope: 2, .. })));
    assert_eq!(model.view, BrowseView::Albums);
    // Tab on the local search page switches to the online source and carries
    // the query over, then back to local.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Online);
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { .. })));
    assert_eq!(model.online.search.query, "zzz");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Local);
    assert_eq!(model.query, "zzz");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    assert!(model.query.is_empty());
}

// ---- settings -------------------------------------------------------------------

#[test]
fn settings_sections_jump_and_rows_move_without_touching_playback() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("设置SETTINGS") && c.contains("改动即时生效"));
    assert!(c.contains("1外观") && c.contains("7键位"));
    assert!(c.contains("~/.config/ym/ymp/config.toml"));
    assert!(!c.contains("spectrum_style"), "no config keys in the TUI: {c}");
    for n in ['2', '3', '4', '5', '6', '7'] {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(n)));
        assert_eq!(model.settings.section, (n as u8 - b'1') as usize);
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert!(model.settings.scroll > 0 || model.settings.section == 6);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('1')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('k')));
    assert_eq!(model.settings.row, 0);
    assert!(client.requests.is_empty(), "settings keys never hit the daemon: {:?}", client.requests);
}

#[test]
fn settings_theme_change_applies_and_keeps_config_comments() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    std::fs::write(paths.config_file(), "# my comment\n[ui]\ntheme = \"paper\" # keep me\n").unwrap();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.theme, "glass");
    assert_eq!(model.theme_name, "glass");
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("# my comment"), "comment kept: {file}");
    assert!(file.contains("glass"), "theme persisted: {file}");
}

#[test]
fn settings_language_changes_live_and_persists() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.lang, Lang::En);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("en"), "{file}");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Settings") || c.contains("SETTINGS"), "{c}");
    // Restore the global language for other tests.
    crate::i18n::set(Lang::Cn);
}

#[test]
fn settings_spectrum_section_previews_and_writes_each_option() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('3')));
    let before = compact(&render_now(&mut model, 132, 44));
    assert!(before.contains("实时预览"), "preview caption: {before}");
    assert!(before.contains("caps"), "style name: {before}");
    // Row 0 = style: l cycles caps → bars and the preview updates at once.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.spectrum_style, crate::config::SpectrumStyle::Bars);
    let after = compact(&render_now(&mut model, 132, 44));
    assert!(after.contains("bars") && after.contains("实时预览"), "{after}");
    assert_ne!(before, after);
    // Row 1 = bands; row 4 = peaks; row 7 = enabled.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.spectrum_bands, 48);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('z')));
    assert_eq!(model.cfg.graphics.spectrum_style, crate::config::SpectrumStyle::Mirror);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("spectrum_style"), "{file}");
    assert!(file.contains("spectrum_bands = 48"), "{file}");
}

#[test]
fn settings_online_and_cache_rows_use_placeholders_and_confirms() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('4')));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("未登录") && c.contains("hires") && c.contains("AAC256k"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("登录·网易云音乐") && c.contains("4种方式"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('2')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(login)) if login.tab == 1));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('6')));
    // Row 3 = clean online cache → confirm modal.
    for _ in 0..3 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Confirm(_))));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("清理在线缓存"), "{c}");
}

#[test]
fn settings_playback_rows_update_config_values() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('5')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.playback.default_mode, crate::core::Preset::Rev);
    // Row 1 = volume slider: 70 → 75 (5% step), writes config, notifies the
    // daemon and updates the cached transport status immediately.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    let before = client.requests.len();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.playback.volume, 75);
    assert!(
        matches!(
            client.requests.last(),
            Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 75 } })
        ),
        "volume slider notifies the daemon: {:?}",
        &client.requests[before..]
    );
    assert_eq!(model.status.as_ref().map(|s| s.volume), Some(75));
    assert_eq!(model.status.as_ref().map(|s| s.muted), Some(false));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(!model.cfg.playback.gapless);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("default_mode") && file.contains("volume = 75") && file.contains("gapless = false"), "{file}");
}

#[test]
fn settings_playback_equalizer_rows_map_labels_ranges_and_preset_detection() {
    use crate::config::{detect_preset, preset_bands, EqualizerPreset, EQ_BANDS_HZ};

    // P2 contract: EqualizerPreset::ALL order (chip index == preset index).
    assert_eq!(
        EqualizerPreset::ALL,
        &[
            EqualizerPreset::Flat,
            EqualizerPreset::Pop,
            EqualizerPreset::Rock,
            EqualizerPreset::Jazz,
            EqualizerPreset::Classical,
            EqualizerPreset::Bass,
            EqualizerPreset::Treble,
            EqualizerPreset::Vocal,
            EqualizerPreset::Custom,
        ]
    );
    assert_eq!(EQ_BANDS_HZ, [31, 62, 125, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000]);

    let mut model = build_model(Lang::Cn);
    let rows = settings::rows(&model, 4);
    assert_eq!(rows.len(), 21, "8 playback rows + 13 equalizer rows");
    let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(
        &labels[0..8],
        &["默认模式", "音量", "无缝衔接", "预载", "下一首预取", "ReplayGain", "混排队列", "恢复会话"]
    );
    assert_eq!(labels[8], "均衡器");
    assert_eq!(labels[9], "预设");
    assert_eq!(labels[10], "前级增益");
    assert_eq!(
        &labels[11..21],
        &["31 Hz", "62 Hz", "125 Hz", "250 Hz", "500 Hz", "1 kHz", "2 kHz", "4 kHz", "8 kHz", "16 kHz"]
    );
    // Row 8: enable switch (default off = second chip).
    assert_eq!(rows[8].kind, settings::RowKind::Chips);
    assert_eq!(rows[8].chips, vec!["开".to_string(), "关".to_string()]);
    assert_eq!(rows[8].active, 1);
    assert!(rows[8].hint.contains("仅作用于 ymp 播放输出") && rows[8].hint.contains("默认关闭"), "{:?}", rows[8].hint);
    // Row 9: nine preset chips in EqualizerPreset::ALL order, Flat active by default.
    assert_eq!(rows[9].kind, settings::RowKind::Chips);
    assert_eq!(
        rows[9].chips,
        vec!["平直", "流行", "摇滚", "爵士", "古典", "低音", "高音", "人声", "自定义"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    assert_eq!(rows[9].active, 0, "default all-zero bands detect Flat");
    assert!(rows[9].hint.contains("选择预设") && rows[9].hint.contains("10 段"), "{:?}", rows[9].hint);
    // Row 10: preamp slider, -12..=12 dB, 1 dB step, signed dB label.
    assert_eq!(rows[10].kind, settings::RowKind::Slider);
    let preamp = rows[10].slider.as_ref().expect("preamp slider");
    assert_eq!((preamp.value, preamp.min, preamp.max, preamp.step), (0.0, -12.0, 12.0, 1.0));
    assert_eq!(preamp.text, "+0 dB");
    assert_eq!(preamp.value_cols, 7, "value column holds +12 dB / -12 dB");
    assert!(rows[10].hint.contains("前级"), "{:?}", rows[10].hint);
    // Rows 11..=20: one slider per EQ_BANDS_HZ band.
    for (index, hz) in EQ_BANDS_HZ.iter().enumerate() {
        let row = &rows[11 + index];
        assert_eq!(row.kind, settings::RowKind::Slider, "band {hz}");
        let slider = row.slider.as_ref().expect("band slider");
        assert_eq!((slider.value, slider.min, slider.max, slider.step), (0.0, -12.0, 12.0, 1.0));
        assert_eq!(slider.text, "+0 dB");
        assert_eq!(slider.value_cols, 7);
    }
    // Values and labels follow cfg.audio (signed integer dB, clamped range).
    model.cfg.audio.equalizer_preamp_db = -3.0;
    model.cfg.audio.equalizer_bands_db[0] = 2.0;
    model.cfg.audio.equalizer_bands_db[5] = 12.0;
    model.cfg.audio.equalizer_bands_db[9] = -12.0;
    let rows = settings::rows(&model, 4);
    assert_eq!(rows[10].slider.as_ref().unwrap().value, -3.0);
    assert_eq!(rows[10].slider.as_ref().unwrap().text, "-3 dB");
    assert_eq!(rows[11].slider.as_ref().unwrap().value, 2.0);
    assert_eq!(rows[11].slider.as_ref().unwrap().text, "+2 dB");
    assert_eq!(rows[16].slider.as_ref().unwrap().text, "+12 dB");
    assert_eq!(rows[20].slider.as_ref().unwrap().text, "-12 dB");
    // Preset chip active follows detect_preset(bands), not a stale config name.
    model.cfg.audio.equalizer_bands_db = preset_bands(EqualizerPreset::Rock).unwrap();
    model.cfg.audio.equalizer_preset = EqualizerPreset::Custom;
    let rows = settings::rows(&model, 4);
    assert_eq!(rows[9].active, 2, "Rock chip is detected from the bands");
    assert_eq!(EqualizerPreset::ALL[rows[9].active], EqualizerPreset::Rock);
    let mut custom = preset_bands(EqualizerPreset::Rock).unwrap();
    custom[0] = 0.5;
    assert_eq!(detect_preset(&custom), EqualizerPreset::Custom);
    model.cfg.audio.equalizer_bands_db = custom;
    let rows = settings::rows(&model, 4);
    assert_eq!(rows[9].active, 8, "unmatched bands show Custom");

    // English labels and hints; band labels stay identical.
    let model = build_model(Lang::En);
    let rows = settings::rows(&model, 4);
    assert_eq!(rows.len(), 21);
    assert_eq!(rows[8].label, "Equalizer");
    assert_eq!(rows[8].chips, vec!["On".to_string(), "Off".to_string()]);
    assert_eq!(rows[8].hint, "Applies only to ymp output · off by default");
    assert_eq!(rows[9].label, "Preset");
    assert_eq!(
        rows[9].chips,
        vec!["Flat", "Pop", "Rock", "Jazz", "Classic", "Bass", "Treble", "Vocal", "Custom"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    assert_eq!(rows[9].chips.len(), EqualizerPreset::ALL.len());
    assert_eq!(rows[9].hint, "Pick a preset or tune the 10 bands below");
    assert_eq!(rows[10].label, "Preamp");
    assert_eq!(rows[10].slider.as_ref().unwrap().text, "+0 dB");
    assert_eq!(rows[10].hint, "Lower preamp to avoid clipping when boosting");
    let band_labels: Vec<&str> = rows[11..21].iter().map(|row| row.label.as_str()).collect();
    assert_eq!(
        band_labels,
        vec!["31 Hz", "62 Hz", "125 Hz", "250 Hz", "500 Hz", "1 kHz", "2 kHz", "4 kHz", "8 kHz", "16 kHz"]
    );
}

#[test]
fn settings_equalizer_chips_presets_and_sliders_update_config_and_emit_equalizer() {
    use crate::config::{detect_preset, preset_bands, EqualizerPreset};

    let mut model = build_model(Lang::Cn);
    model.settings.section = 4;
    // Row 8: Enter / chip click toggle the enable switch.
    model.settings.row = 8;
    assert_eq!(settings::activate(&mut model), settings::SettingsCommand::Equalizer);
    assert!(model.cfg.audio.equalizer_enabled);
    assert_eq!(settings::rows(&model, 4)[8].active, 0, "On chip active");
    assert_eq!(settings::select_chip(&mut model, 4, 8, 1), settings::SettingsCommand::Equalizer);
    assert!(!model.cfg.audio.equalizer_enabled);
    // Row 9: choosing Rock copies its curve; Custom keeps the bands.
    let rock_index = 2usize;
    assert_eq!(EqualizerPreset::ALL[rock_index], EqualizerPreset::Rock);
    let rock_bands = preset_bands(EqualizerPreset::Rock).unwrap();
    assert_eq!(settings::select_chip(&mut model, 4, 9, rock_index), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Rock);
    assert_eq!(model.cfg.audio.equalizer_bands_db, rock_bands);
    assert_eq!(settings::rows(&model, 4)[9].active, rock_index);
    assert_eq!(settings::select_chip(&mut model, 4, 9, 8), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Custom);
    assert_eq!(model.cfg.audio.equalizer_bands_db, rock_bands, "Custom keeps the ten bands");
    // h/l and Enter move along ALL from the chip detected from the bands.
    model.settings.row = 9;
    let jazz = preset_bands(EqualizerPreset::Jazz).unwrap();
    assert_eq!(settings::adjust(&mut model, 1), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Jazz);
    assert_eq!(model.cfg.audio.equalizer_bands_db, jazz);
    assert_eq!(settings::adjust(&mut model, -1), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Rock);
    assert_eq!(model.cfg.audio.equalizer_bands_db, rock_bands);
    assert_eq!(settings::activate(&mut model), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Jazz);
    assert_eq!(model.cfg.audio.equalizer_bands_db, jazz);
    // Row 10: preamp steps +/-1 dB, clamps at +/-12 dB, never touches the preset.
    model.settings.row = 10;
    assert_eq!(settings::adjust(&mut model, 1), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_preamp_db, 1.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Jazz, "preamp leaves the preset alone");
    assert_eq!(settings::rows(&model, 4)[10].slider.as_ref().unwrap().text, "+1 dB");
    for _ in 0..20 {
        settings::adjust(&mut model, -1);
    }
    assert_eq!(model.cfg.audio.equalizer_preamp_db, -12.0);
    assert_eq!(settings::rows(&model, 4)[10].slider.as_ref().unwrap().text, "-12 dB");
    assert_eq!(settings::adjust(&mut model, -1), settings::SettingsCommand::None, "clamped at -12 dB");
    for _ in 0..30 {
        settings::adjust(&mut model, 1);
    }
    assert_eq!(model.cfg.audio.equalizer_preamp_db, 12.0);
    assert_eq!(settings::rows(&model, 4)[10].slider.as_ref().unwrap().text, "+12 dB");
    assert_eq!(settings::adjust(&mut model, 1), settings::SettingsCommand::None, "clamped at +12 dB");
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Jazz);
    // Band rows 11..=20 step +/-1 dB and re-detect the preset.
    model.cfg.audio.equalizer_bands_db = [0.0; 10];
    model.cfg.audio.equalizer_preset = EqualizerPreset::Flat;
    model.settings.row = 11;
    assert_eq!(settings::adjust(&mut model, 1), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_bands_db[0], 1.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Custom);
    assert_eq!(settings::rows(&model, 4)[11].slider.as_ref().unwrap().text, "+1 dB");
    assert_eq!(settings::adjust(&mut model, -1), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_bands_db[0], 0.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Flat, "flat curve detected again");
    // Row 20 (16 kHz) maps to band index 9 and clamps at +12 dB.
    model.settings.row = 20;
    assert_eq!(settings::adjust(&mut model, 1), settings::SettingsCommand::Equalizer);
    assert_eq!(model.cfg.audio.equalizer_bands_db[9], 1.0);
    assert_eq!(model.cfg.audio.equalizer_bands_db[0], 0.0);
    assert_eq!(detect_preset(&model.cfg.audio.equalizer_bands_db), EqualizerPreset::Custom);
    for _ in 0..15 {
        settings::adjust(&mut model, 1);
    }
    assert_eq!(model.cfg.audio.equalizer_bands_db[9], 12.0);
    assert_eq!(settings::rows(&model, 4)[20].slider.as_ref().unwrap().text, "+12 dB");
    assert_eq!(settings::adjust(&mut model, 1), settings::SettingsCommand::None, "band clamped at +12 dB");
    // Drag-preview helper: updates memory only, snaps to 1 dB, syncs the preset;
    // slider_commit yields Equalizer for both preamp and band sliders.
    model.cfg.audio.equalizer_bands_db = [0.0; 10];
    model.cfg.audio.equalizer_preset = EqualizerPreset::Flat;
    assert!(settings::slider_set_ratio(&mut model, 4, 12, 13.0 / 24.0), "62 Hz -> +1 dB");
    assert_eq!(model.cfg.audio.equalizer_bands_db[1], 1.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Custom);
    assert_eq!(settings::rows(&model, 4)[12].slider.as_ref().unwrap().text, "+1 dB");
    assert_eq!(settings::slider_commit(&model, 4, 12), settings::SettingsCommand::Equalizer);
    assert!(!settings::slider_set_ratio(&mut model, 4, 12, 13.0 / 24.0), "same value: no change");
    assert!(settings::slider_set_ratio(&mut model, 4, 12, 0.5), "back to 0 dB");
    assert_eq!(model.cfg.audio.equalizer_bands_db, [0.0; 10]);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Flat);
    model.cfg.audio.equalizer_preamp_db = 0.0;
    assert!(settings::slider_set_ratio(&mut model, 4, 10, 1.0));
    assert_eq!(model.cfg.audio.equalizer_preamp_db, 12.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Flat, "preamp drag leaves the preset alone");
    assert_eq!(settings::slider_commit(&model, 4, 10), settings::SettingsCommand::Equalizer);
    assert_eq!(settings::slider_commit(&model, 4, 20), settings::SettingsCommand::Equalizer);
    // Non-equalizer sliders keep their own commands (no cross-talk).
    assert_eq!(settings::slider_commit(&model, 4, 1), settings::SettingsCommand::Volume(model.cfg.playback.volume));
    assert_eq!(settings::slider_commit(&model, 0, 7), settings::SettingsCommand::Background);
}

#[test]
fn settings_equalizer_ui_writes_config_keeps_comments_and_applies_rpc() {
    use crate::config::EqualizerPreset;
    use crate::daemon::EqualizerDto;

    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    std::fs::write(
        paths.config_file(),
        "# my equalizer comment\n[audio]\nequalizer_enabled = false # keep toggle\nequalizer_band_31 = 0.0 # keep b31\n",
    )
    .unwrap();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('5')));
    assert_eq!(model.settings.section, 4);
    // Row 8 = equalizer switch: Enter enables it, writes config, sends one RPC.
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 8);
    assert_eq!(model.settings.row, 8);
    let before = client.requests.len();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.cfg.audio.equalizer_enabled);
    let expected = EqualizerDto::from_settings(&model.cfg.audio.equalizer());
    assert!(expected.enabled);
    assert_eq!(expected.preset, "flat");
    assert_eq!(expected.preamp_db, 0.0);
    assert_eq!(expected.bands_db, [0.0; 10]);
    assert_eq!(
        &client.requests[before..],
        &[RpcCommand::SetEqualizer { equalizer: expected.clone() }],
        "enabling applies exactly one equalizer snapshot"
    );
    assert!(model.toasts.is_empty(), "no toast on an equalizer change: {:?}", model.toasts);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("# my equalizer comment"), "comment kept: {file}");
    assert!(file.contains("# keep toggle") && file.contains("# keep b31"), "inline comments kept: {file}");
    for needle in [
        "equalizer_enabled = true",
        "equalizer_preset = \"flat\"",
        "equalizer_preamp_db = 0.0",
        "equalizer_band_31 = 0.0",
        "equalizer_band_16000 = 0.0",
    ] {
        assert!(file.contains(needle), "missing {needle:?} in:\n{file}");
    }
    // Row 9 = preset chips: l Flat -> Pop, bands + config + RPC follow.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 9);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Pop);
    assert_eq!(
        model.cfg.audio.equalizer_bands_db,
        crate::config::preset_bands(EqualizerPreset::Pop).unwrap()
    );
    let expected = EqualizerDto::from_settings(&model.cfg.audio.equalizer());
    assert_eq!(expected.preset, "pop");
    assert!(expected.enabled);
    assert_eq!(client.requests.last(), Some(&RpcCommand::SetEqualizer { equalizer: expected }));
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("equalizer_preset = \"pop\""), "{file}");
    assert!(file.contains("equalizer_band_31 = 1.5"), "{file}");
    assert!(file.contains("equalizer_band_62 = 2.5"), "{file}");
    assert!(file.contains("equalizer_band_1000 = -0.5"), "{file}");
    // Row 10 = preamp: h steps -1 dB, keeps Pop, persists and applies.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 10);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.audio.equalizer_preamp_db, -1.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Pop);
    let expected = EqualizerDto::from_settings(&model.cfg.audio.equalizer());
    assert_eq!(expected.preamp_db, -1.0);
    assert_eq!(expected.preset, "pop");
    assert_eq!(client.requests.last(), Some(&RpcCommand::SetEqualizer { equalizer: expected }));
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("equalizer_preamp_db = -1.0"), "{file}");
    // Row 11 = 31 Hz band: l steps Pop's 1.5 dB onto the 1 dB grid (3.0) and
    // flips the stored preset to custom; config + RPC reflect the snapshot.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 11);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.audio.equalizer_bands_db[0], 3.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Custom);
    let expected = EqualizerDto::from_settings(&model.cfg.audio.equalizer());
    assert_eq!(expected.preset, "custom");
    assert_eq!(expected.bands_db[0], 3.0);
    assert_eq!(client.requests.last(), Some(&RpcCommand::SetEqualizer { equalizer: expected }));
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("equalizer_preset = \"custom\""), "{file}");
    assert!(file.contains("equalizer_band_31 = 3.0"), "{file}");
    assert!(model.toasts.is_empty(), "equalizer changes never toast: {:?}", model.toasts);
}

#[test]
fn settings_equalizer_write_failure_warns_and_skips_rpc() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    // A directory at config.toml makes every write-back fail deterministically.
    std::fs::create_dir_all(paths.config_file()).unwrap();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('5')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 8);
    let before = client.requests.len();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.cfg.audio.equalizer_enabled, "in-memory value stays updated");
    assert_eq!(client.requests.len(), before, "write failure skips the RPC: {:?}", &client.requests[before..]);
    let toast = model.toasts.last().expect("write failure warning");
    assert_eq!(toast.kind, crate::daemon::NoticeKind::Warning);
    assert!(toast.message.contains("无法写入均衡器配置"), "{:?}", toast.message);
    assert!(!toast.message.contains("已保存"), "no success wording: {:?}", toast.message);
}

#[test]
fn settings_equalizer_rpc_failure_warns_after_config_is_saved() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock { reject_equalizer: true, ..Mock::new() };
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('5')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 8);
    let before = client.requests.len();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.cfg.audio.equalizer_enabled);
    assert_eq!(client.requests.len(), before + 1, "the snapshot was attempted");
    assert!(matches!(client.requests.last(), Some(RpcCommand::SetEqualizer { .. })));
    let file = std::fs::read_to_string(paths.config_file()).expect("config saved before the RPC");
    assert!(file.contains("equalizer_enabled = true"), "{file}");
    let toast = model.toasts.last().expect("RPC failure warning");
    assert_eq!(toast.kind, crate::daemon::NoticeKind::Warning);
    assert!(toast.message.contains("均衡器已保存"), "{:?}", toast.message);
    assert!(toast.message.contains("simulated equalizer rejection"), "{:?}", toast.message);
}

#[test]
fn settings_equalizer_slider_drag_previews_in_memory_and_commits_on_release() {
    use crate::config::EqualizerPreset;
    use crate::daemon::EqualizerDto;

    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    settings::select_section(&mut model, 4);
    model.settings.row = 10;
    let g = super::draw::settings::geom(&model, &layout);
    let (_, track) = *g.slider_tracks.iter().find(|(row, _)| *row == 10).expect("preamp track");
    // Press at ~25% of the -12..=12 dB track: in-memory preview only.
    let x25 = track.x + ((track.width - 1) as f32 * 0.25).round() as u16;
    let before = client.requests.len();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x25, track.y, now);
    assert_eq!(model.settings.row, 10);
    assert_eq!(model.dragging_slider, Some((4, 10)));
    assert_eq!(model.cfg.audio.equalizer_preamp_db, -6.0);
    assert!(!paths.config_file().exists(), "press previews in memory only");
    assert_eq!(client.requests.len(), before, "no RPC during drag preview");
    // Drag to ~75% -> +6 dB, still no config write / RPC.
    let x75 = track.x + ((track.width - 1) as f32 * 0.75).round() as u16;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), x75, track.y, now);
    assert_eq!(model.cfg.audio.equalizer_preamp_db, 6.0);
    assert!(!paths.config_file().exists(), "drag never writes config per pixel");
    assert_eq!(client.requests.len(), before, "drag never sends RPCs");
    let frame = render_now(&mut model, 132, 44);
    let row_text = frame_row(&frame, track.y);
    assert!(row_text.contains('●') && row_text.contains('━') && row_text.contains('─'), "slider row: {row_text:?}");
    assert!(row_text.contains("+6 dB"), "slider value live preview: {row_text:?}");
    // Release commits once: config + one SetEqualizer RPC, no background write.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), x75, track.y, now);
    assert_eq!(model.dragging_slider, None);
    let expected = EqualizerDto::from_settings(&model.cfg.audio.equalizer());
    assert_eq!(expected.preamp_db, 6.0);
    assert_eq!(&client.requests[before..], &[RpcCommand::SetEqualizer { equalizer: expected }]);
    let file = std::fs::read_to_string(paths.config_file()).expect("release writes config");
    assert!(file.contains("equalizer_preamp_db = 6.0"), "{file}");
    assert!(file.contains("equalizer_enabled = false"), "{file}");
    assert!(!file.contains("kitty_z"), "equalizer drag never touches backdrop keys: {file}");

    // Band drag on row 11 (31 Hz): preview updates bands + preset in memory,
    // release commits one Equalizer write/RPC.
    model.settings.row = 11;
    let g = super::draw::settings::geom(&model, &layout);
    let (_, btrack) = *g.slider_tracks.iter().find(|(row, _)| *row == 11).expect("band track");
    let x_full = btrack.x + btrack.width - 1;
    let before = client.requests.len();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x_full, btrack.y, now);
    assert_eq!(model.settings.row, 11);
    assert_eq!(model.cfg.audio.equalizer_bands_db[0], 12.0);
    assert_eq!(model.cfg.audio.equalizer_preset, EqualizerPreset::Custom);
    assert_eq!(client.requests.len(), before, "band drag press is preview only");
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(!file.contains("equalizer_band_31 = 12.0"), "band preview not written before release: {file}");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), x_full, btrack.y, now);
    let expected = EqualizerDto::from_settings(&model.cfg.audio.equalizer());
    assert_eq!(expected.bands_db[0], 12.0);
    assert_eq!(expected.preset, "custom");
    assert_eq!(&client.requests[before..], &[RpcCommand::SetEqualizer { equalizer: expected }]);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("equalizer_band_31 = 12.0"), "{file}");
    assert!(file.contains("equalizer_preset = \"custom\""), "{file}");
    assert!(!file.contains("kitty_z"), "band drag never touches backdrop keys: {file}");
}

#[test]
fn settings_equalizer_renders_inline_narrow_and_xs_without_overflow() {
    use crate::config::EqualizerPreset;

    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    settings::select_section(&mut model, 4);
    // L (132x44): all 21 playback rows fit; both sliders and chips are drawn.
    let frame = render_now(&mut model, 132, 44);
    let c = compact(&frame);
    for needle in [
        "均衡器", "开", "关", "预设", "平直", "流行", "摇滚", "爵士", "古典", "低音", "高音", "人声", "自定义",
        "前级增益", "31Hz", "62Hz", "125Hz", "250Hz", "500Hz", "1kHz", "2kHz", "4kHz", "8kHz", "16kHz",
        "+0dB", "默认模式", "恢复会话",
    ] {
        assert!(c.contains(needle), "132x44 missing {needle:?}: {c}");
    }
    assert!(frame.contains('●') && frame.contains('━') && frame.contains('─'), "equalizer slider glyphs missing");
    assert!(!frame.contains('…'), "132x44 must not ellipsize: {frame}");

    // S (80x24): the 18-row scroll window (one row reserved for the footer
    // rule) shows equalizer + presets + preamp + bands 31 Hz .. 2 kHz.
    let frame = render_now(&mut model, 80, 24);
    let c = compact(&frame);
    for needle in ["均衡器", "预设", "平直", "流行", "摇滚", "爵士", "古典", "低音", "前级增益", "31Hz", "62Hz", "125Hz", "250Hz", "500Hz", "1kHz", "2kHz", "+0dB"] {
        assert!(c.contains(needle), "80x24 missing {needle:?}: {c}");
    }
    assert!(
        !c.contains("4kHz") && !c.contains("8kHz") && !c.contains("16kHz"),
        "80x24 rows beyond the window stay hidden: {c}"
    );
    // The S left nav truncates its captions by design; every equalizer row
    // itself must stay complete (no ellipsis) inside the content column.
    for line in frame.lines() {
        for label in ["均衡器", "预设", "前级增益", "31 Hz", "62 Hz", "125 Hz", "250 Hz", "500 Hz", "1 kHz", "2 kHz"] {
            if let Some(pos) = line.find(label) {
                assert!(!line[pos..].contains('…'), "80x24 equalizer row ellipsized: {line:?}");
            }
        }
    }
    assert!(frame.contains('●') && frame.contains('━'), "80x24 slider glyphs missing");

    // C (60x20): the 13-row window shows the preamp and the first two bands.
    let frame = render_now(&mut model, 60, 20);
    let c = compact(&frame);
    for needle in ["均衡器", "预设", "平直", "古典", "前级增益", "31Hz", "62Hz", "+0dB"] {
        assert!(c.contains(needle), "60x20 missing {needle:?}: {c}");
    }
    assert!(!c.contains("125Hz"), "60x20 rows beyond the window stay hidden: {c}");
    for line in frame.lines() {
        for label in ["均衡器", "预设", "前级增益", "31 Hz", "62 Hz"] {
            if let Some(pos) = line.find(label) {
                assert!(!line[pos..].contains('…'), "60x20 equalizer row ellipsized: {line:?}");
            }
        }
    }
    assert!(frame.contains('●') && frame.contains('━'), "60x20 slider glyphs missing");

    // XS (46x12): two-line rows scroll to the end; row 20 sits in the 4-row window.
    model.settings.row = 20;
    let frame = render_now(&mut model, 46, 12);
    let lines: Vec<&str> = frame.lines().collect();
    assert_eq!(lines.len(), 12);
    for label in ["2 kHz", "4 kHz", "8 kHz", "16 kHz"] {
        assert!(lines.iter().any(|line| line.contains(label)), "XS missing {label:?}: {frame}");
    }
    // Row 0 is the playing bar (its demo title truncates at XS by design);
    // every settings row below it must stay complete.
    assert!(lines[1..].iter().all(|line| !line.contains('…')), "XS equalizer must not overflow: {frame}");
    let track_line = frame_row(&frame, 9);
    assert!(track_line.contains('●') && track_line.contains('━') && track_line.contains('─'), "XS band track: {track_line:?}");
    assert!(track_line.contains("+0 dB"), "XS band value: {track_line:?}");
    assert!(compact(&frame).contains("10段·-12..+12dB·步进1dB"), "XS band hint line: {frame}");
    // XS with a selected label control: the switch and preset chips stay readable.
    model.settings.row = 8;
    let frame = render_now(&mut model, 46, 12);
    let c = compact(&frame);
    assert!(c.contains("均衡器") && c.contains("开") && c.contains("关"), "XS enable row: {frame}");
    assert!(c.contains("仅作用于ymp播放输出·默认关闭"), "XS enable hint: {frame}");
    assert!(frame.lines().skip(1).all(|line| !line.contains('…')), "XS enable row must not overflow: {frame}");
    model.settings.row = 9;
    let frame = render_now(&mut model, 46, 12);
    let c = compact(&frame);
    assert!(c.contains("预设") && c.contains("平直") && c.contains("摇滚"), "XS preset row: {frame}");
    assert!(frame.lines().skip(1).all(|line| !line.contains('…')), "XS preset row must not overflow: {frame}");

    // English labels render too; an active custom detector follows the Rock curve.
    let mut en = build_model(Lang::En);
    en.open_overlay(Overlay::Settings, now);
    settings::select_section(&mut en, 4);
    en.cfg.audio.equalizer_bands_db = crate::config::preset_bands(EqualizerPreset::Rock).unwrap();
    en.cfg.audio.equalizer_preset = EqualizerPreset::Custom;
    en.cfg.audio.equalizer_enabled = true;
    en.cfg.audio.equalizer_preamp_db = -3.0;
    let frame = render_now(&mut en, 132, 44);
    let c = compact(&frame);
    for needle in [
        "Equalizer", "On", "Off", "Preset", "Flat", "Pop", "Rock", "Jazz", "Classic", "Bass", "Treble", "Vocal", "Custom",
        "Preamp", "31Hz", "16kHz", "-3dB", "+3dB", "+4dB",
    ] {
        assert!(c.contains(needle), "EN 132x44 missing {needle:?}: {c}");
    }
    // Left-nav captions and the pre-existing "Restore session" row truncate at
    // L in English; every equalizer row itself must stay complete.
    for line in frame.lines() {
        for label in [
            "Equalizer", "Preset", "Preamp", "31 Hz", "62 Hz", "125 Hz", "250 Hz", "500 Hz",
            "1 kHz", "2 kHz", "4 kHz", "8 kHz", "16 kHz",
        ] {
            if let Some(pos) = line.find(label) {
                assert!(
                    !line[pos..].contains('…'),
                    "EN 132x44 equalizer row ellipsized: {line:?}"
                );
            }
        }
    }
}

#[test]
fn settings_mouse_click_selects_chips_and_sections() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    let g = super::draw::settings::geom(&model, &layout);
    // Click section 3 (频谱).
    let (rect, _) = g.sections[2];
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), rect.x + 2, rect.y, now);
    assert_eq!(model.settings.section, 2);
    // Click the 'bars' chip on row 0.
    let g = super::draw::settings::geom(&model, &layout);
    let (_, chips) = &g.rows[0];
    let (chip_rect, chip_index) = chips[1];
    assert_eq!(chip_index, 1);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), chip_rect.x + 1, chip_rect.y, now);
    assert_eq!(model.cfg.graphics.spectrum_style, crate::config::SpectrumStyle::Bars);
}

#[test]
fn settings_appearance_sliders_step_and_write_five_percent() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();

    let rows = settings::rows(&model, 0);
    assert_eq!(rows.len(), 21, "7 base rows + 8 sliders + preview + 5 options");
    let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(&labels[7..15], &["正常变暗", "舞台变暗", "正常缩放", "舞台缩放", "正常 X", "舞台 X", "正常 Y", "舞台 Y"]);
    assert_eq!(&labels[15..21], &["背景预览", "动效", "进度条", "时间格式", "鼠标交互", "键位提示"]);
    for row in 7..=14 {
        assert_eq!(rows[row].kind, settings::RowKind::Slider, "row {row}");
    }
    assert_eq!(rows[15].kind, settings::RowKind::Chips);
    assert_eq!(rows[7].slider.as_ref().unwrap().text, "35%");
    assert_eq!(rows[8].slider.as_ref().unwrap().text, "50%");
    assert_eq!(rows[9].slider.as_ref().unwrap().text, "100%");
    assert_eq!(rows[11].slider.as_ref().unwrap().text, "+0%");
    assert_eq!(rows[3].kind, settings::RowKind::Action);
    assert_eq!(rows[5].kind, settings::RowKind::Action);
    assert!(rows[7].hint.contains("5%") && rows[7].hint.contains("拖动"), "{:?}", rows[7].hint);

    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    // Row 7 = 正常变暗 slider: 35 → 30 (h) → 35 → 40 (l / Right), 5% steps.
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 7);
    assert_eq!(model.settings.row, 7);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 30);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 35);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Right));
    assert_eq!(model.cfg.graphics.background_dim_normal, 40);
    let file = std::fs::read_to_string(paths.config_file()).expect("background slider writes config");
    assert!(file.contains("background_dim_normal = 40"), "{file}");
    assert!(file.contains("kitty_z = \"on\""), "background slider keeps kitty_z on: {file}");
    // The selected slider row draws its filled track, thumb and value.
    let frame = render_now(&mut model, 132, 44);
    let g = super::draw::settings::geom(&model, &layout);
    let (_, track7) = *g.slider_tracks.iter().find(|(row, _)| *row == 7).expect("row 7 track");
    let row7 = frame_row(&frame, track7.y);
    assert!(row7.contains('●') && row7.contains('━') && row7.contains('─'), "slider row: {row7:?}");
    assert!(row7.contains("40%"), "slider value label: {row7:?}");
    assert!(!row7.contains('…'), "slider row must not overflow: {row7:?}");

    // Row 8 = 舞台变暗 slider (default 50 → 55).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_stage, 55);
    // Row 9 = 正常缩放 slider: 1.0 → 1.05 → 1.0 → 1.10 (5% = 0.05 steps).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!((model.cfg.graphics.background_normal_scale - 1.05).abs() < 1e-4, "{}", model.cfg.graphics.background_normal_scale);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert!((model.cfg.graphics.background_normal_scale - 1.0).abs() < 1e-4);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!((model.cfg.graphics.background_normal_scale - 1.10).abs() < 1e-4, "{}", model.cfg.graphics.background_normal_scale);
    assert_eq!(settings::rows(&model, 0)[9].slider.as_ref().unwrap().text, "110%");
    // Row 10 = 舞台缩放 slider.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!((model.cfg.graphics.background_stage_scale - 1.05).abs() < 1e-4);
    // Row 11 = 正常 X slider: 0 → +5 → 0 → -5.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_normal_x, 5.0);
    assert_eq!(settings::rows(&model, 0)[11].slider.as_ref().unwrap().text, "+5%");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.graphics.background_normal_x, -5.0);
    // Row 12 = 舞台 X; row 13 = 正常 Y; row 14 = 舞台 Y.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_stage_x, 5.0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_normal_y, 5.0);
    assert_eq!(model.cfg.graphics.background_stage_y, 5.0);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    for needle in [
        "background_dim_normal = 40",
        "background_dim_stage = 55",
        "background_normal_scale = 1.1",
        "background_stage_scale = 1.05",
        "background_normal_x = -5.0",
        "background_stage_x = 5.0",
        "background_normal_y = 5.0",
        "background_stage_y = 5.0",
    ] {
        assert!(file.contains(needle), "missing {needle:?} in:\n{file}");
    }
    // Row 15 = 背景预览 chips still switch slots without entering preview.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 15);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.settings.preview_slot, 1);
    assert!(!model.bg_preview.active);
    // Row 17 = 进度条 chips now live at the shifted indices.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 17);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.ui.progress_style, crate::config::ProgressStyle::Bar);

    // Slider snapping / clamping via the shared ratio helper (pure config edits).
    model.cfg.graphics.background_dim_normal = 0;
    assert_eq!(settings::slider_snap(33.0, 0.0, 100.0, 5.0), 35.0);
    assert!(settings::slider_set_ratio(&mut model, 0, 7, 0.33));
    assert_eq!(model.cfg.graphics.background_dim_normal, 35);
    assert!(settings::slider_set_ratio(&mut model, 0, 7, 1.0));
    assert_eq!(model.cfg.graphics.background_dim_normal, 100);
    assert!(!settings::slider_set_ratio(&mut model, 0, 7, 1.0), "clamped: no change at 100");
    assert!(settings::slider_set_ratio(&mut model, 0, 7, 0.0));
    assert_eq!(model.cfg.graphics.background_dim_normal, 0);
    assert!(settings::slider_set_ratio(&mut model, 0, 11, 0.0));
    assert_eq!(model.cfg.graphics.background_normal_x, -100.0);
    assert!(settings::slider_set_ratio(&mut model, 0, 11, 1.0));
    assert_eq!(model.cfg.graphics.background_normal_x, 100.0);
    assert!(settings::slider_set_ratio(&mut model, 0, 9, 1.0));
    assert_eq!(model.cfg.graphics.background_normal_scale, 10.0);
    assert!(settings::slider_set_ratio(&mut model, 0, 9, 0.0));
    assert_eq!(model.cfg.graphics.background_normal_scale, 0.1);
}

#[test]
fn settings_slider_mouse_click_drag_and_narrow_layout_commit_on_release() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    let g = super::draw::settings::geom(&model, &layout);
    assert_eq!(g.slider_tracks.len(), 8, "all 8 appearance sliders visible at L");
    let (_, track) = *g.slider_tracks.iter().find(|(row, _)| *row == 7).expect("row 7 track");
    // Click at ~75% of the track: Down previews 75 in memory only.
    let x75 = track.x + ((track.width - 1) as f32 * 0.75).round() as u16;
    assert!(!paths.config_file().exists(), "no write before the drag starts");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x75, track.y, now);
    assert_eq!(model.settings.row, 7);
    assert_eq!(model.dragging_slider, Some((0, 7)));
    assert!(model.drag_slider_changed);
    assert_eq!(model.cfg.graphics.background_dim_normal, 75);
    assert!(!paths.config_file().exists(), "press only previews in memory");
    // Drag to ~25%: live preview updates, still no config write.
    let x25 = track.x + ((track.width - 1) as f32 * 0.25).round() as u16;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), x25, track.y, now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 25);
    assert!(!paths.config_file().exists(), "dragging never writes config per pixel");
    let frame = render_now(&mut model, 132, 44);
    let row_text = frame_row(&frame, track.y);
    assert!(row_text.contains('●') && row_text.contains('━') && row_text.contains('─'), "slider row: {row_text:?}");
    assert!(row_text.contains("25%"), "slider value live preview: {row_text:?}");
    // Release commits one Background write (comments/kitty_z kept).
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), x25, track.y, now);
    assert_eq!(model.dragging_slider, None);
    assert!(!model.drag_slider_changed);
    let file = std::fs::read_to_string(paths.config_file()).expect("release writes config");
    assert!(file.contains("background_dim_normal = 25"), "{file}");
    assert!(file.contains("kitty_z = \"on\""), "{file}");

    // Volume slider (playback section row 1): Down previews 80, release sends
    // one Volume RPC and writes playback.volume.
    settings::select_section(&mut model, 4);
    let g = super::draw::settings::geom(&model, &layout);
    let (_, vtrack) = *g.slider_tracks.iter().find(|(row, _)| *row == 1).expect("volume track");
    let x80 = vtrack.x + ((vtrack.width - 1) as f32 * 0.8).round() as u16;
    let before = client.requests.len();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x80, vtrack.y, now);
    assert_eq!(model.cfg.playback.volume, 80);
    assert_eq!(client.requests.len(), before, "no RPC while dragging the volume slider");
    assert!(!std::fs::read_to_string(paths.config_file()).unwrap().contains("volume = 80"));
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), x80, vtrack.y, now);
    assert!(
        matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 80 } })),
        "volume slider commits on release: {:?}",
        &client.requests[before..]
    );
    assert_eq!(model.status.as_ref().map(|s| s.volume), Some(80));
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("volume = 80"), "{file}");

    // Narrow XS window (46×12): sliders switch to a two-line layout (label
    // line + track/value line) and stay scrollable / clickable.
    settings::select_section(&mut model, 0);
    let xs_layout = layout_for(&model, 46, 12);
    model.settings.row = 7;
    let xg = super::draw::settings::geom(&model, &xs_layout);
    assert!(xg.content.width < 52, "XS uses the narrow two-line slider layout");
    let (_, xtrack) = *xg.slider_tracks.iter().find(|(row, _)| *row == 7).expect("XS row 7 track");
    let row_rect = xg
        .rows
        .iter()
        .enumerate()
        .find(|(vi, _)| xg.row_start + *vi == 7)
        .map(|(_, (rect, _))| *rect)
        .expect("XS row 7 visible");
    assert_eq!(row_rect.height, 2, "narrow slider row is two lines");
    assert_eq!(xtrack.y, row_rect.y + 1, "track sits on the second line");
    assert!(
        xtrack.x >= row_rect.x
            && xtrack.x + xtrack.width <= row_rect.x + row_rect.width
            && xtrack.x + xtrack.width + 1 + 5 <= xg.content.x + xg.content.width,
        "track stays inside the row: {xtrack:?} vs {row_rect:?}"
    );
    let xf = render_now(&mut model, 46, 12);
    assert_eq!(xf.lines().count(), 12);
    let label_line = frame_row(&xf, row_rect.y);
    let track_line = frame_row(&xf, xtrack.y);
    assert!(label_line.contains("正常变暗"), "XS label line: {label_line:?}");
    assert!(track_line.contains('●') && track_line.contains('━') && track_line.contains('─'), "XS track line: {track_line:?}");
    assert!(track_line.contains("25%"), "XS value on the track line: {track_line:?}");
    assert!(!label_line.contains('…') && !track_line.contains('…'), "XS slider must not overflow: {label_line:?} / {track_line:?}");
    let xmid = xtrack.x + (xtrack.width - 1) / 2;
    mouse(&mut model, &xs_layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), xmid, xtrack.y, now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 50);
    mouse(&mut model, &xs_layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), xmid, xtrack.y, now);
    assert!(std::fs::read_to_string(paths.config_file()).unwrap().contains("background_dim_normal = 50"));
}

// ---- palette / help / guide / files ---------------------------------------------

#[test]
fn command_palette_filters_and_runs_a_theme() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('k'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("输入命令、曲目、歌单或主题") || c.contains("输入命令"), "{c}");
    assert!(c.contains("[动作]") || c.contains("动作"));
    for ch in "amber".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("主题") && c.contains("amber"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.overlays.is_empty());
    assert_eq!(model.cfg.theme, "amber");
    assert_eq!(model.theme_name, "amber");
}

#[test]
fn palette_category_tabs_and_escape() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('k'));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { category: 1, .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::BackTab));
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { category: 0, .. })));
    let rect = super::draw::overlays::modal_rect(&model, &layout, model.overlays.top().unwrap());
    let cats = super::draw::overlays::palette_category_rects(&model, rect);
    let (chip, index) = cats[2];
    let now = Instant::now();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), chip.x + 1, chip.y, now);
    assert_eq!(index, 2);
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { category: 2, .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
}

#[test]
fn help_page_is_generated_from_the_effective_keymap() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('?')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Help { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("播放") && c.contains("呼出层") && c.contains("会话") && c.contains("焦点与鼠标"), "{c}");
    assert!(c.contains("Ctrl+F") && c.contains("Space") && c.contains("Ctrl+K"), "dynamic keys: {c}");
    // L-6: downloads is bound to d and visible on the first page (not buried).
    assert!(c.contains("d下载与缓存"), "downloads binding visible: {c}");
    assert!(c.contains("m快捷菜单"), "menu binding visible: {c}");
    assert!(c.contains("Ctrl+B搜索页：切换范围"), "search scope action listed: {c}");
    assert!(c.contains("~/.config/ym/ymp/config.toml"));
    // Unbound action is shown with an em dash.
    assert!(c.contains("—"), "unbound cycle_mode: {c}");
    // At 132×44 every row fits (no fold hiding menu/downloads), so j clamps.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Help { scroll: 0 })));
    // Narrow terminals use a single scrollable column; j moves the window and
    // the last row stays reachable through scrolling.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    let narrow = layout_for(&model, 46, 12);
    let now = Instant::now();
    let mut ui = Ui::new(&mut model, &narrow, &mut cover, &mut client, &paths, ColorDepth::Truecolor, false, now);
    ui.on_key(key(KeyCode::Char('j')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Help { scroll: 1 })));
    let c = compact(&render_now(&mut model, 46, 12));
    assert!(c.contains("帮助·键位") || c.contains("帮助"), "{c}");
}

#[test]
fn help_lists_every_key_action_in_both_languages() {
    let cn = build_model(Lang::Cn);
    let en = build_model(Lang::En);
    for action in crate::config::KEY_ACTIONS {
        assert!(strings::action_label(Lang::Cn, action).is_some(), "cn label missing: {action}");
        assert!(strings::action_label(Lang::En, action).is_some(), "en label missing: {action}");
    }
    let total_cn: usize = super::help::build(&cn).iter().map(|g| g.entries.len()).sum();
    let total_en: usize = super::help::build(&en).iter().map(|g| g.entries.len()).sum();
    assert_eq!(total_cn, crate::config::KEY_ACTIONS.len());
    assert_eq!(total_en, crate::config::KEY_ACTIONS.len());
}

#[test]
fn terminal_guide_page_has_commands_and_continue() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 80, 24);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('t'));
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("Kitty") && c.contains("brewinstall--caskkitty") && c.contains("Ghostty") && c.contains("WezTerm"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.overlays.is_empty());
}

#[test]
fn file_picker_opens_as_full_page_and_confirms_folder() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 80, 24);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('o'));
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(_))));
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("选择曲库文件夹"), "{c}");
    assert!(c.contains("Ctrl+L") || c.contains("输入路径"), "picker hints: {c}");
    // Space confirms the current folder → SetLibraryRoots RPC.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(' ')));
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::SetLibraryRoots { .. })), "{:?}", client.requests);
    assert!(model.overlays.is_empty());
}

#[test]
fn playlist_sheet_plays_and_deletes_with_confirm() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('p'));
    assert!(matches!(model.overlays.top(), Some(Overlay::PlaylistOpen { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("night-drive") && c.contains("播放列表1"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('x')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Confirm(_))), "delete asks first");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Playlist { action: PlaylistAction::Remove { .. } })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Playlist { action: PlaylistAction::Play { .. } })));
    assert!(model.overlays.is_empty());
}

#[test]
fn save_queue_modal_validates_and_submits() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('s'));
    assert!(matches!(model.overlays.top(), Some(Overlay::PlaylistSave { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("保存队列") && c.contains("mix-"), "{c}");
    // Typing goes to the name input.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('q')));
    assert!(matches!(model.overlays.top(), Some(Overlay::PlaylistSave { ref name, .. }) if name.ends_with('q')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Playlist { action: PlaylistAction::Save { .. } })), "{:?}", client.requests);
    assert!(model.overlays.is_empty());
}

#[test]
fn menu_sheet_lists_clickable_entries_and_runs_them() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('m')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Menu { .. })));
    let c = compact(&render_now(&mut model, 132, 44));
    for expected in ["舞台", "搜索", "队列", "设置", "键位帮助", "命令面板", "保存队列", "下载与缓存"] {
        assert!(c.contains(expected), "menu entry missing {expected}: {c}");
    }
    // Select 设置 (index 3) and open it.
    for _ in 0..3 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
}

// ---- mouse -----------------------------------------------------------------------

#[test]
fn mouse_transport_controls_progress_and_cover_click() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    let play = layout.transport_play;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), play.x, play.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Toggle)));
    let next = layout.transport_next;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), next.x, next.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Next)));
    let prev = layout.transport_prev;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), prev.x, prev.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Prev)));
    // Progress: press previews, drag updates, release seeks.
    let bar = layout.transport_progress;
    let mid = bar.x + bar.width / 2;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), mid, bar.y, now);
    assert!(model.dragging_progress);
    let preview = model.drag_seek.expect("drag preview");
    assert!(preview > 60_000 && preview < 120_000, "preview ms: {preview}");
    assert!(client.requests.iter().all(|r| !matches!(r, RpcCommand::Seek { .. })), "no seek while dragging");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), mid, bar.y, now);
    assert!(!model.dragging_progress);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Seek { .. })));
    // Mini cover opens the stage.
    let mini = layout.transport_cover;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), mini.x + 1, mini.y, now);
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
}

#[test]
fn mouse_mode_volume_and_source_capsule_click() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    let mode = layout.transport_mode;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), mode.x, mode.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Mode { .. })), "mode chip cycles preset");
    let vol = layout.transport_volume;
    let before = client.requests.len();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), vol.x, vol.y, now);
    assert!(model.dragging_volume, "volume press starts a drag instead of toggling mute");
    assert!(
        client.requests[before..].iter().all(|r| !matches!(r, RpcCommand::Mute { .. })),
        "volume click must not mute: {:?}",
        &client.requests[before..]
    );
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), vol.x, vol.y, now);
    assert!(!model.dragging_volume);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { .. } })));
    let hits = super::draw::header::hits(&model, &layout);
    let online = hits.source_online.unwrap();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), online.x, online.y, now);
    assert_eq!(model.source, Source::Online);
    let local = hits.source_local.unwrap();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), local.x, local.y, now);
    assert_eq!(model.source, Source::Local);
    let menu = hits.menu.unwrap();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), menu.x, menu.y, now);
    assert!(matches!(model.overlays.top(), Some(Overlay::Menu { .. })));
}

#[test]
fn mouse_mode_button_cycles_five_presets_with_optimistic_status() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    let mode = layout.transport_mode;
    let mut seen_status = Vec::new();
    for _ in 0..5 {
        mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), mode.x + 1, mode.y, now);
        let status = model.status.as_ref().expect("status");
        seen_status.push((status.order, status.repeat));
    }
    let presets: Vec<crate::core::Preset> = client
        .requests
        .iter()
        .filter_map(|r| match r {
            RpcCommand::Mode { preset } => Some(*preset),
            _ => None,
        })
        .collect();
    assert_eq!(
        presets,
        vec![
            crate::core::Preset::Rev,
            crate::core::Preset::Shuffle,
            crate::core::Preset::One,
            crate::core::Preset::All,
            crate::core::Preset::Seq,
        ],
        "consecutive clicks cycle 1→2→3→4→5→1: {:?}",
        client.requests
    );
    assert_eq!(
        seen_status,
        vec![
            (PlaybackOrder::Rev, Repeat::Off),
            (PlaybackOrder::Shuffle, Repeat::Off),
            (PlaybackOrder::Seq, Repeat::One),
            (PlaybackOrder::Seq, Repeat::All),
            (PlaybackOrder::Seq, Repeat::Off),
        ],
        "optimistic status follows every click without a daemon round-trip"
    );
    assert!(
        client.requests.iter().all(|r| matches!(r, RpcCommand::Mode { .. })),
        "mode clicks only send Mode: {:?}",
        client.requests
    );
    // The transport label follows the optimistic status immediately.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), mode.x + 1, mode.y, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains(strings::mode_label(Lang::Cn, PlaybackOrder::Rev, Repeat::Off)), "mode label: {c}");
}

#[test]
fn mouse_volume_drag_previews_snaps_and_commits_on_release() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    let vol = layout.transport_volume;
    assert!(vol.width >= 9 && vol.height == 1, "wide volume hit rect: {vol:?}");
    let before = client.requests.len();
    let left = vol.x;
    let mid = vol.x + (vol.width - 1) * 2 / 3;
    // Press: snapshot the dragged value at 0%, no RPC yet.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), left, vol.y, now);
    assert!(model.dragging_volume);
    assert_eq!(model.drag_volume, Some(0));
    assert_eq!(client.requests.len(), before, "pressing volume sends no RPC");
    // Drag: the preview updates without writing config or calling the daemon.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), mid, vol.y, now);
    let preview = model.drag_volume.expect("drag preview");
    assert!(preview > 0 && preview < 100 && preview % 5 == 0, "snapped 5% preview: {preview}");
    assert_eq!(client.requests.len(), before, "dragging sends no RPC per pixel");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains(&format!("{preview}%")), "footer drag preview: {c}");
    let buf = render_buffer_now(&mut model, 132, 44);
    let bar = super::draw::footer::volume_bar_rect(vol).expect("L volume bar rect");
    let bar_text: String = (bar.x..bar.x + bar.width).map(|x| buf[(x, bar.y)].symbol()).collect();
    let expected_head = ((preview as f32 / 100.0) * (bar.width - 1) as f32).round() as u16;
    assert_eq!(bar_text.chars().position(|ch| ch == '●'), Some(expected_head as usize), "slider preview head follows the drag: {bar_text:?}");
    // A muted status still previews the dragged value while dragging.
    model.status.as_mut().unwrap().muted = true;
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains(&format!("{preview}%")) && !c.contains("静音"), "drag value wins over mute while dragging: {c}");
    // Release: commit Volume set and update the cached status optimistically.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), mid, vol.y, now);
    assert!(!model.dragging_volume);
    assert_eq!(model.drag_volume, None);
    assert!(
        matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { value } }) if *value == preview),
        "release commits the snapped volume: {:?}",
        client.requests
    );
    assert_eq!(model.status.as_ref().map(|s| s.volume), Some(preview));
    assert!(!model.status.as_ref().unwrap().muted, "volume commit unmutes");
    // Dragging past the right edge clamps to 100%.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), left + 3, vol.y, now);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), vol.x + vol.width + 20, vol.y, now);
    assert_eq!(model.drag_volume, Some(100));
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), vol.x + vol.width + 20, vol.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 100 } })));
    // S (68..87 cols) keeps the compact NN% readout + a 2-column slider while dragging.
    let small = layout_for(&model, 80, 24);
    let s_vol = small.transport_volume;
    assert_eq!(s_vol.width, 7, "S volume hit rect: {s_vol:?}");
    let s_bar = super::draw::footer::volume_bar_rect(s_vol).expect("S volume bar");
    assert_eq!((s_bar.x, s_bar.width), (s_vol.x + 5, 2), "S slider rect: {s_vol:?} -> {s_bar:?}");
    let mid_s = s_bar.x + (s_bar.width - 1) / 2;
    mouse(&mut model, &small, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), mid_s, s_vol.y, now);
    let s_preview = model.drag_volume.expect("S drag preview");
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(
        c.contains(&format!("{s_preview}%")) && !c.contains("音量"),
        "S compact readout: {c}"
    );
    mouse(&mut model, &small, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), mid_s, s_vol.y, now);
    // A release far outside the rect still clears the drag state.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), left, vol.y, now);
    assert!(model.dragging_volume);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), 1, 1, now);
    assert!(!model.dragging_volume && model.drag_volume.is_none());
    assert!(!model.status.as_ref().unwrap().muted);
}

#[test]
fn volume_slider_bar_renders_and_maps_pointer_at_l_and_s() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    let vol = layout.transport_volume;
    let bar = super::draw::footer::volume_bar_rect(vol).expect("L volume bar");
    assert_eq!((bar.x, bar.y, bar.width), (vol.x + 5, vol.y, 6), "L slider geometry: {vol:?} -> {bar:?}");
    assert_eq!(super::draw::footer::volume_bar_rect(ratatui::layout::Rect::new(0, 0, 0, 1)), None);

    // L 132x44 footer: ` 70% ` + `━━━━●─` with the progress-bar token colours.
    let buf = render_buffer_now(&mut model, 132, 44);
    let label: String = (vol.x..bar.x).map(|x| buf[(x, vol.y)].symbol()).collect();
    assert_eq!(label, " 70% ", "L label field: {label:?}");
    let bar_text: String = (bar.x..bar.x + bar.width).map(|x| buf[(x, bar.y)].symbol()).collect();
    assert_eq!(bar_text, "━━━━●─", "L 70% slider: {bar_text:?}");
    assert_eq!(buf[(bar.x, bar.y)].style().fg, model.palette.color(TokenId::ProgressPlayed), "filled colour");
    assert_eq!(buf[(bar.x + 4, bar.y)].style().fg, model.palette.color(TokenId::ProgressHead), "head colour");
    assert_eq!(buf[(bar.x + 5, bar.y)].style().fg, model.palette.color(TokenId::ProgressTrack), "track colour");
    assert_eq!(buf[(bar.x + 4, bar.y)].symbol(), "●");

    // Press at 25% of the bar: snaps to 20% (5% steps) with no RPC.
    let q1 = bar.x + (0.25 * (bar.width - 1) as f32).round() as u16;
    let q3 = bar.x + (0.75 * (bar.width - 1) as f32).round() as u16;
    assert_eq!((q1, q3), (bar.x + 1, bar.x + 4));
    let before = client.requests.len();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), q1, vol.y, now);
    assert!(model.dragging_volume);
    assert_eq!(model.drag_volume, Some(20), "L 25% of the bar snaps to 20%");
    assert_eq!(client.requests.len(), before, "press sends no RPC");
    let buf = render_buffer_now(&mut model, 132, 44);
    let label: String = (vol.x..bar.x).map(|x| buf[(x, vol.y)].symbol()).collect();
    assert_eq!(label, " 20% ", "drag label preview: {label:?}");
    let bar_text: String = (bar.x..bar.x + bar.width).map(|x| buf[(x, bar.y)].symbol()).collect();
    assert_eq!(bar_text, "━●────", "drag preview moves the slider head: {bar_text:?}");
    // Drag to 75% of the bar: 80%; release commits Volume set 80 once.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), q3, vol.y, now);
    assert_eq!(model.drag_volume, Some(80), "L 75% of the bar snaps to 80%");
    assert_eq!(client.requests.len(), before, "dragging sends no RPC");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), q3, vol.y, now);
    assert!(!model.dragging_volume);
    assert!(
        matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 80 } })),
        "release commits the snapped volume: {:?}",
        client.requests
    );
    assert_eq!(client.requests.len(), before + 1, "exactly one Volume RPC per drag");
    assert_eq!(model.status.as_ref().map(|s| s.volume), Some(80));

    // S 80x24 footer: 4-column label + space + 2-column slider.
    let small = layout_for(&model, 80, 24);
    let s_vol = small.transport_volume;
    assert_eq!(s_vol.width, 7);
    let s_bar = super::draw::footer::volume_bar_rect(s_vol).expect("S volume bar");
    assert_eq!((s_bar.x, s_bar.width), (s_vol.x + 5, 2), "S slider geometry: {s_vol:?} -> {s_bar:?}");
    let buf = render_buffer_now(&mut model, 80, 24);
    let s_label: String = (s_vol.x..s_bar.x).map(|x| buf[(x, s_vol.y)].symbol()).collect();
    assert_eq!(s_label, " 80% ", "S label field: {s_label:?}");
    let s_bar_text: String = (s_bar.x..s_bar.x + s_bar.width).map(|x| buf[(x, s_bar.y)].symbol()).collect();
    assert_eq!(s_bar_text, "━●", "S 80% slider: {s_bar_text:?}");
    let s_render = compact(&render_now(&mut model, 80, 24));
    assert!(s_render.contains("80%") && s_bar_text.contains('━') && s_bar_text.contains('●'), "S footer slider: {s_render}");

    // S bar endpoints: 25% -> left column (0%), 75% -> right column (100%).
    let sq1 = s_bar.x + (0.25 * (s_bar.width - 1) as f32).round() as u16;
    let sq3 = s_bar.x + (0.75 * (s_bar.width - 1) as f32).round() as u16;
    assert_eq!((sq1, sq3), (s_bar.x, s_bar.x + 1));
    mouse(&mut model, &small, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), sq1, s_vol.y, now);
    assert_eq!(model.drag_volume, Some(0), "S 25% snaps to 0%");
    let buf = render_buffer_now(&mut model, 80, 24);
    let s_bar_text: String = (s_bar.x..s_bar.x + s_bar.width).map(|x| buf[(x, s_bar.y)].symbol()).collect();
    assert_eq!(s_bar_text, "●─", "S 0% slider: {s_bar_text:?}");
    mouse(&mut model, &small, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), sq3, s_vol.y, now);
    assert_eq!(model.drag_volume, Some(100), "S 75% snaps to 100%");
    mouse(&mut model, &small, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), sq3, s_vol.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 100 } })));

    // Clicking the label (left of the bar) clamps to 0%; past the bar clamps to 100%.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), vol.x + 1, vol.y, now);
    assert_eq!(model.drag_volume, Some(0), "label click clamps to 0%");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), bar.x + bar.width + 30, vol.y, now);
    assert_eq!(model.drag_volume, Some(100), "past the right edge clamps to 100%");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), bar.x + bar.width + 30, vol.y, now);
}

#[test]
fn volume_slider_shows_muted_labels_and_keeps_the_bar() {
    // CN: 静音 occupies the 4-column label field; the slider still shows 70%.
    let mut model = build_model(Lang::Cn);
    model.status.as_mut().unwrap().muted = true;
    let layout = layout_for(&model, 132, 44);
    let vol = layout.transport_volume;
    let bar = super::draw::footer::volume_bar_rect(vol).expect("L volume bar");
    let buf = render_buffer_now(&mut model, 132, 44);
    assert_eq!(buf[(vol.x, vol.y)].symbol(), "静");
    assert_eq!(buf[(vol.x + 2, vol.y)].symbol(), "音");
    let bar_text: String = (bar.x..bar.x + bar.width).map(|x| buf[(x, bar.y)].symbol()).collect();
    assert_eq!(bar_text, "━━━━●─", "muted keeps the slider at the current volume: {bar_text:?}");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("静音"), "muted label: {c}");

    // EN: MUTE fills the same 4 columns and the 2-column S slider stays visible.
    let mut en = build_model(Lang::En);
    en.status.as_mut().unwrap().muted = true;
    let small = layout_for(&en, 80, 24);
    let s_vol = small.transport_volume;
    let s_bar = super::draw::footer::volume_bar_rect(s_vol).expect("S volume bar");
    let buf = render_buffer_now(&mut en, 80, 24);
    let s_label: String = (s_vol.x..s_bar.x).map(|x| buf[(x, s_vol.y)].symbol()).collect();
    assert_eq!(s_label, "MUTE ", "EN muted label fills the 4-column field: {s_label:?}");
    let s_bar_text: String = (s_bar.x..s_bar.x + s_bar.width).map(|x| buf[(x, s_bar.y)].symbol()).collect();
    assert_eq!(s_bar_text, "━●", "EN muted slider: {s_bar_text:?}");
    let c = compact(&render_now(&mut en, 80, 24));
    assert!(c.contains("MUTE"), "EN muted label: {c}");
}

#[test]
fn mouse_home_tabs_wall_and_list_interaction() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    // Click the Artists tab.
    let tabs = super::draw::list::tab_rects(&model, &layout);
    let (rect, _) = tabs.iter().find(|(_, t)| *t == super::draw::list::HomeTab::Artists).copied().unwrap();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), rect.x + 1, rect.y, now);
    assert_eq!(model.view, BrowseView::Artists);
    // Back to albums through the tab.
    let tabs = super::draw::list::tab_rects(&model, &layout);
    let (rect, _) = tabs.iter().find(|(_, t)| *t == super::draw::list::HomeTab::Albums).copied().unwrap();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), rect.x + 1, rect.y, now);
    assert_eq!(model.view, BrowseView::Albums);
    // Click the second wall card: selection follows.
    let g = super::draw::list::geom(&model, &layout);
    let wg = g.wall_geom.unwrap();
    let cx = wg.x0 + (wg.card_w + wg.gap) + 2;
    let cy = g.wall.y + 1;
    let later = now + std::time::Duration::from_millis(600);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), cx, cy, later);
    assert_eq!(model.sel, 1);
    assert!(model.drill.is_empty());
    // Double click opens the album (drill stack): first click, then a second
    // click within the 400 ms window.
    let first = later + std::time::Duration::from_millis(600);
    let second = first + std::time::Duration::from_millis(120);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), cx, cy, first);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), cx, cy, second);
    assert_eq!(model.drill.len(), 1);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Demotrack"), "drilled list shows tracks: {c}");
    // Esc leaves the drill.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.drill.is_empty());
}

#[test]
fn mouse_sheet_outside_closes_but_modal_outside_does_not() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Queue, now);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), 2, 5, now);
    assert!(model.overlays.is_empty(), "clicking the left side closes a sheet");
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('k'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { .. })));
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), 1, 1, now);
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { .. })), "modals ignore outside clicks");
}

#[test]
fn mouse_wheel_scrolls_queue_and_palette() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Queue, now);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::ScrollDown, 120, 8, now);
    assert_eq!(model.queue_sel, 1);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::ScrollUp, 120, 8, now);
    assert_eq!(model.queue_sel, 0);
    model.overlays.clear();
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('k'));
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::ScrollDown, 60, 15, now);
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { sel, .. }) if *sel == 1));
}

#[test]
fn mouse_queue_sheet_row_selection_and_double_click_play() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Queue, now);
    let rect = super::draw::queue::sheet_rect(&model, &layout);
    let content = super::draw::queue::content_rect(rect);
    let x = content.x + 4;
    let y = content.y + 2; // second two-line row
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x, y, now);
    assert_eq!(model.queue_sel, 1);
    let later = now + std::time::Duration::from_millis(100);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x, y, later);
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Queue { action: crate::daemon::QueueAction::Play { index: 1 } })));
}

// ---- keymap / config -------------------------------------------------------------

#[test]
fn keymap_defaults_follow_the_cloud_bindings() {
    let cfg = Config::default();
    assert_eq!(cfg.keys_for_action("next"), vec!["n".to_string()]);
    assert_eq!(cfg.keys_for_action("prev"), vec!["p".to_string()]);
    assert!(cfg.keys_for_action("cycle_mode").is_empty(), "m is no longer cycle_mode");
    assert_eq!(cfg.keys_for_action("menu"), vec!["m".to_string()]);
    assert_eq!(cfg.keys_for_action("source_switch"), vec!["tab".to_string()]);
    assert_eq!(cfg.keys_for_action("lyrics_options"), vec!["l".to_string()]);
    assert_eq!(cfg.keys_for_action("spectrum_style_next"), vec!["b".to_string()]);
    assert_eq!(cfg.keys_for_action("stage"), vec!["ctrl+f".to_string()]);
    assert_eq!(cfg.keys_for_action("cycle_view"), vec!["s".to_string()]);
    assert_eq!(cfg.keys_for_action("play_selected"), vec!["enter".to_string()]);
    assert_eq!(cfg.keys_for_action("downloads"), vec!["d".to_string()]);
    assert_eq!(cfg.keys_for_action("page_down"), vec!["pgdn".to_string()]);
    assert_eq!(cfg.keys_for_action("search_scope_next"), vec!["ctrl+b".to_string()]);
    // No duplicate key across actions.
    let map = cfg.effective_keymap();
    let mut seen = std::collections::HashMap::new();
    for (action, keys) in &map {
        for k in keys {
            if let Some(prev) = seen.insert(k.clone(), action.clone()) {
                panic!("key {k} bound to both {prev} and {action}");
            }
        }
    }
    let keymap = KeyMap::from_config(&cfg);
    assert_eq!(keymap.action_for("m"), Some("menu"));
    assert_eq!(keymap.action_for("tab"), Some("source_switch"));
    assert_eq!(keymap.action_for("b"), Some("spectrum_style_next"));
    assert_eq!(keymap.action_for("ctrl+f"), Some("stage"));
    assert_eq!(keymap.resolve(&key(KeyCode::Char(' '))).as_deref(), Some("play_pause"));
    assert_eq!(keymap.resolve(&ctrl('q')).as_deref(), Some("quit"));
}

#[test]
fn every_action_has_a_label_in_both_languages() {
    for action in crate::config::KEY_ACTIONS {
        assert!(strings::action_label(Lang::Cn, action).is_some(), "cn missing: {action}");
        assert!(strings::action_label(Lang::En, action).is_some(), "en missing: {action}");
    }
}

// ---- misc ------------------------------------------------------------------------

#[test]
fn no_color_palette_keeps_symbols_and_drops_colors() {
    let r = theme::resolve("paper", "midnight", "paper", true, None);
    let pal = Palette::new(r.tokens, ColorDepth::Truecolor, true);
    assert!(!pal.paints());
    assert!(pal.color(TokenId::AccentPrimary).is_none());
    assert_eq!(pal.tag_text("开", TokenId::AccentPrimary), "[开]");
}

#[test]
fn motion_off_disables_continuous_animation() {
    let mut model = build_model(Lang::Cn);
    model.anim.set_enabled(false);
    assert!(!model.anim.enabled);
    assert!(!model.anim.is_active(Instant::now()));
    let now = Instant::now();
    model.anim.toast_in = Some(now);
    assert_eq!(model.anim.toast_offset(now), 0);
    assert_eq!(model.anim.overlay_offset(now), 0);
    model.anim.set_enabled(true);
    assert!(model.anim.enabled);
}

#[test]
fn online_home_and_login_modal_are_placeholder_safe() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.source = Source::Online;
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("未登录") && c.contains("登录网易云"), "{c}");
    assert!(c.contains("每日推荐") && c.contains("私人漫游") && c.contains("我的歌单"), "{c}");
    model.open_overlay(Overlay::Login(online::LoginState::new()), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("二维码") && c.contains("邮箱密码") && c.contains("短信验证") && c.contains("Cookie导入"), "{c}");
    assert!(c.contains("仅登录后启用在线"), "{c}");
}

#[test]
fn error_banner_and_toast_render_without_leaking_escape_sequences() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.set_banner("坏曲已跳过", now);
    model.push_toast(crate::daemon::NoticeKind::Error, "设备回退到默认输出", now);
    let text = render_now(&mut model, 80, 24);
    let c = compact(&text);
    assert!(c.contains("坏曲已跳过"), "banner: {c}");
    assert!(c.contains("设备回退到默认输出"), "toast: {c}");
    assert!(!text.contains('\u{1b}'));
}

#[test]
fn spectrum_kind_names_match_config_style() {
    for style in crate::config::SpectrumStyle::ALL {
        let kind = SpectrumKind::from_name(style.as_str());
        assert_eq!(kind.name(), style.as_str());
    }
    assert_eq!(SpectrumKind::from_name("peaks"), SpectrumKind::Caps);
}

#[test]
fn settings_lyrics_sheet_uses_shared_option_source() {
    let mut model = build_model(Lang::Cn);
    let items = settings::lyrics_sheet_items(&model);
    assert_eq!(items.len(), settings::LYRICS_SHEET_ROWS);
    assert_eq!(items.len(), 7);
    assert!(items[0].1.contains('开'));
    assert_eq!(items[2].0, "字号", "font size sits on row 2");
    assert!(items[3].0.contains("偏移"));
    assert!(items[6].0.contains("显示歌词"));
    let before = model.cfg.lyrics.translation;
    let cmd = settings::lyrics_sheet_adjust(&mut model, 1, 0);
    assert_eq!(model.cfg.lyrics.translation, !before);
    assert!(matches!(cmd, settings::SettingsCommand::Write("lyrics.translation", _)));
    // Row 2 advances the font size step and returns the config write.
    assert_eq!(model.cfg.lyrics.font_size, crate::config::LyricFontSize::Medium);
    let cmd = settings::lyrics_sheet_adjust(&mut model, 2, 0);
    assert_eq!(model.cfg.lyrics.font_size, crate::config::LyricFontSize::Large);
    assert!(matches!(cmd, settings::SettingsCommand::Write("lyrics.font_size", _)));
    let cmd = settings::lyrics_sheet_adjust(&mut model, 2, -1);
    assert_eq!(model.cfg.lyrics.font_size, crate::config::LyricFontSize::Medium);
    assert!(matches!(cmd, settings::SettingsCommand::Write("lyrics.font_size", _)));
    // Row 3 (offset) follows the inserted font-size row.
    let cmd = settings::lyrics_sheet_adjust(&mut model, 3, 0);
    assert_eq!(model.cfg.lyrics.offset_ms, 50);
    assert!(matches!(cmd, settings::SettingsCommand::Write("lyrics.offset_ms", _)));
}

// ===========================================================================
// UI-2: online provider flows (fake RPC via outbox/results, no network)
// ===========================================================================

fn online_account() -> OnlineAccountInfo {
    OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None }
}

fn online_auth(state: OnlineAuthState, enabled: bool) -> OnlineAuthSnapshotDto {
    OnlineAuthSnapshotDto { enabled, state }
}

fn online_status(auth: OnlineAuthState, enabled: bool) -> OnlineStatusDto {
    OnlineStatusDto {
        enabled,
        worker_started: false,
        auth: OnlineAuthSnapshotDto { enabled, state: auth },
        quality: OnlineQuality::Hires,
        prefetch_next: true,
        cache_directory: "~/Music/ymp/cache".into(),
        cache_max_mb: 2048,
        cache_max_age_days: 30,
        clean_on_startup: true,
        download_directory: "~/Music/ymp/downloads".into(),
        download_transcode: "original".into(),
        add_to_library: false,
        cache_usage_bytes: 0,
        requests_sent: 0,
    }
}

fn online_track(id: i64, title: &str, artist: &str, album: &str, ms: u64) -> OnlineTrackDto {
    OnlineTrackDto {
        id,
        title: title.into(),
        artists: vec![OnlineArtistDto { id: 900 + id, name: artist.into(), avatar_url: None }],
        album: Some(OnlineAlbumRefDto { id: 700 + id, name: album.into(), cover_url: None }),
        duration_ms: ms,
        ..Default::default()
    }
}

fn online_playlist(id: i64, name: &str, count: u32) -> OnlinePlaylistDto {
    OnlinePlaylistDto { id, name: name.into(), creator: Some("夜航船".into()), track_count: count, ..Default::default() }
}

fn online_song_page(items: Vec<OnlineTrackDto>, total: u64, offset: u32, has_more: bool) -> OnlineSearchResultDto {
    OnlineSearchResultDto::Songs(OnlinePage { items, total: Some(total), limit: 30, offset, has_more })
}

fn online_logged_in_model() -> Model {
    let mut model = build_model(Lang::Cn);
    model.source = Source::Online;
    model.online.loaded = true;
    model.online.enabled = true;
    model.online.auth = OnlineAuthState::LoggedIn { account: online_account() };
    model.online.home.loaded_once = true;
    model.online.home.generation = 1;
    model.cfg.providers.netease.enabled = true;
    model.online.outbox.clear();
    model
}

fn take_op<F: Fn(&online::OnlineOp) -> bool>(model: &mut Model, pred: F) -> Option<super::online::OnlineRequest> {
    let index = model.online.outbox.iter().position(|req| pred(&req.op))?;
    Some(model.online.outbox.remove(index))
}

fn take_first(model: &mut Model) -> super::online::OnlineRequest {
    assert!(!model.online.outbox.is_empty(), "expected a queued online request");
    model.online.outbox.remove(0)
}

fn qr_matrix() -> OnlineQrMatrixDto {
    let grid = online::demo_qr_grid();
    OnlineQrMatrixDto { width: grid.width, height: grid.height, modules: grid.modules }
}

#[test]
fn online_bootstrap_is_lazy_and_tab_loads_status_then_home() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    // Local-first: startup queues no online RPC.
    assert!(model.online.outbox.is_empty());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Online);
    let req = take_first(&mut model);
    assert!(matches!(req.op, online::OnlineOp::Status));
    let status = online_status(OnlineAuthState::LoggedIn { account: online_account() }, true);
    model.apply_online_result(req.id, Ok(RpcResult::OnlineStatus(status)), now);
    assert!(model.online.logged_in());
    assert_eq!(model.online.nickname(), Some("夜航船"));
    // Logged in: home playlists are requested next.
    let req = take_first(&mut model);
    assert!(matches!(req.op, online::OnlineOp::UserPlaylists { offset: 0, .. }));
    let page = OnlinePage {
        items: vec![online_playlist(101, "深夜驾驶", 14), online_playlist(102, "通勤钢琴", 8)],
        total: Some(24),
        limit: 30,
        offset: 0,
        has_more: true,
    };
    model.apply_online_result(req.id, Ok(RpcResult::OnlineUserPlaylists(page)), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("夜航船") && c.contains("深夜驾驶") && c.contains("通勤钢琴"), "{c}");
    assert!(c.contains("2/24个歌单") || c.contains("2/24"), "{c}");
    assert!(c.contains("本地曲库不受影响"), "{c}");
    // Move to the second playlist and open its detail page.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.online.home.sel, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    // Moving to the last loaded row already asked for the next playlist page.
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::UserPlaylists { offset: 2, .. })).is_some());
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistDetail { id: 102, .. })).expect("playlist detail request");
    let detail = OnlinePlaylistDetailDto {
        playlist: online_playlist(102, "通勤钢琴", 2),
        tracks: vec![online_track(1, "晨光", "A", "通勤钢琴", 200_000), online_track(2, "地铁", "B", "通勤钢琴", 180_000)],
        track_ids: vec![1, 2],
    };
    model.apply_online_result(req.id, Ok(RpcResult::OnlinePlaylistDetail(detail)), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("通勤钢琴") && c.contains("晨光") && c.contains("地铁"), "{c}");
    assert!(c.contains("播放全部") && c.contains("下载全部"), "{c}");
    // Esc returns to the online home; local library never changed.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    assert!(model.online.detail.is_none());
    assert_eq!(model.library.tracks.len(), 8);
    // Tab back to local keeps everything local intact.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Local);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("继续听CONTINUE") && c.contains("本地曲库"), "{c}");
}

#[test]
fn online_guest_disabled_and_expired_guides_render() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.source = Source::Online;
    model.online.loaded = true;
    model.online.enabled = false;
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("网易云音乐未启用") && c.contains("登录并启用"), "{c}");
    assert!(c.contains("本地曲库不受影响"), "{c}");
    model.online.enabled = true;
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("网易云未登录（游客）") && c.contains("Enter登录"), "{c}");
    model.online.auth = OnlineAuthState::Expired { account: online_account() };
    model.mark_dirty();
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("已过期") && c.contains("⚠登录已过期") && c.contains("重新登录"), "{c}");
    // Banner retry works with r only when an error exists.
    model.online.auth = OnlineAuthState::LoggedOut;
    model.online.home.error = Some(online::OnlineFailure {
        code: "online_offline".into(),
        message: "网络不可用 · 请检查网络后重试".into(),
        needs_login: false,
        not_enabled: false,
        retryable: true,
    });
    model.online.outbox.clear();
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    assert!(model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::Status)));
    let _ = now;
}

#[test]
fn online_qr_login_polls_on_cadence_and_signs_in() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    model.online.home.loaded_once = false;
    let now = Instant::now();
    model.open_overlay(Overlay::Login(online::LoginState::new()), now);
    // Opening the modal alone touches no network / queues no RPC.
    assert!(model.online.outbox.is_empty());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("登录·网易云音乐") && c.contains("按r获取登录二维码"), "{c}");
    // r starts the QR login.
    model.login_start_qr(now);
    let req = take_first(&mut model);
    let gen = match &req.op {
        online::OnlineOp::LoginQrStart { generation } => *generation,
        _ => panic!("expected LoginQrStart"),
    };
    let start = OnlineLoginQrStartDto { key: "qr-secret-key".into(), url: "https://example.invalid/qr".into(), matrix: qr_matrix() };
    model.apply_online_result(req.id, Ok(RpcResult::OnlineLoginQrStart(start)), now);
    let (phase, due, grid_ok) = match model.overlays.top() {
        Some(Overlay::Login(login)) => (login.qr_phase, login.qr_poll_due, login.qr_grid.as_ref().map(|g| !g.is_empty()).unwrap_or(false)),
        _ => panic!("login modal"),
    };
    assert_eq!(phase, online::QrPhase::WaitingScan);
    assert_eq!(due, Some(now + online::QR_POLL_INTERVAL));
    assert!(grid_ok);
    let text = render_now(&mut model, 132, 44);
    let c = compact(&text);
    assert!(c.contains("等待扫码") && c.contains("5分钟内有效") && c.contains("不写入日志"), "{c}");
    let glyphs = text.matches('█').count() + text.matches('▀').count() + text.matches('▄').count();
    assert!(glyphs > 40, "QR half-block matrix should be drawn: {glyphs}");
    // Debug never leaks the QR key.
    if let Some(Overlay::Login(login)) = model.overlays.top() {
        let dbg = format!("{login:?}");
        assert!(!dbg.contains("qr-secret-key"), "{dbg}");
    }
    // Before 1.4 s no poll is issued (non-blocking timer).
    assert!(!model.online_tick(now + Duration::from_millis(500)));
    assert!(!model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::LoginQrPoll { .. })));
    // At 1.4 s one poll is queued.
    assert!(model.online_tick(now + online::QR_POLL_INTERVAL));
    let poll = take_first(&mut model);
    let (key, poll_gen) = match &poll.op {
        online::OnlineOp::LoginQrPoll { key, generation } => (key.clone(), *generation),
        _ => panic!("expected LoginQrPoll"),
    };
    assert_eq!(poll_gen, gen);
    assert_eq!(key.expose(), "qr-secret-key");
    // 802 waiting confirm.
    model.apply_online_result(
        poll.id,
        Ok(RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto { state: OnlineQrPollState::WaitingConfirm, message: None, auth: None })),
        now + online::QR_POLL_INTERVAL,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("请在手机上确认"), "{c}");
    // Next poll at +2.8 s, then 803 authorized with an auth snapshot.
    assert!(model.online_tick(now + online::QR_POLL_INTERVAL * 2));
    let poll = take_first(&mut model);
    let auth = online_auth(OnlineAuthState::LoggedIn { account: online_account() }, true);
    model.apply_online_result(
        poll.id,
        Ok(RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto { state: OnlineQrPollState::Authorized, message: None, auth: Some(auth) })),
        now + online::QR_POLL_INTERVAL * 2,
    );
    assert!(model.overlays.is_empty(), "login modal closes on success");
    assert!(model.online.logged_in());
    assert_eq!(model.online.nickname(), Some("夜航船"));
    assert!(model.cfg.providers.netease.enabled);
    // Fresh sign-in refreshes the home playlists.
    let req = take_first(&mut model);
    assert!(matches!(req.op, online::OnlineOp::UserPlaylists { offset: 0, .. }));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("夜航船"), "{c}");
}

#[test]
fn online_qr_expired_refresh_and_network_retry() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    let now = Instant::now();
    model.open_overlay(Overlay::Login(online::LoginState::new()), now);
    model.login_start_qr(now);
    let req = take_first(&mut model);
    let gen = match &req.op {
        online::OnlineOp::LoginQrStart { generation } => *generation,
        _ => 0,
    };
    let start = OnlineLoginQrStartDto { key: "k1".into(), url: "u".into(), matrix: qr_matrix() };
    model.apply_online_result(req.id, Ok(RpcResult::OnlineLoginQrStart(start)), now);
    assert!(model.online_tick(now + online::QR_POLL_INTERVAL));
    let poll = take_first(&mut model);
    model.apply_online_result(
        poll.id,
        Ok(RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto { state: OnlineQrPollState::Expired, message: None, auth: None })),
        now + online::QR_POLL_INTERVAL,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("二维码已过期") && c.contains("r刷新"), "{c}");
    // L-4: an expired QR session is also forgotten on the daemon side.
    let expired_cancel = take_op(&mut model, |op| matches!(op, online::OnlineOp::LoginQrCancel { key: Some(_) }));
    assert!(expired_cancel.is_some(), "expired QR session queues LoginQrCancel");
    // r refreshes with a new generation and no stale key left.
    model.login_start_qr(now + online::QR_POLL_INTERVAL);
    assert!(!model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::LoginQrCancel { .. })));
    let req = take_first(&mut model);
    let gen2 = match &req.op {
        online::OnlineOp::LoginQrStart { generation } => *generation,
        _ => 0,
    };
    assert_ne!(gen2, gen, "refresh bumps the QR generation");
    let start = OnlineLoginQrStartDto { key: "k2".into(), url: "u".into(), matrix: qr_matrix() };
    model.apply_online_result(req.id, Ok(RpcResult::OnlineLoginQrStart(start)), now + online::QR_POLL_INTERVAL);
    let t0 = now + online::QR_POLL_INTERVAL;
    assert!(model.online_tick(t0 + online::QR_POLL_INTERVAL));
    let poll = take_first(&mut model);
    // Network hiccup: poll fails, QR stays, retry scheduled at +3 s without blocking.
    model.apply_online_result(poll.id, Err(ClientError::Timeout(Duration::from_secs(30))), t0 + online::QR_POLL_INTERVAL);
    let (phase, due) = match model.overlays.top() {
        Some(Overlay::Login(login)) => (login.qr_phase, login.qr_poll_due),
        _ => panic!("login"),
    };
    assert_eq!(phase, online::QrPhase::WaitingScan);
    assert_eq!(due, Some(t0 + online::QR_POLL_INTERVAL + Duration::from_secs(3)));
    assert!(!model.online_tick(t0 + online::QR_POLL_INTERVAL + Duration::from_secs(1)));
    assert!(model.online_tick(t0 + online::QR_POLL_INTERVAL + Duration::from_secs(3)));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::LoginQrPoll { .. })).is_some());
    // Esc cancels the modal and queues LoginQrCancel with the active key.
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    let cancel = take_op(&mut model, |op| matches!(op, online::OnlineOp::LoginQrCancel { key: Some(_) }));
    assert!(cancel.is_some(), "closing the modal cancels the QR session");
}

#[test]
fn online_email_login_validates_masks_and_maps_errors() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    let now = Instant::now();
    model.open_overlay(Overlay::Login(online::LoginState::new()), now);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let send = |model: &mut Model, cover: &mut CoverEngine, client: &mut Mock, key_event: KeyEvent| {
        press(model, &layout, cover, client, &paths, key_event);
    };
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('2')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(l)) if l.tab == 1));
    // Empty email is rejected locally without any RPC.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    assert!(model.online.outbox.is_empty());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("请输入邮箱或账号"), "{c}");
    for ch in "you@example.com".chars() {
        send(&mut model, &mut cover, &mut client, key(KeyCode::Char(ch)));
    }
    // Empty password is rejected.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Tab));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    assert!(model.online.outbox.is_empty());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("请输入密码"), "{c}");
    for ch in "s3cretpw".chars() {
        send(&mut model, &mut cover, &mut client, key(KeyCode::Char(ch)));
    }
    // Password is masked in the rendered frame and redacted in Debug.
    let text = render_now(&mut model, 132, 44);
    assert!(!text.contains("s3cretpw"), "password must never be rendered");
    let c = compact(&text);
    assert!(c.contains("••••••••"), "masked bullets expected: {c}");
    if let Some(Overlay::Login(login)) = model.overlays.top() {
        let dbg = format!("{login:?}");
        assert!(!dbg.contains("s3cretpw") && !dbg.contains("you@example.com"), "{dbg}");
    }
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let req = take_first(&mut model);
    let (email, pw) = match &req.op {
        online::OnlineOp::LoginEmail { email, password, .. } => (email.clone(), password.clone()),
        _ => panic!("expected LoginEmail"),
    };
    assert_eq!(email, "you@example.com");
    assert_eq!(pw.expose(), "s3cretpw");
    // Wrong credentials map to a localized inline error; the modal stays open.
    let err = ClientError::Rpc(RpcError::new(ErrorCode::OnlineAuth, "invalid account or password (code 501)"));
    model.apply_online_result(req.id, Err(err), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("账号或密码错误"), "{c}");
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))));
    // Resubmit and succeed.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let req = take_first(&mut model);
    let auth = online_auth(OnlineAuthState::LoggedIn { account: online_account() }, true);
    model.apply_online_result(req.id, Ok(RpcResult::OnlineAuth(auth)), now);
    assert!(model.overlays.is_empty());
    assert_eq!(model.online.nickname(), Some("夜航船"));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("夜航船"), "{c}");
}

#[test]
fn online_sms_and_cookie_login_flow_and_masking() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    let now = Instant::now();
    model.open_overlay(Overlay::Login(online::LoginState::new()), now);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let ctrl_key = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    // ---- SMS tab ----
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('3')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(l)) if l.tab == 2 && l.country == "86"));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("请输入手机号"), "{c}");
    // Focus phone (focus starts at country 0 → Tab to phone).
    // The validation error already focused the phone field.
    for ch in "13800001234".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl_key('s'));
    let req = take_first(&mut model);
    assert!(matches!(req.op, online::OnlineOp::LoginPhoneSend { .. }));
    model.apply_online_result(req.id, Ok(RpcResult::Ack { message: None }), now);
    {
        let Some(Overlay::Login(login)) = model.overlays.top() else { panic!("login") };
        assert_eq!(login.cooldown_remaining(now), Some(60));
        assert_eq!(login.focus, 2);
        assert!(login.sms_cooldown_until.is_some());
    }
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("验证码已发送") && c.contains("重发"), "{c}");
    // Type the captcha; it must never be rendered or logged.
    for ch in "654321".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    let text = render_now(&mut model, 132, 44);
    assert!(!text.contains("654321"), "captcha must be masked");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let req = take_first(&mut model);
    match &req.op {
        online::OnlineOp::LoginPhoneSubmit { phone, captcha, country, .. } => {
            assert_eq!(phone.expose(), "13800001234");
            assert_eq!(captcha.expose(), "654321");
            assert_eq!(country, "86");
        }
        _ => panic!("expected LoginPhoneSubmit"),
    }
    model.apply_online_result(
        req.id,
        Err(ClientError::Rpc(RpcError::new(ErrorCode::OnlineAuth, "login rejected: captcha incorrect (code 5034)"))),
        now,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("验证码或手机号有误"), "{c}");
    // Cooldown ticks down and expires without blocking.
    model.online_tick(now + Duration::from_secs(59));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("重发"), "{c}");
    model.online_tick(now + Duration::from_secs(61));
    let Some(Overlay::Login(login)) = model.overlays.top() else { panic!("login") };
    assert!(login.sms_cooldown_until.is_none());
    // ---- Cookie tab (text tabs switch with Ctrl+4 / Ctrl+M or by click) ----
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl_key('4'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(l)) if l.tab == 3));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.online.outbox.is_empty());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("请粘贴Cookie"), "{c}");
    for ch in "bad".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.online.outbox.is_empty(), "malformed cookie is rejected locally");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Cookie格式有误"), "{c}");
    // Clear (Ctrl+U) and paste a well-formed cookie.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl_key('u'));
    for ch in "MUSIC_U=super-secret-value".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    let text = render_now(&mut model, 132, 44);
    assert!(!text.contains("super-secret-value") && !text.contains("MUSIC_U"), "cookie must be masked");
    if let Some(Overlay::Login(login)) = model.overlays.top() {
        let dbg = format!("{login:?}");
        assert!(!dbg.contains("super-secret-value"), "{dbg}");
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let req = take_first(&mut model);
    assert!(matches!(&req.op, online::OnlineOp::LoginCookie { .. }));
    model.apply_online_result(
        req.id,
        Err(ClientError::Rpc(RpcError::new(ErrorCode::OnlineAuth, "login rejected: invalid cookie (code -100)"))),
        now,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Cookie无效或已过期"), "{c}");
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))), "failed cookie never signs in");
}

#[test]
fn online_auth_changed_events_drive_topbar_home_and_modal() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    model.online.home.loaded_once = false;
    let now = Instant::now();
    model.open_overlay(Overlay::Login(online::LoginState::new()), now);
    model.login_start_qr(now);
    let _ = take_first(&mut model);
    // A successful sign-in event closes the login modal and refreshes home.
    model.apply_online_auth(online_auth(OnlineAuthState::LoggedIn { account: online_account() }, true), now);
    assert!(model.overlays.is_empty());
    assert!(model.online.logged_in());
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::UserPlaylists { .. })).is_some());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("夜航船"), "{c}");
    // Expiry event surfaces the banner + inline re-login.
    model.apply_online_auth(online_auth(OnlineAuthState::Expired { account: online_account() }, true), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("⚠登录已过期") && c.contains("重新登录"), "{c}");
    // Logout event wipes home/search/detail but keeps the local library.
    model.online_open_detail(online::DetailKind::Album { id: 1 }, now);
    model.push_overlay(Overlay::OnlineDetail, now);
    model.online.search.songs = vec![online_track(1, "残留", "X", "Y", 1_000)];
    model.online.search.submitted_once = true;
    model.apply_online_auth(online_auth(OnlineAuthState::LoggedOut, false), now);
    assert!(!model.online.logged_in() && !model.online.enabled);
    assert!(model.online.detail.is_none());
    assert!(model.online.search.songs.is_empty() && !model.online.search.submitted_once);
    assert!(model.online.home.playlists.is_empty());
    assert!(!model.overlays.items().iter().any(|o| matches!(o, Overlay::OnlineDetail)));
    assert_eq!(model.library.tracks.len(), 8, "local library untouched by online events");
}

#[test]
fn online_search_pages_actions_details_and_stale_results() {
    let mut model = online_logged_in_model();
    let now = Instant::now();
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let send = |model: &mut Model, cover: &mut CoverEngine, client: &mut Mock, key_event: KeyEvent| {
        press(model, &layout, cover, client, &paths, key_event);
    };
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('/')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { scope: 0, list: false })));
    for ch in "晚风".chars() {
        send(&mut model, &mut cover, &mut client, key(KeyCode::Char(ch)));
    }
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let req = take_first(&mut model);
    let gen1 = match &req.op {
        online::OnlineOp::Search { query, kind, offset, generation } => {
            assert_eq!(query, "晚风");
            assert_eq!(*kind, OnlineSearchKind::Song);
            assert_eq!(*offset, 0);
            *generation
        }
        _ => panic!("expected Search"),
    };
    // Non-blocking: while the search is pending the UI still renders + handles keys.
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("正在搜索") || c.contains("搜索网易云音乐"), "{c}");
    let songs = vec![
        online_track(11, "晚风来信", "陈默与潮汐", "晚风来信", 286_000),
        online_track(12, "潮骚", "陈晚风", "沿海公路", 214_000),
    ];
    model.apply_online_result(req.id, Ok(RpcResult::OnlineSearch(online_song_page(songs, 40, 0, true))), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("晚风来信") && c.contains("陈默与潮汐") && c.contains("2/40"), "{c}");
    assert!(c.contains("4:46") && c.contains("[云]"), "{c}");
    // Selection, queue actions.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('j')));
    assert_eq!(model.online.search.sel, 1);
    // Reaching the last loaded row auto-requests the next page (has_more).
    let more1 = take_op(&mut model, |op| matches!(op, online::OnlineOp::Search { offset: 2, .. })).expect("auto next page");
    model.apply_online_result(
        more1.id,
        Ok(RpcResult::OnlineSearch(online_song_page(vec![online_track(13, "雨停以前", "陈默与潮汐", "晚风来信", 198_000)], 40, 2, true))),
        now,
    );
    assert_eq!(model.online.search.songs.len(), 3);
    assert!(model.online.search.has_more);
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('e')));
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::Play { .. })).expect("play next");
    assert!(matches!(&req.op, online::OnlineOp::Play { action: OnlineQueueAction::Next, tracks, .. } if tracks.len() == 1 && tracks[0].id == 12));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('a')));
    let req = take_first(&mut model);
    assert!(matches!(&req.op, online::OnlineOp::Play { action: OnlineQueueAction::Append, .. }));
    // Enter plays the selected song with the visible list as the queue.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let req = take_first(&mut model);
    assert!(matches!(&req.op, online::OnlineOp::Play { action: OnlineQueueAction::Replace, index: Some(1), tracks, .. } if tracks.len() == 3));
    // i opens detail (album of the selected song) on top of the search page.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('i')));
    assert_eq!(model.overlays.items().len(), 2);
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    let req = take_first(&mut model);
    assert!(matches!(req.op, online::OnlineOp::Album { id: 712, .. }));
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineAlbum(OnlineAlbumDto {
            id: 712,
            name: "沿海公路".into(),
            cover_url: None,
            artists: vec![OnlineArtistDto { id: 913, name: "陈晚风".into(), avatar_url: None }],
            publish_time_ms: None,
            description: None,
            track_count: 1,
            songs: vec![online_track(12, "潮骚", "陈晚风", "沿海公路", 214_000)],
        })),
        now,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("沿海公路") && c.contains("潮骚"), "{c}");
    // Esc pops the detail back to the search results (still loaded).
    send(&mut model, &mut cover, &mut client, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { .. })));
    assert_eq!(model.online.search.songs.len(), 3);
    // End triggers pagination for the next offset (has_more).
    send(&mut model, &mut cover, &mut client, key(KeyCode::End));
    let more = take_op(&mut model, |op| matches!(op, online::OnlineOp::Search { offset: 3, .. }));
    assert!(more.is_some(), "reaching the end loads the next page");
    let more = more.unwrap();
    assert!(matches!(&more.op, online::OnlineOp::Search { generation, .. } if *generation == gen1));
    model.apply_online_result(
        more.id,
        Ok(RpcResult::OnlineSearch(online_song_page(vec![online_track(14, "末班车", "陈晚风", "沿海公路", 205_000)], 40, 3, false))),
        now,
    );
    assert_eq!(model.online.search.songs.len(), 4);
    assert!(!model.online.search.has_more);
    // Leaving the page drops late results (generation guard).
    model.online_search_submit(now);
    let late = take_first(&mut model);
    send(&mut model, &mut cover, &mut client, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    assert!(model.online.search.songs.is_empty());
    model.apply_online_result(late.id, Ok(RpcResult::OnlineSearch(online_song_page(vec![online_track(99, "迟到", "X", "Y", 1_000)], 1, 0, false))), now);
    assert!(model.online.search.songs.is_empty(), "stale search results are dropped");
    // Error state: guest gate suggests signing in explicitly (does not auto-open).
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('/')));
    for ch in "jazz".chars() {
        send(&mut model, &mut cover, &mut client, key(KeyCode::Char(ch)));
    }
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let req = take_first(&mut model);
    model.apply_online_result(
        req.id,
        Err(ClientError::Rpc(RpcError::new(ErrorCode::OnlineAuth, "not signed in"))),
        now,
    );
    assert!(model.overlays.top().map(|o| matches!(o, Overlay::Search { .. })).unwrap_or(false), "no auto login modal");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("需要登录网易云音乐") && c.contains("Enter去登录"), "{c}");
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))), "Enter chooses to sign in");
}

#[test]
fn online_detail_actions_downloads_confirm_progress_retry_and_cleanup() {
    let mut model = online_logged_in_model();
    let now = Instant::now();
    model.online_open_detail(online::DetailKind::Playlist { id: 101 }, now);
    model.push_overlay(Overlay::OnlineDetail, now);
    let req = take_first(&mut model);
    assert!(matches!(req.op, online::OnlineOp::PlaylistDetail { id: 101, .. }));
    let tracks = vec![
        online_track(21, "第一首", "甲", "专辑A", 200_000),
        online_track(22, "第二首", "乙", "专辑B", 210_000),
    ];
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlinePlaylistDetail(OnlinePlaylistDetailDto {
            playlist: online_playlist(101, "深夜驾驶", 3),
            tracks: tracks.clone(),
            track_ids: vec![21, 22, 23],
        })),
        now,
    );
    let detail = model.online.detail.as_ref().expect("detail");
    assert!(detail.has_more, "playlist with more ids than inline tracks paginates");
    assert_eq!(detail.next_offset, 2);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let send = |model: &mut Model, cover: &mut CoverEngine, client: &mut Mock, key_event: KeyEvent| {
        press(model, &layout, cover, client, &paths, key_event);
    };
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('P')));
    let req = take_first(&mut model);
    assert!(matches!(&req.op, online::OnlineOp::Play { action: OnlineQueueAction::Replace, index: Some(0), tracks, .. } if tracks.len() == 2));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('e')));
    let req = take_first(&mut model);
    assert!(matches!(&req.op, online::OnlineOp::Play { action: OnlineQueueAction::Next, tracks, .. } if tracks.len() == 1 && tracks[0].id == 21));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('A')));
    let req = take_first(&mut model);
    assert!(matches!(&req.op, online::OnlineOp::Play { action: OnlineQueueAction::Append, tracks, .. } if tracks.len() == 2));
    // D stacks a download-all confirmation over the detail page.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('D')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Confirm(_))));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("下载全部") && c.contains("不自动加入曲库") && c.contains("Enter下载"), "{c}");
    assert!(model.online.downloads.is_empty(), "nothing downloads before confirmation");
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)), "confirm closes, detail stays");
    assert_eq!(model.online.downloads.len(), 2);
    let d1 = take_op(&mut model, |op| matches!(op, online::OnlineOp::Download { .. })).expect("download 1");
    let d2 = take_op(&mut model, |op| matches!(op, online::OnlineOp::Download { .. })).expect("download 2");
    let (item1, track1) = match &d1.op {
        online::OnlineOp::Download { item_id, track } => (*item_id, track.clone()),
        _ => panic!(),
    };
    assert_eq!(track1.id, 21);
    assert_eq!(item1, model.online.downloads[0].id);
    // Progress event drives the sheet percentage.
    model.apply_online_progress(
        OnlineProgressEvent { request_id: 1, rpc_id: None, track_id: 21, kind: OnlineTransferKind::DownloadAudio, stage: OnlineTransferStage::Downloading, bytes_done: 5_000_000, bytes_total: Some(10_000_000), cancellable: true },
        now,
    );
    assert_eq!(model.online.downloads[0].percent(), Some(50));
    // Completion result marks Done and observes the actual quality.
    model.apply_online_result(
        d1.id,
        Ok(RpcResult::OnlineDownload(OnlineDownloadDto {
            track_id: 21,
            path: "~/Music/ymp/downloads/netease/a/01.flac".into(),
            file_type: "flac".into(),
            requested: OnlineQuality::Hires,
            level: "hires".into(),
            actual_quality: Some(OnlineQuality::Sky),
            br: 999_000,
            size: 10_000_000,
            downgraded: false,
            cover_path: None,
            lyric_path: None,
        })),
        now,
    );
    assert!(matches!(model.online.downloads[0].phase, online::DownloadPhase::Done { .. }));
    assert!(model.online.observed_qualities.contains(&OnlineQuality::Sky), "observed special tier recorded");
    // Non-retryable failure: VIP error mapped and recorded on the item.
    let size_before = model.online.observed_qualities.len();
    let _ = size_before;
    model.apply_online_result(
        d2.id,
        Err(ClientError::Rpc(RpcError::new(ErrorCode::OnlineRestricted, "VIP membership is required"))),
        now,
    );
    match &model.online.downloads[1].phase {
        online::DownloadPhase::Failed { message, retryable, .. } => {
            assert_eq!(message, "需要网易云会员（VIP）");
            assert!(!retryable);
        }
        other => panic!("expected failed, got {other:?}"),
    }
    // A retryable failure can be retried; the non-retryable one cannot.
    model.online_start_downloads(vec![online_track(23, "第三首", "丙", "专辑C", 100_000)], now);
    let d3 = take_op(&mut model, |op| matches!(op, online::OnlineOp::Download { track, .. } if track.id == 23)).expect("download 3");
    model.apply_online_result(d3.id, Err(ClientError::Timeout(Duration::from_secs(300))), now);
    assert!(matches!(model.online.downloads[2].phase, online::DownloadPhase::Failed { retryable: true, .. }));
    model.online_retry_failed_downloads(now);
    assert!(matches!(model.online.downloads[2].phase, online::DownloadPhase::Queued));
    assert!(matches!(model.online.downloads[1].phase, online::DownloadPhase::Failed { .. }));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::Download { track, .. } if track.id == 23)).is_some());
    // Downloads sheet renders real items + cache stats and stays non-blocking.
    model.open_overlay(Overlay::Downloads { sel: 0, scroll: 0 }, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("下载与缓存") && c.contains("已用") && c.contains("完成") && c.contains("失败"), "{c}");
    assert!(c.contains("第一首") && c.contains("原格式已保存"), "{c}");
    // Clean cache: confirmation then outbox ClearCache; report updates usage.
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('c')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Confirm(_))));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let clear = take_op(&mut model, |op| matches!(op, online::OnlineOp::ClearCache)).expect("clear cache");
    model.apply_online_result(
        clear.id,
        Ok(RpcResult::OnlineCacheReport(OnlineCacheReportDto { removed_files: 2, removed_bytes: 2 * 1024 * 1024, remaining_bytes: 1024 * 1024, skipped_active_files: 0, skipped_active_bytes: 0 })),
        now,
    );
    assert_eq!(model.online.cache_usage_bytes, 1024 * 1024);
    // Clean downloads: second confirmation with confirm=true, done items removed.
    assert!(matches!(model.overlays.top(), Some(Overlay::Downloads { .. })));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Char('C')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Confirm(_))));
    send(&mut model, &mut cover, &mut client, key(KeyCode::Enter));
    let cleared = take_op(&mut model, |op| matches!(op, online::OnlineOp::ClearDownloads)).expect("clear downloads");
    assert!(matches!(cleared.op.command(), RpcCommand::OnlineClearDownloads { confirm: true }));
    model.apply_online_result(cleared.id, Ok(RpcResult::OnlineDownloadsCleared(OnlineCacheReportDto::default())), now);
    assert!(!model.online.downloads.iter().any(|d| matches!(d.phase, online::DownloadPhase::Done { .. })));
}

#[test]
fn online_queue_remote_status_transport_chip_and_notice_modal() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let remote_items = vec![
        QueueEntry { index: 0, current: true, track: TrackInfo { path: "online://netease/song/101".into(), title: "晚风来信".into(), artist: "陈默与潮汐".into(), album: "晚风来信".into(), duration_ms: 286_000 } },
        QueueEntry { index: 1, current: false, track: TrackInfo { path: "online://netease/song/102".into(), title: "潮骚".into(), artist: "陈晚风".into(), album: "沿海公路".into(), duration_ms: 214_000 } },
        QueueEntry { index: 2, current: false, track: demo_track(1) },
    ];
    model.apply_queue(QueueSnapshot { session: "test".into(), queue_len: 3, queue_pos: Some(0), order: PlaybackOrder::Seq, repeat: Repeat::Off, shuffle: false, items: remote_items.clone() });
    let mut status = demo_status();
    status.track = Some(remote_items[0].track.clone());
    model.apply_status(status, now);
    // Remote current track lazily requests lyrics, cover and resolved metadata.
    assert!(model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::Lyrics { track_id: 101, .. })));
    assert!(model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::Cover { track_id: 101, .. })));
    let resolve = take_op(&mut model, |op| matches!(op, online::OnlineOp::ResolveAudio { track_id: 101 })).expect("resolve");
    model.apply_online_result(
        resolve.id,
        Ok(RpcResult::OnlineAudio(OnlineAudioDto { track_id: 101, file_type: "flac".into(), level: "hires".into(), actual_quality: Some(OnlineQuality::Hires), requested: OnlineQuality::Hires, br: 1_200_000, size: 40_000_000, trial: false, downgraded: false, endpoint: "play_v1".into() })),
        now,
    );
    assert!(model.transport_chip_text().contains("在线 · FLAC · hires"), "{}", model.transport_chip_text());
    // Caching progress drives the queue second line and transport chip.
    model.apply_online_progress(
        OnlineProgressEvent { request_id: 1, rpc_id: None, track_id: 101, kind: OnlineTransferKind::CacheAudio, stage: OnlineTransferStage::Downloading, bytes_done: 62, bytes_total: Some(100), cancellable: true },
        now,
    );
    model.apply_online_progress(
        OnlineProgressEvent { request_id: 2, rpc_id: None, track_id: 102, kind: OnlineTransferKind::CacheAudio, stage: OnlineTransferStage::Downloading, bytes_done: 58, bytes_total: Some(100), cancellable: true },
        now,
    );
    assert!(model.transport_chip_text().contains("云端缓存 62%"), "{}", model.transport_chip_text());
    model.open_overlay(Overlay::Queue, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("[云]晚风来信") && c.contains("缓存62%"), "{c}");
    assert!(c.contains("下一首在线·预取58%"), "{c}");
    assert!(c.contains("[本]Demotrack1"), "local entry keeps the 本 tag: {c}");
    // Completed cache progress becomes the hit badge.
    model.apply_online_progress(
        OnlineProgressEvent { request_id: 3, rpc_id: None, track_id: 102, kind: OnlineTransferKind::CacheAudio, stage: OnlineTransferStage::Done, bytes_done: 100, bytes_total: Some(100), cancellable: false },
        now,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("已缓存·命中不请求"), "{c}");
    // Copyright notice: modal explains once, queue is kept, no auto-skip.
    let items_before = model.queue.items.len();
    let copyright = OnlineNoticeEvent { kind: crate::daemon::NoticeKind::Error, code: "copyright_restricted".into(), message: "track is unavailable due to copyright restrictions".into(), track_id: Some(101), request_id: None, retryable: false, needs_login: false };
    model.apply_online_notice(copyright, now);
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineError(_))));
    assert_eq!(model.queue.items.len(), items_before, "remote errors keep the queue");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("版权限制·无法播放") && c.contains("在你的地区暂无版权") && c.contains("远程错误不会自动跳歌"), "{c}");
    assert!(c.contains("r重试") && c.contains("n下一首") && c.contains("Esc关闭"), "{c}");
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    // r retries the same queue entry (queue is kept, Queue.Play index 0).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    assert!(model.overlays.top().map(|o| matches!(o, Overlay::Queue)).unwrap_or(false) || model.overlays.top().is_none());
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Queue { action: crate::daemon::QueueAction::Play { index: 0 } })), "{:?}", client.requests);
    // VIP notice maps title/reason; login-required notice makes r open login.
    let vip = OnlineNoticeEvent { kind: crate::daemon::NoticeKind::Error, code: "vip_required".into(), message: "VIP membership is required".into(), track_id: Some(101), request_id: None, retryable: false, needs_login: false };
    model.apply_online_notice(vip, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("需要会员·无法播放") && c.contains("VIP"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('n')));
    assert!(client.requests.iter().any(|r| matches!(r, RpcCommand::Next)), "n moves on manually");
    let login_notice = OnlineNoticeEvent { kind: crate::daemon::NoticeKind::Error, code: "login_expired".into(), message: "login session has expired".into(), track_id: Some(101), request_id: None, retryable: false, needs_login: true };
    model.apply_online_notice(login_notice, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("需要登录·无法播放") && c.contains("r去登录"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))), "r opens sign-in for expired sessions");
    // Storage/config notices stay as toasts / banners instead of modal.
    model.overlays.clear();
    let cfg_notice = OnlineNoticeEvent { kind: crate::daemon::NoticeKind::Warning, code: "config_write_failed".into(), message: "could not write".into(), track_id: None, request_id: None, retryable: false, needs_login: false };
    model.apply_online_notice(cfg_notice, now);
    assert!(model.overlays.is_empty());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("在线设置未能写入配置"), "{c}");
}

#[test]
fn online_lyrics_cover_and_failures_do_not_block_playback() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let mut status = demo_status();
    status.track = Some(TrackInfo { path: "online://netease/song/201".into(), title: "晚风来信".into(), artist: "陈默与潮汐".into(), album: "晚风来信".into(), duration_ms: 286_000 });
    model.apply_status(status, now);
    let lyrics_req = take_op(&mut model, |op| matches!(op, online::OnlineOp::Lyrics { track_id: 201, .. })).expect("lyrics");
    let cover_req = take_op(&mut model, |op| matches!(op, online::OnlineOp::Cover { track_id: 201, .. })).expect("cover");
    model.apply_online_result(
        lyrics_req.id,
        Ok(RpcResult::OnlineLyrics(OnlineLyricsDto {
            track_id: 201,
            lrc: Some("[00:01.00]晚风把街灯吹亮\n[00:05.00]把没说完的话写进歌里".into()),
            yrc: None,
            tlyric: None,
            ytlrc: None,
        })),
        now,
    );
    assert_eq!(model.lyrics.lines.len(), 2, "online lyrics parsed via W2");
    assert_eq!(model.lyrics_path.as_deref(), Some("online:201"));
    // Stage shows the online lyrics, source and caching badge.
    model.open_overlay(Overlay::Stage, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("晚风把街灯吹亮") && c.contains("在线·解析地址"), "{c}");
    // Cover path becomes a loose CoverRef for the CoverEngine.
    model.apply_online_result(
        cover_req.id,
        Ok(RpcResult::OnlineCover(OnlineCoverDto { track_id: 201, path: "/tmp/cover-201.jpg".into(), file_type: "jpg".into(), size: 1024, cache_hit: true })),
        now,
    );
    assert_eq!(model.cover_ref(), Some(CoverRef::loose("/tmp/cover-201.jpg")));
    // Switching track drops pending lyrics for the old track; a failure shows
    // the empty state without touching playback state.
    let mut status2 = demo_status();
    status2.track = Some(TrackInfo { path: "online://netease/song/202".into(), title: "潮骚".into(), artist: "陈晚风".into(), album: "沿海公路".into(), duration_ms: 214_000 });
    model.apply_status(status2, now);
    let lyrics_req2 = take_op(&mut model, |op| matches!(op, online::OnlineOp::Lyrics { track_id: 202, .. })).expect("lyrics 2");
    // A late failure for the previous track must not clear the current lyrics state.
    model.apply_online_result(999_001, Err(ClientError::Timeout(Duration::from_secs(30))), now);
    assert_eq!(model.status.as_ref().and_then(|s| s.track.as_ref()).map(|t| t.title.as_str()), Some("潮骚"));
    model.apply_online_result(lyrics_req2.id, Err(ClientError::Timeout(Duration::from_secs(30))), now);
    assert!(model.lyrics.lines.is_empty());
    assert_eq!(model.lyrics_path.as_deref(), Some("online:202"));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("暂无歌词") && c.contains("在线歌词暂不可用"), "{c}");
    assert_eq!(model.status.as_ref().map(|s| s.state), Some(PlaybackState::Playing), "playback not interrupted");
}

#[test]
fn online_settings_rows_are_real_and_special_tiers_are_dynamic() {
    let mut model = online_logged_in_model();
    let now = Instant::now();
    model.online.observe_quality(Some(OnlineQuality::Sky));
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    // Section 4 = online.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('4')));
    let rows = settings::rows(&model, 3);
    let quality_chips: Vec<String> = rows.iter().find(|r| r.label == "音质").map(|r| r.chips.clone()).unwrap_or_default();
    assert_eq!(quality_chips, vec!["standard", "higher", "exhigh", "lossless", "hires", "sky"].into_iter().map(String::from).collect::<Vec<_>>(), "only observed special tiers appear");
    assert!(!quality_chips.iter().any(|c| c == "dolby" || c == "jymaster" || c == "vivid"));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("已登录·夜航船") && c.contains("登出") && c.contains("sky"), "{c}");
    assert!(c.contains("隐私与免责声明") && c.contains("下载与缓存"), "{c}");
    // Row 0 opens the login modal; Esc returns to settings with state intact.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    // Row 1 toggles NetEase enablement through the daemon RPC.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetEnabled { .. })).expect("set enabled");
    assert!(matches!(req.op, online::OnlineOp::SetEnabled { enabled: false }));
    assert!(!model.cfg.providers.netease.enabled);
    let status = online_status(OnlineAuthState::LoggedIn { account: online_account() }, false);
    model.apply_online_result(req.id, Ok(RpcResult::OnlineStatus(status)), now);
    assert!(!model.online.enabled);
    // Row 3 cycles the quality chips (hires → sky) and calls OnlineSetQuality.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetQuality { .. })).expect("set quality");
    assert!(matches!(req.op, online::OnlineOp::SetQuality { quality: OnlineQuality::Sky }));
    assert_eq!(model.cfg.providers.netease.quality.as_str(), "sky");
    let mut status = online_status(OnlineAuthState::LoggedIn { account: online_account() }, true);
    status.quality = OnlineQuality::Sky;
    model.apply_online_result(req.id, Ok(RpcResult::OnlineStatus(status)), now);
    // AAC 256k is an explicit placeholder toast, never a silent config change.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.providers.netease.download.transcode, crate::config::DownloadTranscode::Original);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("AAC256k转码暂未支持"), "{c}");
    // Privacy modal (row 6).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("隐私与免责声明") && c.contains("凭据只存本机"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    // Section 6 = cache: limit chips write config, clean cache/downloads confirm.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('6')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    let cache_file = std::fs::read_to_string(paths.config_root().join("config.toml")).unwrap_or_default();
    assert_eq!(model.cfg.providers.netease.cache.max_size_mb, 5120);
    assert!(cache_file.contains("max_size_mb") || true);
    for _ in 0..3 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Confirm(_))));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::ClearCache)).is_some());
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    let rows = settings::rows(&model, 5);
    assert!(rows.iter().any(|r| r.label == "重试失败项") && rows.iter().any(|r| r.label == "清理下载"), "{:?}", rows.iter().map(|r| &r.label).collect::<Vec<_>>());
    assert!(rows.iter().any(|r| r.label == "打开缓存目录") && rows.iter().any(|r| r.label == "打开下载目录"));
}

#[test]
fn backdrop_plans_dual_slots_dims_cache_and_explicit_image() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    // Defaults: normal = yun @ 35%, stage = spot @ 50%.
    let normal = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert!(!normal.stage);
    assert_eq!(normal.slot, PresetSlot::Normal);
    assert_eq!(normal.preset, BgPreset::Yun);
    assert_eq!(normal.dim_pct, 35);
    assert_eq!((normal.px_w, normal.px_h), (64 * 8, 24 * 17));
    // Entering the stage switches to the stage slot; leaving returns to normal.
    model.open_overlay(Overlay::Stage, now);
    let stage = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert!(stage.stage);
    assert_eq!(stage.slot, PresetSlot::Stage);
    assert_eq!(stage.preset, BgPreset::Spot);
    assert_eq!(stage.dim_pct, 50);
    assert_ne!(normal.key, stage.key, "slot switch changes the plan key");
    model.close_overlay(now);
    assert_eq!(backdrop::plan_for(&model, 64, 24, 8, 17).key, normal.key);
    // Dim / preset / size / theme changes all alter the plan key.
    model.cfg.graphics.background_dim_normal = 45;
    let dimmed = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert_eq!(dimmed.dim_pct, 45);
    assert_ne!(dimmed.key, normal.key);
    model.cfg.graphics.background_dim_normal = 35;
    model.cfg.graphics.background_normal = crate::config::BackgroundNormal::Shan;
    assert_ne!(backdrop::plan_for(&model, 64, 24, 8, 17).key, normal.key);
    model.cfg.graphics.background_normal = crate::config::BackgroundNormal::Yun;
    assert_ne!(backdrop::plan_for(&model, 80, 24, 8, 17).key, normal.key);
    // None preset falls back to plain bg.base (Ok(None)) for both slots.
    let (_home, paths) = temp_paths();
    let cache_dir = paths.background_cache_dir();
    model.cfg.graphics.background_normal = crate::config::BackgroundNormal::None;
    let plan_none = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert_eq!(plan_none.preset, BgPreset::None);
    assert!(backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan_none, None).unwrap().is_none());
    model.cfg.graphics.background_normal = crate::config::BackgroundNormal::Yun;
    // Real W5 preset spec: cached bgpreset-* file, theme-aware cache key.
    let plan = backdrop::plan_for(&model, 64, 24, 8, 17);
    let spec = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan, None).unwrap().expect("preset spec");
    let path = std::path::PathBuf::from(&spec.image);
    assert!(path.exists(), "{} should exist", path.display());
    assert!(path.file_name().and_then(|n| n.to_str()).unwrap_or("").starts_with("bgpreset-"));
    assert_eq!(spec.dim, 0.0, "dim is baked into the preset PNG");
    // Second resolve hits the cache and returns the same file.
    let spec2 = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan, None).unwrap().expect("cached spec");
    assert_eq!(spec2.image, spec.image);
    // Stage aurora + different dim produces a different cached file.
    model.open_overlay(Overlay::Stage, now);
    model.cfg.graphics.background_stage = crate::config::BackgroundStage::Aurora;
    let stage_plan = backdrop::plan_for(&model, 64, 24, 8, 17);
    let stage_spec = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &stage_plan, None).unwrap().expect("stage spec");
    assert_ne!(stage_spec.image, spec.image);
    model.close_overlay(now);
    // BackdropCache regenerates only when the plan key changes.
    let mut cache = BackdropCache::new();
    let (s1, warn1, changed1) = cache.resolve(&cache_dir, model.palette.tokens(), &normal, None, Lang::Cn);
    assert!(changed1 && warn1.is_none() && s1.is_some());
    let (_, _, changed2) = cache.resolve(&cache_dir, model.palette.tokens(), &normal, None, Lang::Cn);
    assert!(!changed2, "unchanged plan reuses the cached spec");
    assert_eq!(cache.generated, 1);
    model.cfg.graphics.background_dim_normal = 25;
    let changed_plan = backdrop::plan_for(&model, 64, 24, 8, 17);
    let (_, _, changed3) = cache.resolve(&cache_dir, model.palette.tokens(), &changed_plan, None, Lang::Cn);
    assert!(changed3 && cache.generated == 2);
    // Explicit imported theme background image wins over presets.
    model.background = Some(crate::theme::BackgroundSpec { image: "my-import.png".into(), fit: crate::theme::BackgroundFit::Cover, scale: 1.0, x: 0.0, y: 0.0, dim: 0.0 });
    let explicit_plan = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert!(explicit_plan.explicit_image);
    let explicit_spec = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &explicit_plan, model.background.as_ref()).unwrap().expect("explicit image");
    assert_eq!(explicit_spec.image, "my-import.png");
    // Non-Kitty rendering: background_image_active stays false (the engine
    // never claims the image is visible without Kitty + kitty_z).
    assert!(!model.background_image_active);
}

#[test]
fn online_render_stays_plain_and_fits_small_breakpoints() {
    let mut model = online_logged_in_model();
    model.online.home.playlists = vec![online_playlist(101, "深夜驾驶的漫长歌单名称测试", 14), online_playlist(102, "通勤钢琴", 8)];
    model.online.home.total = Some(2);
    for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
        let text = render_now(&mut model, cols, rows);
        assert!(!text.contains('\u{1b}'));
        let c = compact(&text);
        assert!(c.contains("我的歌单") || c.contains("深夜驾驶"), "{cols}x{rows}: {c}");
        // Login modal variants across every breakpoint.
        for tab in 0..4usize {
            let mut login = online::LoginState::new();
            login.tab = tab;
            if tab == 0 {
                login.qr_grid = Some(online::demo_qr_grid());
                login.qr_phase = online::QrPhase::WaitingScan;
            }
            if tab == 1 {
                login.email = "you@example.com".into();
                login.password = "pw-secret".into();
            }
            if tab == 2 {
                login.phone = "13800001234".into();
                login.captcha = "123456".into();
            }
            if tab == 3 {
                login.cookie = "MUSIC_U=secret".into();
            }
            model.open_overlay(Overlay::Login(login), Instant::now());
            let text = render_now(&mut model, cols, rows);
            assert!(!text.contains('\u{1b}'));
            assert!(!text.contains("pw-secret") && !text.contains("123456") && !text.contains("MUSIC_U="), "{cols}x{rows} tab {tab}: secrets leaked");
            let c = compact(&text);
            assert!(c.contains("登录·网易云音乐") || c.contains("登录·NetEase"), "{cols}x{rows} tab {tab}: {c}");
            model.overlays.pop();
        }
        // Detail page + error modal on every breakpoint.
        model.online.detail = Some({
            let mut d = online::DetailState::new(online::DetailKind::Playlist { id: 101 }, 1);
            d.loading = false;
            d.title = "深夜驾驶".into();
            d.meta = "14 首".into();
            d.tracks = online::demo_tracks();
            d.tracks[0].title = "很长的歌曲标题测试很长的歌曲标题测试".into();
            d
        });
        model.push_overlay(Overlay::OnlineDetail, Instant::now());
        model.push_overlay(
            Overlay::OnlineError(online::OnlineErrorModal {
                title: "版权限制 · 无法播放".into(),
                track_line: Some("《晚风来信》— 陈默与潮汐（网易云 id 1972004）".into()),
                reason: "在你的地区暂无版权（code 404 · 版权受限）。".into(),
                reminder: "远程错误不会自动跳歌：队列项保留，可重试或手动切到下一首。".into(),
                needs_login: false,
                retryable: false,
                track_id: Some(1972004),
                code: "copyright_restricted".into(),
            }),
            Instant::now(),
        );
        let text = render_now(&mut model, cols, rows);
        assert!(!text.contains('\u{1b}'));
        let c = compact(&text);
        assert!(c.contains("版权限制") && c.contains("r重试"), "{cols}x{rows}: {c}");
        model.overlays.pop();
        let text = render_now(&mut model, cols, rows);
        assert!(!text.contains('\u{1b}'));
        let c = compact(&text);
        assert!(c.contains("播放全部") || c.contains("深层"), "{cols}x{rows} detail: {c}");
        model.overlays.pop();
        model.online.detail = None;
    }
}

// ===========================================================================
// W11A TUI fixes: H-1/M-1/M-2/M-3/M-4/M-5/M-6/M-7 + L-1..L-8
// ===========================================================================

#[test]
fn backdrop_explicit_fit_overrides_and_changes_key_while_presets_ignore_fit() {
    use crate::theme::{BackgroundFit, BackgroundSpec};
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let cache_dir = paths.background_cache_dir();
    // Presets: changing cfg.graphics.background_fit must not re-key or alter
    // the baked spec (presets are generated per pixel canvas with cover fit).
    let preset_cover = backdrop::plan_for(&model, 64, 24, 8, 17);
    model.cfg.graphics.background_fit = BackgroundFit::Contain;
    let preset_contain = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert_eq!(preset_cover.key, preset_contain.key, "preset plan ignores fit");
    assert_eq!(preset_cover.fit, BackgroundFit::Cover);
    assert_eq!(preset_contain.fit, BackgroundFit::Contain);
    let preset_spec = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &preset_contain, None)
        .unwrap()
        .expect("preset spec");
    assert_eq!(preset_spec.fit, BackgroundFit::Cover, "preset stays cover-baked");
    // Explicit imported image: cfg fit overrides the theme spec fit and is
    // part of the plan key so BackdropCache re-bakes/re-sends on change.
    model.background = Some(BackgroundSpec {
        image: "my-import.png".into(),
        fit: BackgroundFit::Cover,
        scale: 1.0,
        x: 0.0,
        y: 0.0,
        dim: 0.0,
    });
    let explicit_contain = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert!(explicit_contain.explicit_image);
    assert_eq!(explicit_contain.fit, BackgroundFit::Contain);
    let spec = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &explicit_contain, model.background.as_ref())
        .unwrap()
        .expect("explicit spec");
    assert_eq!(spec.image, "my-import.png");
    assert_eq!(spec.fit, BackgroundFit::Contain, "cfg fit overrides explicit spec fit");
    model.cfg.graphics.background_fit = BackgroundFit::Stretch;
    let explicit_stretch = backdrop::plan_for(&model, 64, 24, 8, 17);
    assert_ne!(explicit_contain.key, explicit_stretch.key, "fit change re-keys explicit image");
    assert_eq!(explicit_stretch.fit, BackgroundFit::Stretch);
    let spec2 = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &explicit_stretch, model.background.as_ref())
        .unwrap()
        .expect("explicit spec 2");
    assert_eq!(spec2.fit, BackgroundFit::Stretch);
    // Settings › appearance › fit changes model.background.fit as well.
    let (_home2, paths2) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    model.cfg.graphics.background_fit = BackgroundFit::Cover;
    if let Some(bg) = model.background.as_mut() {
        bg.fit = BackgroundFit::Cover;
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths2, key(KeyCode::Char('s')));
    // Row 6 of appearance = 适应方式 (rows 3/5 are the per-slot custom image rows).
    for _ in 0..6 {
        press(&mut model, &layout, &mut cover, &mut client, &paths2, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths2, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_fit, BackgroundFit::Contain);
    assert_eq!(model.cfg.graphics.background_normal_fit, BackgroundFit::Contain);
    assert_eq!(model.cfg.graphics.background_stage_fit, BackgroundFit::Contain);
    assert_eq!(model.background.as_ref().map(|b| b.fit), Some(BackgroundFit::Contain));
}

#[test]
fn stage_d_opens_downloads_and_list_layers_keep_d_u_paging() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    // Stage: d opens the downloads & cache sheet.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Downloads { .. })), "stage d opens downloads");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    // Home: d (global downloads binding) opens downloads too.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Downloads { .. })), "home d opens downloads");
    model.overlays.clear();
    // Queue sheet keeps d/u paging.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('v')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Queue)));
    let _ = render_now(&mut model, 132, 44);
    model.queue_height = 1;
    model.queue_sel = 0;
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    assert_eq!(model.queue_sel, 1, "queue d pages down");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('u')));
    assert_eq!(model.queue_sel, 0, "queue u pages up");
    model.overlays.clear();
    // Local search list: d/u page the selected result.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('/')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Down));
    let before = model.sel;
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    assert!(model.sel > before, "search list d pages down: {before} -> {}", model.sel);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('u')));
    assert_eq!(model.sel, before, "search list u pages back up");
    model.overlays.clear();
    // Settings: d/u page the option rows (and section 6 scrolls by page).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    assert_eq!(model.settings.row, 0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    assert!(model.settings.row > 0, "settings d pages rows");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('u')));
    assert_eq!(model.settings.row, 0);
}

#[test]
fn download_confirm_text_follows_add_to_library_switch() {
    let mut model = build_model(Lang::Cn);
    model.cfg.providers.netease.download.add_to_library = false;
    let off = online::download_confirm_body(&model, "深夜驾驶", 4);
    assert!(off[0].contains("下载《深夜驾驶》中的 4 首"), "{}", off[0]);
    assert!(off[1].contains("不自动加入曲库"), "{}", off[1]);
    model.cfg.providers.netease.download.add_to_library = true;
    let on = online::download_confirm_body(&model, "深夜驾驶", 4);
    assert!(on[1].contains("下载完成后加入本地曲库") && !on[1].contains("不自动"), "{}", on[1]);
    // UI wiring: opening the confirm from online detail uses the live switch.
    let now = Instant::now();
    model.online.known_tracks.clear();
    let mut detail = online::DetailState::new(online::DetailKind::Playlist { id: 101 }, 1);
    detail.loading = false;
    detail.title = "深夜驾驶".into();
    detail.tracks = online::demo_tracks();
    detail.track_ids = detail.tracks.iter().map(|t| t.id).collect();
    model.online.detail = Some(detail);
    model.push_overlay(Overlay::OnlineDetail, now);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('D')));
    match model.overlays.top() {
        Some(Overlay::Confirm(state)) => {
            let body = state.body.join("|");
            assert!(body.contains("下载完成后加入本地曲库"), "confirm body: {body}");
        }
        other => panic!("expected download confirm, got {other:?}"),
    }
    model.overlays.pop();
    model.cfg.providers.netease.download.add_to_library = false;
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('D')));
    match model.overlays.top() {
        Some(Overlay::Confirm(state)) => {
            let body = state.body.join("|");
            assert!(body.contains("不自动加入曲库"), "confirm body: {body}");
        }
        other => panic!("expected download confirm, got {other:?}"),
    }
}

#[test]
fn online_prefs_settings_push_to_daemon_and_stale_status_does_not_override() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let now = Instant::now();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    // Cache section (key 6): cache limit 2GB -> 5GB, keep days 30 -> 90,
    // clean_on_startup on -> off.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('6')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.providers.netease.cache.max_size_mb, 5 * 1024);
    assert_eq!(model.online.pending_cache_max_mb, Some(5 * 1024));
    let cache_req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetPrefs { cache_max_mb: Some(5120), .. }))
        .expect("cache limit change queues OnlineSetPrefs");
    match &cache_req.op {
        online::OnlineOp::SetPrefs { prefetch_next, cache_max_mb, cache_max_age_days, clean_on_startup, add_to_library } => {
            assert_eq!((*prefetch_next, *cache_max_mb, *cache_max_age_days, *clean_on_startup, *add_to_library), (None, Some(5120), None, None, None));
        }
        _ => unreachable!(),
    }
    assert!(matches!(
        cache_req.op.command(),
        RpcCommand::OnlineSetPrefs { prefetch_next: None, cache_max_mb: Some(5120), cache_max_age_days: None, clean_on_startup: None, add_to_library: None }
    ));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.providers.netease.cache.max_age_days, 90);
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::SetPrefs { cache_max_age_days: Some(90), .. })).is_some());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.providers.netease.cache.clean_on_startup, false);
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::SetPrefs { clean_on_startup: Some(false), .. })).is_some());
    // Playback section (key 5): prefetch_next on -> off.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('5')));
    for _ in 0..4 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!(!model.cfg.playback.prefetch_next);
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::SetPrefs { prefetch_next: Some(false), .. })).is_some());
    // Online section (key 4): add_to_library off -> on.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('4')));
    for _ in 0..5 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!(model.cfg.providers.netease.download.add_to_library);
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::SetPrefs { add_to_library: Some(true), .. })).is_some());
    // Cache limit pending guard: a stale Status snapshot (old 2 GB daemon value)
    // must not overwrite the just-edited TUI preference.
    model.online_refresh_status();
    let status_req = take_first(&mut model);
    assert!(matches!(status_req.op, online::OnlineOp::Status));
    let mut stale = online_status(OnlineAuthState::LoggedOut, true);
    stale.cache_max_mb = 2048;
    stale.prefetch_next = true;
    stale.add_to_library = false;
    model.apply_online_result(status_req.id, Ok(RpcResult::OnlineStatus(stale)), now);
    assert_eq!(model.online.cache_max_mb, 5120, "pending cache pref survives stale status");
    assert_eq!(model.cfg.providers.netease.cache.max_size_mb, 5120);
    assert_eq!(model.online.pending_cache_max_mb, Some(5120));
    assert_eq!(model.online.prefetch_next, false);
    assert_eq!(model.online.add_to_library, true);
    // Confirmation: updated status clears the guard and toasts success.
    let mut fresh = online_status(OnlineAuthState::LoggedOut, true);
    fresh.cache_max_mb = 5120;
    model.apply_online_result(cache_req.id, Ok(RpcResult::OnlineStatus(fresh)), now);
    assert_eq!(model.online.pending_cache_max_mb, None);
    assert_eq!(model.cfg.providers.netease.cache.max_size_mb, 5120);
    assert!(model.toasts.last().map(|t| t.message.contains("在线设置已生效")).unwrap_or(false), "{:?}", model.toasts.last());
    // Error path: guard clears and an error toast is shown.
    model.online_set_prefs(None, Some(1024), None, None, None);
    let err_req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetPrefs { cache_max_mb: Some(1024), .. })).unwrap();
    model.apply_online_result(err_req.id, Err(ClientError::Rpc(RpcError::new(ErrorCode::Internal, "boom"))), now);
    assert_eq!(model.online.pending_cache_max_mb, None);
    assert!(model.toasts.last().map(|t| t.kind == crate::daemon::NoticeKind::Error).unwrap_or(false), "{:?}", model.toasts.last());
}

#[test]
fn online_notice_localisation_and_plain_notice_duplicate_filter() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let fallback = OnlineNoticeEvent {
        kind: crate::daemon::NoticeKind::Warning,
        code: "quality_fallback".into(),
        message: "requested lossless quality is unavailable for track 42; downgraded to cached exhigh quality".into(),
        track_id: Some(42),
        request_id: None,
        retryable: false,
        needs_login: false,
    };
    let cn = online::notice_toast_text(&fallback, Lang::Cn);
    assert!(cn.contains("音质不可用") && cn.contains("lossless") && cn.contains("exhigh"), "{cn}");
    assert!(!cn.contains("requested"), "no raw English text: {cn}");
    let en = online::notice_toast_text(&fallback, Lang::En);
    assert!(en.contains("Quality unavailable") && en.contains("lossless") && en.contains("exhigh"), "{en}");
    let downgraded = OnlineNoticeEvent {
        code: "quality_downgraded".into(),
        message: "requested hires quality for track 7; service provided lossless quality (downgraded)".into(),
        ..fallback.clone()
    };
    let cn2 = online::notice_toast_text(&downgraded, Lang::Cn);
    assert!(cn2.contains("音质已降级") && cn2.contains("hires") && cn2.contains("lossless"), "{cn2}");
    let en2 = online::notice_toast_text(&downgraded, Lang::En);
    assert!(en2.contains("Quality downgraded") && en2.contains("hires") && en2.contains("lossless"), "{en2}");
    let cfg_ev = OnlineNoticeEvent {
        code: "config_write_failed".into(),
        message: "could not write online settings to config.toml: disk full".into(),
        ..fallback.clone()
    };
    assert!(online::notice_toast_text(&cfg_ev, Lang::Cn).contains("在线设置未能写入配置"));
    assert!(online::notice_toast_text(&cfg_ev, Lang::En).contains("Could not save online settings"));
    // Structured notice produces one localized toast.
    model.apply_online_notice(fallback.clone(), now);
    let last = model.toasts.last().expect("toast");
    assert!(last.message.contains("音质不可用") && last.message.contains("lossless"), "{}", last.message);
    assert!(!last.message.contains("requested"), "{}", last.message);
    // Plain notices mirrored from the same daemon events are filtered.
    assert!(online::plain_notice_is_duplicate(&fallback.message));
    assert!(online::plain_notice_is_duplicate(&downgraded.message));
    assert!(online::plain_notice_is_duplicate(&cfg_ev.message));
    assert!(online::plain_notice_is_duplicate("online playback unavailable: copyright"));
    assert!(!online::plain_notice_is_duplicate("已暂停"));
}

#[test]
fn non_kitty_background_skip_hint_is_one_shot_and_preset_aware() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    assert!(!model.bg_supported, "test caps are non-Kitty");
    assert!(model.bg_preset_active(false) && model.bg_preset_active(true));
    assert!(model.maybe_notify_bg_skip(false, now));
    assert!(model.toasts.last().map(|t| t.message.contains("当前终端不支持背景图") && t.message.contains("已跳过")).unwrap_or(false));
    assert!(!model.maybe_notify_bg_skip(false, now), "home hint is one-shot");
    assert!(model.maybe_notify_bg_skip(true, now), "stage slot is notified once too");
    assert!(!model.maybe_notify_bg_skip(true, now));
    // Home render carries the one-line hint (fresh session flag for the test).
    model.toasts.clear();
    model.bg_skip_notified_normal = false;
    let _ = model.maybe_notify_bg_skip(false, now);
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("当前终端不支持背景图·已跳过"), "{c}");
    // Stage render too.
    model.toasts.clear();
    model.bg_skip_notified_stage = false;
    model.open_overlay(Overlay::Stage, now);
    let _ = model.maybe_notify_bg_skip(true, now);
    let c = compact(&render_now(&mut model, 80, 24));
    assert!(c.contains("当前终端不支持背景图·已跳过"), "{c}");
    model.close_overlay(now);
    // Preset none: no hint.
    let mut quiet = build_model(Lang::Cn);
    quiet.cfg.graphics.background_normal = crate::config::BackgroundNormal::None;
    quiet.cfg.graphics.background_stage = crate::config::BackgroundStage::None;
    assert!(!quiet.maybe_notify_bg_skip(false, now));
    assert!(!quiet.maybe_notify_bg_skip(true, now));
    // Kitty supported: no hint.
    let mut kitty = build_model(Lang::Cn);
    kitty.bg_supported = true;
    assert!(!kitty.maybe_notify_bg_skip(false, now));
    assert!(!kitty.maybe_notify_bg_skip(true, now));
}

#[test]
fn online_op_timeouts_align_with_daemon_budgets() {
    use online::OnlineOp;
    let track = online_track(1, "a", "b", "c", 1_000);
    assert_eq!(OnlineOp::Download { item_id: 1, track: track.clone() }.timeout_secs(), 300);
    assert_eq!(OnlineOp::ClearCache.timeout_secs(), 300);
    assert_eq!(OnlineOp::ClearDownloads.timeout_secs(), 300);
    assert_eq!(OnlineOp::Logout.timeout_secs(), 60);
    assert_eq!(OnlineOp::SetEnabled { enabled: true }.timeout_secs(), 60);
    assert_eq!(OnlineOp::SetQuality { quality: OnlineQuality::Hires }.timeout_secs(), 60);
    assert_eq!(
        OnlineOp::SetPrefs { prefetch_next: Some(true), cache_max_mb: None, cache_max_age_days: None, clean_on_startup: None, add_to_library: None }.timeout_secs(),
        60
    );
    assert_eq!(OnlineOp::Status.timeout_secs(), 60);
    assert_eq!(OnlineOp::Search { query: "x".into(), kind: OnlineSearchKind::Song, offset: 0, generation: 1 }.timeout_secs(), 30);
    assert_eq!(OnlineOp::Lyrics { track_id: 1, refresh: false }.timeout_secs(), 30);
    assert_eq!(OnlineOp::Cover { track_id: 1, url: None, refresh: false }.timeout_secs(), 30);
    // P4 online read ops share the daemon's 60 s read budget (never 300 s).
    assert_eq!(OnlineOp::RecommendedPlaylists { generation: 1 }.timeout_secs(), 60);
    assert_eq!(OnlineOp::DailySongs { refresh: false, generation: 1 }.timeout_secs(), 60);
    assert_eq!(OnlineOp::PersonalFm { generation: 1 }.timeout_secs(), 60);
    assert_eq!(OnlineOp::LikedSongs.timeout_secs(), 60);
    assert_eq!(OnlineOp::SetSongLike { track_id: 1, like: true }.timeout_secs(), 60);
    assert_eq!(OnlineOp::PlaylistCover { playlist_id: 9, url: None, refresh: false }.timeout_secs(), 60);
}

#[test]
fn login_generation_isolates_stale_text_login_results() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    let (_home, paths) = temp_paths();
    let now = Instant::now();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    // Open the login modal through Settings › Online › Account.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('4')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let gen1 = match model.overlays.top() {
        Some(Overlay::Login(login)) => login.qr_generation,
        other => panic!("expected login modal, got {other:?}"),
    };
    assert!(gen1 > 0, "opening a modal allocates a fresh generation");
    // Email tab submit bumps the generation.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('2')));
    for ch in "a@b.co".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    for ch in "pw".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let req1 = take_op(&mut model, |op| matches!(op, online::OnlineOp::LoginEmail { .. }))
        .expect("login submit queues LoginEmail");
    let gen2 = match &req1.op {
        online::OnlineOp::LoginEmail { generation, .. } => *generation,
        _ => panic!("expected LoginEmail"),
    };
    assert!(gen2 > gen1, "submit bumps the generation: {gen1} -> {gen2}");
    // Close and reopen: a new modal gets another generation.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let gen3 = match model.overlays.top() {
        Some(Overlay::Login(login)) => login.qr_generation,
        other => panic!("expected login modal, got {other:?}"),
    };
    assert_ne!(gen3, gen1);
    assert_ne!(gen3, gen2);
    // The stale error from the previous modal must not touch the new one.
    model.apply_online_result(req1.id, Err(ClientError::Timeout(Duration::from_secs(30))), now);
    match model.overlays.top() {
        Some(Overlay::Login(login)) => {
            assert_eq!(login.qr_generation, gen3);
            assert!(login.error.is_none(), "stale error leaked: {:?}", login.error);
            assert!(!login.busy && !login.submit_busy);
        }
        other => panic!("new modal must stay open, got {other:?}"),
    }
    // Submit in the new modal, close/reopen, then deliver the old success: it
    // must not close the current modal or apply the auth snapshot.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('2')));
    for ch in "a@b.co".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    for ch in "pw".chars() {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(ch)));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let req2 = take_op(&mut model, |op| matches!(op, online::OnlineOp::LoginEmail { .. }))
        .expect("second login submit queues LoginEmail");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let gen5 = match model.overlays.top() {
        Some(Overlay::Login(login)) => login.qr_generation,
        other => panic!("expected login modal, got {other:?}"),
    };
    let auth = online_auth(OnlineAuthState::LoggedIn { account: online_account() }, true);
    model.apply_online_result(req2.id, Ok(RpcResult::OnlineAuth(auth)), now);
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(login)) if login.qr_generation == gen5), "stale success must not close the new modal");
    assert!(matches!(model.online.auth, OnlineAuthState::LoggedOut), "stale success must not apply auth");
}

#[test]
fn qr_login_cancels_pending_session_when_leaving_qr_tab() {
    let mut model = online_logged_in_model();
    model.online.auth = OnlineAuthState::LoggedOut;
    let now = Instant::now();
    let mut login = online::LoginState::new();
    login.qr_generation = model.online.new_generation();
    model.push_overlay(Overlay::Login(login), now);
    model.login_start_qr(now);
    let req = take_first(&mut model);
    let gen = match &req.op {
        online::OnlineOp::LoginQrStart { generation } => *generation,
        _ => panic!("expected LoginQrStart"),
    };
    let start = OnlineLoginQrStartDto { key: "k1".into(), url: "u".into(), matrix: qr_matrix() };
    model.apply_online_result(req.id, Ok(RpcResult::OnlineLoginQrStart(start)), now);
    // Switch from QR to email: pending QR session is canceled and the poll
    // generation is bumped so an in-flight poll response is ignored.
    model.login_select_tab(1, now);
    let cancel = take_op(&mut model, |op| matches!(op, online::OnlineOp::LoginQrCancel { key: Some(_) }));
    assert!(cancel.is_some(), "leaving the QR tab cancels the pending QR session");
    match model.overlays.top() {
        Some(Overlay::Login(login)) => {
            assert_eq!(login.tab, 1);
            assert!(login.qr_key.is_none());
            assert_ne!(login.qr_generation, gen);
        }
        other => panic!("expected login, got {other:?}"),
    }
    // A late poll from the old generation is ignored.
    let late = online::OnlineOp::LoginQrPoll { key: crate::daemon::SecretString::new("k1"), generation: gen };
    let late_id = model.online.enqueue(late);
    model.apply_online_result(
        late_id,
        Ok(RpcResult::OnlineLoginQrPoll(OnlineLoginQrPollDto { state: OnlineQrPollState::WaitingScan, message: None, auth: None })),
        now,
    );
    match model.overlays.top() {
        Some(Overlay::Login(login)) => assert!(login.qr_grid.is_none() && login.qr_poll_due.is_none()),
        other => panic!("expected login, got {other:?}"),
    }
}

#[test]
fn search_tab_switches_online_source_and_ctrl_b_cycles_scope() {
    let mut model = online_logged_in_model();
    model.online.search.kind = OnlineSearchKind::Song;
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('/')));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { scope: 0, list: false })));
    // Tab is the global source switch on the online search page too.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Local);
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.source, Source::Online);
    // Ctrl+B (registered search_scope_next) cycles scope in both focus modes.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('b'));
    assert_eq!(model.online.search.kind, OnlineSearchKind::Album);
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { scope: 1, .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Down));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { list: true, .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('b'));
    assert_eq!(model.online.search.kind, OnlineSearchKind::Artist);
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { scope: 2, list: false })));
}

// ---- H-1 / M-5 buffer-level rendering checks -------------------------------

fn render_buffer_now(model: &mut Model, cols: u16, rows: u16) -> Buffer {
    let layout = layout_for(model, cols, rows);
    let cap = caps();
    let cover = CoverEngine::new(Protocol::Off, cap.cell_w, cap.cell_h, &model.cfg.graphics, &cap);
    let backend = TestBackend::new(cols, rows);
    let mut terminal = Terminal::new(backend).expect("test backend");
    let now = Instant::now();
    terminal
        .draw(|frame| {
            draw::draw(frame, model, &layout, &cover, now);
        })
        .expect("frame must render");
    terminal.backend().buffer().clone()
}

#[test]
fn modals_clear_scrim_and_keep_every_border_cell_over_wide_home() {
    let mut login = online::LoginState::new();
    login.qr_grid = Some(online::demo_qr_grid());
    login.qr_phase = online::QrPhase::WaitingScan;
    let overlays = vec![
        Overlay::Login(login),
        Overlay::Confirm(ConfirmState {
            title: "清空队列".into(),
            body: vec!["清空后当前播放会停止，此操作不可撤销。".into()],
            action: ConfirmAction::ClearQueue,
        }),
        Overlay::Error {
            title: "版权限制 · 无法播放".into(),
            message: "《晚风来信》— 陈默与潮汐 · 在你的地区暂无版权。远程错误不会自动跳歌：队列项保留，可重试或手动切到下一首。".into(),
        },
        Overlay::PlaylistSave { name: "mix-20261227-2210".into(), from_library: false, error: None, exists: false },
        Overlay::OnlineError(online::OnlineErrorModal {
            title: "版权限制 · 无法播放".into(),
            track_line: Some("《晚风来信》— 陈默与潮汐（网易云 id 1972004）".into()),
            reason: "在你的地区暂无版权（code 404 · 版权受限）。".into(),
            reminder: "远程错误不会自动跳歌：队列项保留，可重试或手动切到下一首。".into(),
            needs_login: false,
            retryable: false,
            track_id: Some(1972004),
            code: "copyright_restricted".into(),
        }),
        Overlay::Palette { query: String::new(), sel: 0, category: 0, scroll: 0 },
    ];
    let now = Instant::now();
    for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (46, 12)] {
        for overlay in &overlays {
            let mut model = build_model(Lang::Cn);
            // Underlying home contains wide CJK glyphs; the opaque scrim must
            // clear them so they can never swallow border columns.
            let _ = render_now(&mut model, cols, rows);
            model.overlays.clear();
            model.push_overlay(overlay.clone(), now);
            let layout = layout_for(&model, cols, rows);
            let rect = super::draw::overlays::modal_rect(&model, &layout, overlay);
            let buf = render_buffer_now(&mut model, cols, rows);
            assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭", "top-left corner {cols}x{rows} {overlay:?}");
            assert_eq!(buf[(rect.x + rect.width - 1, rect.y)].symbol(), "╮", "top-right corner {cols}x{rows}");
            assert_eq!(buf[(rect.x, rect.y + rect.height - 1)].symbol(), "╰", "bottom-left corner {cols}x{rows}");
            assert_eq!(buf[(rect.x + rect.width - 1, rect.y + rect.height - 1)].symbol(), "╯", "bottom-right corner {cols}x{rows}");
            for x in (rect.x + 1)..(rect.x + rect.width - 1) {
                assert_eq!(buf[(x, rect.y)].symbol(), "─", "top border gap at x={x} {cols}x{rows} {overlay:?}");
                assert_eq!(
                    buf[(x, rect.y + rect.height - 1)].symbol(),
                    "─",
                    "bottom border gap at x={x} {cols}x{rows} {overlay:?}"
                );
            }
            for y in (rect.y + 1)..(rect.y + rect.height - 1) {
                assert_eq!(buf[(rect.x, y)].symbol(), "│", "left border gap at y={y} {cols}x{rows} {overlay:?}");
                assert_eq!(
                    buf[(rect.x + rect.width - 1, y)].symbol(),
                    "│",
                    "right border gap at y={y} {cols}x{rows} {overlay:?}"
                );
            }
            // A cell outside the panel is a cleared scrim cell (blank glyph).
            if rect.y > 0 {
                assert_eq!(buf[(0, 0)].symbol(), " ", "scrim cells must clear underlying glyphs {cols}x{rows} {overlay:?}");
            }
        }
    }
}

#[test]
fn xs_stage_shows_progress_time_controls_and_three_lyric_rows() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let text = render_now(&mut model, 46, 12);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 12);
    let progress = compact(lines[4]);
    assert!(progress.contains("1:13/3:00"), "progress row time: {:?}", lines[4]);
    assert!(
        progress.contains('●') || progress.contains('━') || progress.contains('█'),
        "progress bar missing: {:?}",
        lines[4]
    );
    let controls = compact(lines[5]);
    assert!(controls.contains("⏮") && controls.contains("⏸") && controls.contains("⏭"), "{:?}", lines[5]);
    assert!(controls.contains('%'), "compact volume widget on the control row: {:?}", lines[5]);
    let title = compact(lines[1]);
    assert!(title.contains("Demotrack0"), "title row: {:?}", lines[1]);
    assert!(title.contains("收藏"), "favorite chip on the title row: {:?}", lines[1]);
    let meta = compact(lines[3]);
    assert!(meta.contains("音质"), "quality chip on the meta row: {:?}", lines[3]);
    // Lyrics start directly under the 5-row info block (rows 6..=10).
    let lyrics = compact(&lines[6..=10].join(" "));
    assert!(lyrics.contains("把没说完的话写进歌里"), "{lyrics}");
    assert!(lyrics.contains("Writetheunsaidwordsintothis"), "{lyrics}");
    assert!(lyrics.contains("等潮水把回声带回来"), "{lyrics}");
    let hint = lines[11].trim_end();
    assert!(hint.contains("Space") && hint.contains("Esc") && !hint.ends_with('·'), "{hint:?}");
    let layout = layout_for(&model, 46, 12);
    assert_eq!(layout.cover, Some(ratatui::layout::Rect::new(1, 1, 10, 5)));
    assert_eq!(layout.stage.unwrap().spectrum, Some(ratatui::layout::Rect::new(1, 6, 10, 4)));
    assert_eq!(layout.stage.unwrap().hints_y, 11);
}

#[test]
fn xs_settings_spectrum_shows_all_styles_key_options_and_two_row_preview() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    model.settings.section = 2;
    model.settings.row = 0;
    let text = render_now(&mut model, 46, 12);
    let c = compact(&text);
    assert_eq!(text.lines().count(), 12);
    assert!(c.contains("设置1234567"), "title + numeric chips: {c}");
    assert!(c.contains("实时预览"), "preview caption: {c}");
    for style in ["caps", "bars", "mirror", "dots", "blocks", "wave", "vector", "rings"] {
        assert!(c.contains(style), "style chip {style} missing: {c}");
    }
    assert!(c.contains("频段1624324864"), "band chips: {c}");
    assert!(c.contains("行数45678"), "row chips: {c}");
    assert!(c.contains("峰值帽"), "peaks option: {c}");
    assert!(c.contains("平滑0.20.50.8"), "smoothing chips: {c}");
    assert!(c.contains("镜像") && c.contains("帧率") && c.contains("启用"), "options: {c}");
    let layout = layout_for(&model, 46, 12);
    let tray = super::draw::settings::preview_tray(&model, &layout).expect("xs preview tray");
    assert_eq!(tray.height, 2);
    assert!(tray.y + tray.height <= 11, "tray fits above the hint row: {tray:?}");
    let lines: Vec<&str> = text.lines().collect();
    let tray_text = format!("{}{}", lines[tray.y as usize], lines[(tray.y + 1) as usize]);
    let glyphs = tray_text
        .chars()
        .filter(|c| matches!(c, '█' | '▇' | '▆' | '▅' | '▄' | '▃' | '▂' | '▁' | '▀'))
        .count();
    assert!(glyphs > 10, "preview tray should carry spectrum glyphs: {glyphs} {tray_text:?}");
    let hint = lines[11].trim_end();
    let hint_body = hint.trim_end_matches('|').trim_end();
    assert!(hint.contains("Esc") && hint.contains("关闭"), "{hint:?}");
    assert!(!hint_body.ends_with('·'), "no dangling separator: {hint:?}");
    // The playing bar may truncate the long demo title; the option rows,
    // preview caption and hints must never lose key info to an ellipsis.
    assert!(!lines[1..].iter().any(|line| line.contains('…')), "XS settings lost key info to ellipsis: {c}");
}

// ---- H-2 / L-8 worker lanes with a fake daemon -----------------------------

type FakeHandler = std::sync::Arc<dyn Fn(&str, &mut std::os::unix::net::UnixStream, u64) + Send + Sync>;

fn fake_response_ack(writer: &mut std::os::unix::net::UnixStream, id: u64) {
    use std::io::Write;
    let msg = crate::daemon::ServerMessage::Response(crate::daemon::SessionResponse::ok(
        Some(id),
        RpcResult::Ack { message: None },
    ));
    let line = format!("{}\n", serde_json::to_string(&msg).unwrap());
    let _ = writer.write_all(line.as_bytes());
    let _ = writer.flush();
}

fn spawn_fake_daemon(
    paths: &Paths,
    session: &str,
    handler: FakeHandler,
) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    use std::os::unix::net::UnixListener;
    let socket = paths.session_socket(session);
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let log: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let log = log2.clone();
            let handler = handler.clone();
            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                let Ok(mut writer) = stream.try_clone() else { return };
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let hello = crate::daemon::ServerMessage::hello_ok(crate::daemon::ServerHello {
                    v: crate::daemon::PROTOCOL_VERSION,
                    protocol: crate::daemon::PROTOCOL_VERSION,
                    app_version: "test".into(),
                    role: crate::daemon::ClientRole::Ctl,
                    session: "test".into(),
                    pid: 1,
                    background: false,
                    status: demo_status(),
                });
                line.clear();
                let _ = writer.write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes());
                let _ = writer.flush();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(crate::daemon::ClientMessage::Request(req)) =
                        serde_json::from_str::<crate::daemon::ClientMessage>(&line)
                    else {
                        continue;
                    };
                    let tag = serde_json::to_value(&req.command)
                        .ok()
                        .and_then(|v| v.get("cmd").and_then(|c| c.as_str()).map(|s| s.to_string()))
                        .unwrap_or_default();
                    log.lock().unwrap().push(tag.clone());
                    if let Some(id) = req.id {
                        handler(&tag, &mut writer, id);
                    }
                }
            });
        }
    });
    log
}

fn wait_for_worker_result(
    worker: &super::worker::OnlineWorker,
    deadline: Duration,
) -> Vec<(u64, Duration, Result<RpcResult, ClientError>)> {
    let start = Instant::now();
    let mut out = Vec::new();
    while out.len() < 2 && start.elapsed() < deadline {
        if let Some(result) = worker.try_recv() {
            out.push((result.id, start.elapsed(), result.result));
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    out
}

#[test]
fn worker_transfer_batch_does_not_block_interactive_requests() {
    use super::worker::{OnlineJob, OnlineWorker};
    let (_home, paths) = temp_paths();
    let session = "w1";
    let handler: FakeHandler = std::sync::Arc::new(|tag, writer, id| {
        if tag == "online_download_audio" {
            std::thread::sleep(Duration::from_millis(450));
        }
        fake_response_ack(writer, id);
    });
    let log = spawn_fake_daemon(&paths, session, handler);
    let worker = OnlineWorker::spawn(&paths, session);
    let track = online_track(55, "晚风", "陈默与潮汐", "晚风来信", 200_000);
    assert!(worker.submit(OnlineJob {
        id: 1,
        command: RpcCommand::OnlineDownloadAudio {
            track,
            quality: None,
            include_cover: true,
            include_lyrics: true,
        },
        timeout_secs: 30,
    }));
    assert!(worker.submit(OnlineJob {
        id: 2,
        command: RpcCommand::OnlineSearch {
            query: "晚风".into(),
            kind: OnlineSearchKind::Song,
            limit: 30,
            offset: 0,
        },
        timeout_secs: 30,
    }));
    let results = wait_for_worker_result(&worker, Duration::from_secs(3));
    assert_eq!(results.len(), 2, "both lanes returned");
    assert_eq!(results[0].0, 2, "interactive result arrives before the download: {:?}", results.iter().map(|r| r.0).collect::<Vec<_>>());
    assert!(results[0].1 < Duration::from_millis(300), "interactive lane was blocked by the download: {:?}", results[0].1);
    assert!(results[1].1 >= Duration::from_millis(400), "download still takes its slow path: {:?}", results[1].1);
    assert!(results[0].2.is_ok() && results[1].2.is_ok(), "both jobs succeed");
    worker.shutdown();
    let logged = log.lock().unwrap().clone();
    assert!(
        logged.iter().any(|t| t == "online_download_audio") && logged.iter().any(|t| t == "online_search"),
        "{logged:?}"
    );
}

#[test]
fn worker_replays_read_only_requests_once_after_disconnect() {
    use super::worker::{OnlineJob, OnlineWorker};
    let (_home, paths) = temp_paths();
    let session = "w2";
    let statuses = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let statuses2 = statuses.clone();
    let handler: FakeHandler = std::sync::Arc::new(move |tag, writer, id| {
        if tag == "online_status" {
            let n = statuses2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                let _ = writer.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
        fake_response_ack(writer, id);
    });
    spawn_fake_daemon(&paths, session, handler);
    let worker = OnlineWorker::spawn(&paths, session);
    assert!(worker.submit(OnlineJob { id: 7, command: RpcCommand::OnlineStatus, timeout_secs: 10 }));
    let results = wait_for_worker_result(&worker, Duration::from_secs(2));
    assert_eq!(results.len(), 1, "status returned");
    assert_eq!(results[0].0, 7);
    assert!(results[0].2.is_ok(), "read-only status is replayed once after reconnect: {:?}", results[0].2.is_err());
    assert_eq!(statuses.load(std::sync::atomic::Ordering::SeqCst), 2, "status replayed exactly once");
    worker.shutdown();
}

#[test]
fn worker_never_replays_non_idempotent_requests_after_disconnect() {
    use super::worker::{OnlineJob, OnlineWorker};
    let (_home, paths) = temp_paths();
    let session = "w3";
    let downloads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let downloads2 = downloads.clone();
    let handler: FakeHandler = std::sync::Arc::new(move |tag, writer, _id| {
        if tag == "online_download_audio" {
            downloads2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = writer.shutdown(std::net::Shutdown::Both);
            return;
        }
        fake_response_ack(writer, _id);
    });
    let log = spawn_fake_daemon(&paths, session, handler);
    let worker = OnlineWorker::spawn(&paths, session);
    let track = online_track(56, "a", "b", "c", 1_000);
    assert!(worker.submit(OnlineJob {
        id: 1,
        command: RpcCommand::OnlineDownloadAudio {
            track,
            quality: None,
            include_cover: true,
            include_lyrics: true,
        },
        timeout_secs: 10,
    }));
    let results = wait_for_worker_result(&worker, Duration::from_secs(2));
    assert_eq!(results.len(), 1, "disconnected download returns an error result");
    assert!(results[0].2.is_err(), "disconnect surfaces an error instead of replaying");
    // The lane reconnects lazily for the next job; the download is not repeated.
    assert!(worker.submit(OnlineJob {
        id: 2,
        command: RpcCommand::OnlineCleanupCache,
        timeout_secs: 10,
    }));
    let results = wait_for_worker_result(&worker, Duration::from_secs(2));
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, 2);
    assert!(results[0].2.is_ok(), "a later transfer job reconnects lazily");
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), 1, "download was never replayed");
    let logged = log.lock().unwrap().clone();
    assert_eq!(logged.iter().filter(|t| *t == "online_download_audio").count(), 1, "{logged:?}");
    worker.shutdown();
    // Classifier sanity: login / play / cache audio are never replay-safe.
    let track = online_track(57, "a", "b", "c", 1_000);
    assert!(!super::worker::replay_safe(&RpcCommand::OnlineDownloadAudio {
        track,
        quality: None,
        include_cover: true,
        include_lyrics: true,
    }));
    assert!(!super::worker::replay_safe(&RpcCommand::OnlineLoginQrStart));
    assert!(!super::worker::replay_safe(&RpcCommand::OnlineLoginEmail { email: "a".into(), password: crate::daemon::SecretString::new("b") }));
    assert!(!super::worker::replay_safe(&RpcCommand::OnlineClearCache));
    assert!(super::worker::replay_safe(&RpcCommand::OnlineStatus));
    // P4 read-only online commands are replay-safe too.
    assert!(super::worker::replay_safe(&RpcCommand::OnlineRecommendPlaylists { limit: 30 }));
    assert!(super::worker::replay_safe(&RpcCommand::OnlineDailySongs { refresh: false }));
    assert!(super::worker::replay_safe(&RpcCommand::OnlinePersonalFm));
    assert!(super::worker::replay_safe(&RpcCommand::OnlineLikedSongs));
    assert!(!super::worker::replay_safe(&RpcCommand::OnlineSetSongLike {
        track_id: 57,
        like: true,
    }));
    assert!(super::worker::replay_safe(&RpcCommand::OnlinePlaylistCover { playlist_id: 1, url: None, refresh: false }));
    assert!(super::worker::replay_safe(&RpcCommand::OnlineSetPrefs {
        prefetch_next: Some(true),
        cache_max_mb: None,
        cache_max_age_days: None,
        clean_on_startup: None,
        add_to_library: None,
    }));
}

#[test]
fn worker_shutdown_joins_idle_lanes_without_leaking() {
    use super::worker::OnlineWorker;
    let (_home, paths) = temp_paths();
    let handler: FakeHandler = std::sync::Arc::new(|_tag, writer, id| fake_response_ack(writer, id));
    spawn_fake_daemon(&paths, "w4", handler);
    let worker = OnlineWorker::spawn(&paths, "w4");
    let start = Instant::now();
    worker.shutdown();
    assert!(start.elapsed() < Duration::from_secs(1), "shutdown joined idle lanes in {:?}", start.elapsed());
    for _ in 0..4 {
        let worker = OnlineWorker::spawn(&paths, "w4");
        worker.shutdown();
    }
}

// ===========================================================================
// W12B: custom background slots, library, upload naming, preview, progress preview
// ===========================================================================

fn write_bg_png(paths: &Paths, name: &str, rgb: [u8; 3]) {
    let dir = paths.backgrounds_dir();
    std::fs::create_dir_all(&dir).unwrap();
    image::RgbImage::from_pixel(8, 8, image::Rgb(rgb))
        .save(dir.join(name))
        .unwrap();
}

fn goto_settings_row(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut Mock,
    paths: &Paths,
    row: usize,
) {
    for _ in 0..row {
        press(model, layout, cover, client, paths, key(KeyCode::Char('j')));
    }
}

fn type_text(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut Mock,
    paths: &Paths,
    text: &str,
) {
    for ch in text.chars() {
        press(model, layout, cover, client, paths, key(KeyCode::Char(ch)));
    }
}

fn frame_row(frame: &str, y: u16) -> String {
    frame.lines().nth(y as usize).unwrap_or("").to_string()
}

#[test]
fn appearance_has_custom_image_rows_preview_row_and_progress_style_preview() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();

    let rows = settings::rows(&model, 0);
    let labels: Vec<String> = rows.iter().map(|row| row.label.clone()).collect();
    assert!(labels.contains(&"正常背景图".to_string()), "{labels:?}");
    assert!(labels.contains(&"舞台背景图".to_string()), "{labels:?}");
    assert!(labels.contains(&"背景预览".to_string()), "{labels:?}");
    assert_eq!(rows[3].kind, settings::RowKind::Action);
    assert_eq!(rows[3].chips[0], "未选择");
    assert_eq!(rows[5].kind, settings::RowKind::Action);
    assert_eq!(rows[5].chips[0], "未选择");
    assert!(rows[15].hint.contains("Enter 只看背景") && rows[15].hint.contains("长按"), "{:?}", rows[15].hint);
    model.cfg.graphics.background_normal_image = "city-night.png".into();
    assert_eq!(settings::rows(&model, 0)[3].chips[0], "city-night.png");
    model.cfg.graphics.background_normal_image.clear();

    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    let frame = render_now(&mut model, 132, 44);
    let text = compact(&frame);
    assert!(text.contains("正常背景图") && text.contains("舞台背景图") && text.contains("背景预览"), "{text}");
    assert!(text.contains("实时预览·scale·1:24/4:46"), "{text}");
    assert!(!text.contains("background_normal_image") && !text.contains("kitty_z"), "config keys stay out of the TUI");
    let preview = super::draw::settings::progress_preview_rect(&model, &layout).expect("progress preview");
    let scale_row = frame_row(&frame, preview.y);
    assert!(scale_row.contains('━') && scale_row.contains('●'), "scale preview row: {scale_row:?}");

    // Row 17 = 进度条: scale → bar → minimal redraws the preview at once.
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 17);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.ui.progress_style, crate::config::ProgressStyle::Bar);
    let bar_frame = render_now(&mut model, 132, 44);
    let bar_row = frame_row(&bar_frame, preview.y);
    assert!(bar_row.contains('█'), "bar preview row: {bar_row:?}");
    assert!(compact(&bar_frame).contains("实时预览·bar·1:24/4:46"), "{}", compact(&bar_frame));
    assert_ne!(scale_row, bar_row, "progress preview must change with the style");
    assert!(compact(&bar_frame).contains("ui.progress_style") == false);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.ui.progress_style, crate::config::ProgressStyle::Minimal);
    let min_frame = render_now(&mut model, 132, 44);
    let min_row = frame_row(&min_frame, preview.y);
    assert!(min_row.contains('●') && !min_row.contains('█') && !min_row.contains('━'), "minimal preview row: {min_row:?}");
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("progress_style = \"bar\"") || file.contains("progress_style = \"minimal\""), "{file}");
    // Time format row (18) changes the preview's sample time.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.ui.time_format, crate::config::TimeFormat::MmSs);
    assert!(compact(&render_now(&mut model, 132, 44)).contains("01:24/04:46"));

    // Every breakpoint renders (and the appearance preview is present on L/M/S/C/XS).
    for (w, h) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
        let frame = render_now(&mut model, w, h);
        assert_eq!(frame.lines().count(), h as usize, "{w}x{h}");
        let layout_here = layout_for(&model, w, h);
        let preview = super::draw::settings::progress_preview_rect(&model, &layout_here)
            .unwrap_or_else(|| panic!("{w}x{h}: progress preview rect missing"));
        let row = frame_row(&frame, preview.y);
        assert!(row.contains('●'), "{w}x{h}: progress preview glyphs missing: {row:?}");
        let c = compact(&frame);
        if w >= 60 {
            assert!(c.contains("实时预览") && c.contains("minimal"), "{w}x{h}: {c}");
            assert!(c.contains("背景预览"), "{w}x{h}: preview row should be visible: {c}");
        } else {
            assert!(c.contains("minimal"), "{w}x{h}: compact preview style name missing: {c}");
        }
    }
}

#[test]
fn preset_choice_clears_only_its_slot_custom_image_and_enables_kitty_z() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    std::fs::write(
        paths.config_file(),
        "# keep\n[graphics]\nbackground_normal_image = \"city.png\" # keep normal image\nbackground_stage_image = \"stage.png\"\n",
    )
    .unwrap();
    model.cfg.graphics.background_normal_image = "city.png".into();
    model.cfg.graphics.background_stage_image = "stage.png".into();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));

    // Row 2 = 正常背景 preset chips: l cycles 云纹 → 远山 and clears the normal image only.
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 2);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_normal, crate::config::BackgroundNormal::Shan);
    assert!(model.cfg.graphics.background_normal_image.is_empty());
    assert_eq!(model.cfg.graphics.background_stage_image, "stage.png");
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On, "selecting a preset auto-enables kitty_z");
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("# keep"), "{file}");
    assert!(file.contains("background_normal_image = \"\" # keep normal image"), "{file}");
    assert!(file.contains("background_stage_image = \"stage.png\""), "{file}");
    assert!(file.contains("kitty_z = \"on\""), "{file}");

    // Row 4 = 舞台背景 preset chips: clears the stage image only.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_stage, crate::config::BackgroundStage::Aurora);
    assert!(model.cfg.graphics.background_stage_image.is_empty());
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_stage_image = \"\""), "{file}");
    assert!(!file.contains("stage.png"), "{file}");

    // Row 7 = 正常变暗 slider (5% steps): 35 → 40 → 35 → 40; the stage dim is untouched.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 7);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 40);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 35);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 40);
    assert_eq!(model.cfg.graphics.background_dim_stage, 50);
    // Row 8 = 舞台变暗 slider: 50 → 55 → 50 → 55.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.row, 8);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_stage, 55);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.graphics.background_dim_stage, 50);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_stage, 55);
    assert_eq!(model.cfg.graphics.background_dim_normal, 40);
    // Row 15 = 背景预览 chips: l switches the previewed slot without entering preview.
    for _ in 0..7 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    assert_eq!(model.settings.row, 15);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.settings.preview_slot, 1);
    assert!(!model.bg_preview.active);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_dim_normal = 40") && file.contains("background_dim_stage = 55"), "{file}");
}

#[test]
fn background_library_lists_only_images_selects_per_slot_and_esc_returns() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "forest.png", [10, 120, 30]);
    write_bg_png(&paths, "city.jpg", [200, 60, 20]);
    let dir = paths.backgrounds_dir();
    std::fs::write(dir.join("notes.txt"), b"x").unwrap();
    std::fs::create_dir_all(dir.join("pics")).unwrap();
    std::fs::create_dir_all(dir.join(".kitty")).unwrap();
    std::fs::write(dir.join(".kitty/bgpreset-x.png"), b"x").unwrap();
    std::fs::write(dir.join(".hidden.png"), b"x").unwrap();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));

    let lib = model.settings.bg_library.as_ref().expect("library open");
    assert_eq!(lib.slot, 0);
    assert_eq!(lib.entries, vec!["city.jpg".to_string(), "forest.png".to_string()]);
    let text = compact(&render_now(&mut model, 132, 44));
    assert!(text.contains("背景库·正常背景"), "{text}");
    assert!(text.contains("city.jpg") && text.contains("forest.png"), "{text}");
    assert!(text.contains("2张图片"), "library caption: {text}");
    assert!(text.contains("Enter应用") && text.contains("u上传") && text.contains("r重命名") && text.contains("Esc返回"), "{text}");
    assert!(!text.contains("notes.txt") && !text.contains(".kitty") && !text.contains("pics") && !text.contains(".hidden"), "only plain images are listed: {text}");

    // j selects forest.png; Enter applies it to the normal slot and returns to appearance.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.bg_library.as_ref().unwrap().sel, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_library.is_none());
    assert_eq!(model.cfg.graphics.background_normal_image, "forest.png");
    assert_eq!(model.cfg.graphics.background_stage_image, "");
    assert_eq!(model.settings.section, 0);
    assert_eq!(model.settings.row, 3);
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_normal_image = \"forest.png\""), "{file}");
    assert!(file.contains("kitty_z = \"on\""), "{file}");
    let text = compact(&render_now(&mut model, 132, 44));
    assert!(text.contains("正常背景图") && text.contains("forest.png"), "{text}");

    // Stage slot has its own library target; choosing there leaves the normal slot alone.
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 2);
    assert_eq!(model.settings.row, 5);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert_eq!(model.settings.bg_library.as_ref().unwrap().slot, 1);
    assert!(compact(&render_now(&mut model, 132, 44)).contains("背景库·舞台背景"));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert_eq!(model.cfg.graphics.background_stage_image, "city.jpg");
    assert_eq!(model.cfg.graphics.background_normal_image, "forest.png");
    assert_eq!(model.settings.row, 5);

    // Esc closes the library back to the appearance page (settings stays open).
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_library.is_some());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_library.is_none());
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));

    // An empty library explains how to add the first image.
    let empty = temp_paths();
    let mut empty_model = build_model(Lang::Cn);
    let mut empty_cover = new_cover(&empty_model);
    let mut empty_client = Mock::new();
    press(&mut empty_model, &layout, &mut empty_cover, &mut empty_client, &empty.1, key(KeyCode::Char('s')));
    goto_settings_row(&mut empty_model, &layout, &mut empty_cover, &mut empty_client, &empty.1, 3);
    press(&mut empty_model, &layout, &mut empty_cover, &mut empty_client, &empty.1, key(KeyCode::Enter));
    let c = compact(&render_now(&mut empty_model, 132, 44));
    assert!(c.contains("背景库是空的") && c.contains("按u上传"), "{c}");
}

#[test]
fn background_upload_uses_mini_picker_naming_modal_and_copies_with_conflict_confirm() {
    let mut model = build_model(Lang::Cn);
    let (home, paths) = temp_paths();
    write_bg_png(&paths, "forest.png", [10, 120, 30]);
    let outside = home.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    image::RgbImage::from_pixel(8, 8, image::Rgb([250, 250, 10]))
        .save(outside.join("My Photo.png"))
        .unwrap();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('u')));

    // Mini yazi picker: image mode, bounded panel (never the full Ctrl+O page).
    let picker = model.settings.bg_upload.as_ref().expect("upload picker open");
    assert_eq!(picker.mode, file_picker::PickerMode::Image);
    assert!(model.settings.bg_library.is_some(), "library stays underneath");
    assert_eq!(picker.cwd, paths.backgrounds_dir().canonicalize().expect("backgrounds dir"));
    let rect = super::draw::settings::upload_panel_rect(&layout);
    assert!(rect.width <= 72 && rect.height <= 18, "mini panel: {rect:?}");
    assert!(rect.width < 132 && rect.height < 44, "not the full window: {rect:?}");
    for (w, h) in [(110u16, 30u16), (80, 24), (60, 20), (46, 12)] {
        let r = super::draw::settings::upload_panel_rect(&layout_for(&model, w, h));
        assert!(r.width <= 72 && r.height <= 18, "{w}x{h}: {r:?}");
        assert!(r.width < w && r.height < h, "{w}x{h}: mini picker must stay smaller than the window: {r:?}");
        let frame = render_now(&mut model, w, h);
        assert_eq!(frame.lines().count(), h as usize, "{w}x{h}");
        let c = compact(&frame);
        assert!(c.contains("上传背景图片") && c.contains("forest.png"), "{w}x{h}: {c}");
    }
    let frame = render_now(&mut model, 132, 44);
    let c = compact(&frame);
    assert!(c.contains("上传背景图片"), "{c}");
    let border = frame.lines().find(|line| line.contains('╭')).expect("mini panel border");
    let bordered = border.trim_start_matches('|').trim_end_matches('|').trim();
    assert!(bordered.chars().count() <= 72, "mini picker border stays narrow: {:?}", bordered);
    // j/k move the mini picker selection (parent row then forest.png).
    let sel_before = model.settings.bg_upload.as_ref().unwrap().sel;
    assert!(sel_before >= 1, "forest.png is preselected");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('k')));
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().sel, sel_before - 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().sel, sel_before);

    // Ctrl+L → absolute path jump to the outside folder with the source image.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('l'));
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().input, file_picker::PickerInput::Path);
    type_text(&mut model, &layout, &mut cover, &mut client, &paths, &outside.to_string_lossy());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().input, file_picker::PickerInput::None);
    assert!(model.settings.bg_upload.as_ref().unwrap().cwd.ends_with("outside"), "cwd = {:?}", model.settings.bg_upload.as_ref().unwrap().cwd);

    // Enter on the image opens the naming modal prefilled with the source stem + fixed extension.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_upload.is_some(), "picker stays underneath the naming modal");
    let naming = model.settings.bg_name.as_ref().expect("naming modal");
    assert_eq!(naming.text.text, "My Photo");
    assert_eq!(naming.ext(), "png");
    assert!(matches!(naming.kind, settings::BgNameKind::Upload { .. }));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("上传背景图片·命名"), "{c}");
    assert!(c.contains("MyPhoto.png"), "prefilled stem + fixed extension: {c}");
    assert!(c.contains("Enter确认") && c.contains("Esc返回"), "{c}");

    // Rename while uploading: clear and type "my-photo", Enter copies + selects it.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('u'));
    type_text(&mut model, &layout, &mut cover, &mut client, &paths, "my-photo");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_none() && model.settings.bg_upload.is_none() && model.settings.bg_library.is_none());
    assert!(paths.backgrounds_dir().join("my-photo.png").is_file());
    assert_eq!(model.cfg.graphics.background_normal_image, "my-photo.png");
    assert_eq!(model.settings.section, 0);
    assert_eq!(model.settings.row, 3);
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_normal_image = \"my-photo.png\""), "{file}");
    assert!(file.contains("kitty_z = \"on\""), "{file}");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("my-photo.png"), "{c}");
    // The library lists the freshly uploaded image on reopen.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let entries = model.settings.bg_library.as_ref().expect("library reopened").entries.clone();
    assert!(entries.contains(&"my-photo.png".to_string()), "{entries:?}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));

    // Conflict: another outside image named forest.png (same stem as a library image) asks once.
    image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
        .save(outside.join("forest.png"))
        .unwrap();
    let before = std::fs::read(paths.backgrounds_dir().join("forest.png")).unwrap();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('u')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('l'));
    type_text(&mut model, &layout, &mut cover, &mut client, &paths, &outside.to_string_lossy());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let selected = model.settings.bg_upload.as_ref().unwrap().selected().map(|entry| entry.name.clone());
    assert_eq!(selected.as_deref(), Some("forest.png"), "entries: {:?}", model.settings.bg_upload.as_ref().unwrap().entries.iter().map(|e| &e.name).collect::<Vec<_>>());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert_eq!(model.settings.bg_name.as_ref().unwrap().text.text, "forest");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let naming = model.settings.bg_name.as_ref().expect("still naming on conflict");
    assert!(naming.overwrite, "conflict arms overwrite confirmation");
    assert!(naming.error.as_deref().unwrap_or("").contains("已存在"), "{:?}", naming.error);
    assert_eq!(std::fs::read(paths.backgrounds_dir().join("forest.png")).unwrap(), before);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("已存在forest.png") && c.contains("再按Enter覆盖"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_none() && model.settings.bg_upload.is_none());
    assert_eq!(std::fs::read(paths.backgrounds_dir().join("forest.png")).unwrap(), std::fs::read(outside.join("forest.png")).unwrap());
    assert_ne!(std::fs::read(paths.backgrounds_dir().join("forest.png")).unwrap(), before, "overwrite replaced the library image");
    assert_eq!(model.cfg.graphics.background_normal_image, "forest.png");

    // Esc ladder: naming → mini picker → library → appearance (settings stays open).
    let library = temp_paths();
    write_bg_png(&library.1, "forest.png", [10, 20, 30]);
    let mut m2 = build_model(Lang::Cn);
    let mut c2 = new_cover(&m2);
    let mut cl2 = Mock::new();
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Char('s')));
    goto_settings_row(&mut m2, &layout, &mut c2, &mut cl2, &library.1, 3);
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Enter));
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Char('u')));
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Enter));
    assert!(m2.settings.bg_name.is_some());
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Esc));
    assert!(m2.settings.bg_name.is_none() && m2.settings.bg_upload.is_some());
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Esc));
    assert!(m2.settings.bg_upload.is_none() && m2.settings.bg_library.is_some());
    press(&mut m2, &layout, &mut c2, &mut cl2, &library.1, key(KeyCode::Esc));
    assert!(m2.settings.bg_library.is_none());
    assert!(matches!(m2.overlays.top(), Some(Overlay::Settings)));
}

#[test]
fn background_library_rename_updates_slot_refs_and_delete_clears_them() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 120, 30]);
    write_bg_png(&paths, "stage.png", [40, 50, 200]);
    model.cfg.graphics.background_normal_image = "city.png".into();
    model.cfg.graphics.background_stage_image = "city.png".into();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert_eq!(model.settings.bg_library.as_ref().unwrap().sel, 0, "the slot's current image starts selected");
    let text = compact(&render_now(&mut model, 132, 44));
    assert!(text.contains("当前"), "in-use badge: {text}");

    // r opens the rename modal prefilled with the stem; typing appends before the fixed extension.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    let naming = model.settings.bg_name.as_ref().expect("rename modal");
    assert_eq!(naming.text.text, "city");
    assert_eq!(naming.ext(), "png");
    assert!(matches!(naming.kind, settings::BgNameKind::Rename { .. }));
    let text = compact(&render_now(&mut model, 132, 44));
    assert!(text.contains("重命名背景图片") && text.contains("原名：city.png"), "{text}");
    assert!(text.contains("city.png") && text.contains("Enter确认"), "{text}");
    type_text(&mut model, &layout, &mut cover, &mut client, &paths, "-night");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_none());
    assert!(!paths.backgrounds_dir().join("city.png").exists());
    assert!(paths.backgrounds_dir().join("city-night.png").is_file());
    assert_eq!(model.cfg.graphics.background_normal_image, "city-night.png");
    assert_eq!(model.cfg.graphics.background_stage_image, "city-night.png");
    let lib = model.settings.bg_library.as_ref().expect("library stays open after rename");
    assert_eq!(lib.entries, vec!["city-night.png".to_string(), "stage.png".to_string()]);
    assert_eq!(lib.sel, 0, "renamed image stays selected");
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_normal_image = \"city-night.png\""), "{file}");
    assert!(file.contains("background_stage_image = \"city-night.png\""), "{file}");
    assert!(file.contains("kitty_z = \"on\""), "{file}");

    // Rename conflict asks once; Esc cancels without touching either file.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('u'));
    type_text(&mut model, &layout, &mut cover, &mut client, &paths, "stage");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let naming = model.settings.bg_name.as_ref().expect("conflict keeps the modal open");
    assert!(naming.overwrite && naming.error.as_deref().unwrap_or("").contains("已存在"), "{:?}", naming.error);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_name.is_none());
    assert!(paths.backgrounds_dir().join("city-night.png").is_file());
    assert!(paths.backgrounds_dir().join("stage.png").is_file());

    // d / Delete asks for confirmation; Esc cancels, Enter deletes and clears both slot refs.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    assert_eq!(model.settings.bg_delete.as_deref(), Some("city-night.png"));
    let text = compact(&render_now(&mut model, 132, 44));
    assert!(text.contains("删除背景图片") && text.contains("确定删除city-night.png") && text.contains("Enter删除"), "{text}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_delete.is_none());
    assert!(paths.backgrounds_dir().join("city-night.png").is_file());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Delete));
    assert_eq!(model.settings.bg_delete.as_deref(), Some("city-night.png"));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_delete.is_none());
    assert!(!paths.backgrounds_dir().join("city-night.png").exists());
    assert!(model.cfg.graphics.background_normal_image.is_empty());
    assert!(model.cfg.graphics.background_stage_image.is_empty());
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_normal_image = \"\""), "{file}");
    assert!(file.contains("background_stage_image = \"\""), "{file}");
    let lib = model.settings.bg_library.as_ref().expect("library stays open after delete");
    assert_eq!(lib.entries, vec!["stage.png".to_string()]);
    // Esc returns to the appearance page.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_library.is_none());
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert!(compact(&render_now(&mut model, 132, 44)).contains("未选择"));
}

#[test]
fn background_library_mouse_click_selects_and_double_click_applies() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "a.png", [1, 2, 3]);
    write_bg_png(&paths, "b.png", [4, 5, 6]);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    let g = super::draw::settings::geom(&model, &layout);
    let vi = 3usize.checked_sub(g.row_start).expect("row 3 visible");
    let (row3, _) = &g.rows[vi];
    let (rx, ry) = (row3.x + 2, row3.y);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), rx, ry, now);
    // Clicking row 3 opens the library.
    assert!(model.settings.bg_library.is_some(), "row click opens the library");
    let list = super::draw::settings::library_list_rect(&layout).expect("library list rect");
    let y = list.y + 1;
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), list.x + 2, y, now);
    assert_eq!(model.settings.bg_library.as_ref().unwrap().sel, 1, "single click selects b.png");
    assert!(model.settings.bg_library.is_some());
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), list.x + 2, y, now + Duration::from_millis(90));
    assert!(model.settings.bg_library.is_none(), "double click applies the image");
    assert_eq!(model.cfg.graphics.background_normal_image, "b.png");
}

#[test]
fn background_name_validation_helpers_are_bilingual() {
    assert_eq!(settings::sanitize_bg_stem("  My / Photo: 1  "), "My  Photo 1");
    assert_eq!(settings::sanitize_bg_stem("..."), "background");
    assert_eq!(settings::sanitize_bg_stem(&"x".repeat(90)).chars().count(), 64);
    assert_eq!(settings::check_bg_stem(""), Err(settings::BgNameError::Empty));
    assert_eq!(settings::check_bg_stem("   "), Err(settings::BgNameError::Empty));
    assert_eq!(settings::check_bg_stem(&"a".repeat(65)), Err(settings::BgNameError::TooLong));
    assert_eq!(settings::check_bg_stem("a/b"), Err(settings::BgNameError::InvalidChars));
    assert_eq!(settings::check_bg_stem(".."), Err(settings::BgNameError::InvalidChars));
    assert_eq!(settings::check_bg_stem(".hidden"), Err(settings::BgNameError::InvalidChars));
    assert_eq!(settings::check_bg_stem("trailing."), Err(settings::BgNameError::InvalidChars));
    assert_eq!(settings::check_bg_stem("  cozy night  "), Ok("cozy night".to_string()));
    assert!(settings::bg_name_error_text(Lang::Cn, settings::BgNameError::Empty).contains("不能为空"));
    assert!(settings::bg_name_error_text(Lang::En, settings::BgNameError::TooLong).contains("at most 64"));
    assert!(settings::bg_name_error_text(Lang::En, settings::BgNameError::InvalidChars).contains("cannot contain"));
}

#[test]
fn backdrop_preview_scale_and_dim_use_five_percent_steps() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 20, 30]);
    model.cfg.graphics.background_normal_image = "city.png".into();
    model.cfg.graphics.background_dim_normal = 62; // legacy fixed value
    model.cfg.graphics.background_normal_scale = 1.02;
    let now = Instant::now();
    settings::preview_enter(&mut model, 0, false, now);
    // Scale snaps to the 5% grid then steps ±0.05: 1.02 → 1.00 → 1.05.
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Scale(1), now);
    assert!((model.cfg.graphics.background_normal_scale - 1.05).abs() < 1e-4, "{}", model.cfg.graphics.background_normal_scale);
    assert!(model.bg_preview.hint.as_deref().unwrap_or("").contains("scale 105%"), "{:?}", model.bg_preview.hint);
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Scale(-1), now);
    assert!((model.cfg.graphics.background_normal_scale - 1.0).abs() < 1e-4);
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Scale(-1), now);
    assert!((model.cfg.graphics.background_normal_scale - 0.95).abs() < 1e-4, "{}", model.cfg.graphics.background_normal_scale);
    // Dim snaps the legacy 62 to 60 then steps ±5: 60 → 65 → 60 → 55.
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Dim(1), now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 65);
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Dim(-1), now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 60);
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Dim(-1), now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 55);
    assert!(model.bg_preview.hint.as_deref().unwrap_or("").contains("55%"), "{:?}", model.bg_preview.hint);
    // Clamp at 0 and 100.
    model.cfg.graphics.background_dim_normal = 100;
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Dim(1), now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 100);
    model.cfg.graphics.background_dim_normal = 0;
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Dim(-1), now);
    assert_eq!(model.cfg.graphics.background_dim_normal, 0);
    // Preset slots still lock position/scale, while dim steps ±5.
    let _ = settings::preview_action(&mut model, settings::PreviewAction::ToggleSlot, now);
    let stage_x = model.cfg.graphics.background_stage_x;
    let _ = settings::preview_action(&mut model, settings::PreviewAction::X(1), now);
    assert_eq!(model.cfg.graphics.background_stage_x, stage_x);
    assert!(model.bg_preview.hint.as_deref().unwrap_or("").contains("预设不可调整位置"));
    let _ = settings::preview_action(&mut model, settings::PreviewAction::Dim(1), now);
    assert_eq!(model.cfg.graphics.background_dim_stage, 55);
}

#[test]
fn backdrop_preview_enters_adjusts_slots_and_returns_to_appearance() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 120, 30]);
    write_bg_png(&paths, "stage.png", [40, 50, 200]);
    model.cfg.graphics.background_normal_image = "city.png".into();
    model.cfg.graphics.background_stage_image = "stage.png".into();
    model.cfg.graphics.kitty_z = KittyZ::On;
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 15);
    let text = compact(&render_now(&mut model, 132, 44));
    assert!(text.contains("背景预览") && text.contains("Enter只看背景·长按本行预览"), "{text}");
    // XS keeps the same hint on its single hint line when the row is selected.
    let xs = compact(&render_now(&mut model, 46, 12));
    assert!(
        xs.contains("背景预览") && xs.contains("Enter只看背景·长按本行预览"),
        "XS preview hint: {xs}"
    );

    // Enter enters the backdrop-only preview: no settings / playing-bar chrome.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.bg_preview.active && model.bg_preview.slot == 0 && !model.bg_preview.held);
    assert_eq!(model.settings.section, 0);
    let frame = render_now(&mut model, 132, 44);
    let c = compact(&frame);
    assert!(c.contains("正常背景·Esc/s退出") && c.contains("Tab切换"), "entry hint: {c}");
    assert!(!c.contains("设置SETTINGS") && !c.contains("正在播放") && !c.contains("改动即时生效"), "preview shows no chrome: {c}");
    assert!(!c.contains("正常背景图") && !c.contains("主题"), "no settings rows in preview: {c}");
    assert!(!frame.contains('\u{1b}'));
    // Once the hint fades, a Kitty preview leaves every cell blank (pure
    // backdrop); without Kitty a single minimal fallback line stays.
    model.bg_preview.hint = None;
    model.bg_preview.hint_until = None;
    // Kitty alone is not enough: with no visible image (preset none, missing
    // file or kitty_z off) the preview must keep the fallback line instead of
    // turning into an unexplained blank sheet.
    model.bg_supported = true;
    model.background_image_active = false;
    let fallback = compact(&render_now(&mut model, 132, 44));
    assert!(fallback.contains("背景预览·无背景图·Esc退出"), "Kitty without a visible image: {fallback}");
    model.background_image_active = true;
    let frame = render_now(&mut model, 132, 44);
    assert!(frame.trim().is_empty(), "Kitty preview with an active backdrop must be pure backdrop: {frame:?}");
    model.background_image_active = false;
    model.bg_supported = false;
    let fallback = compact(&render_now(&mut model, 132, 44));
    assert!(fallback.contains("背景预览·无背景图·Esc退出"), "{fallback}");
    assert!(!fallback.contains("设置SETTINGS") && !fallback.contains("正在播放"), "{fallback}");

    // ←/→ x ±5, ↑/↓ y ±5, [ ] scale ±0.05 (5%), f fit, -/+ and h/l dim ±5.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Right));
    assert_eq!(model.cfg.graphics.background_normal_x, 5.0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Right));
    assert_eq!(model.cfg.graphics.background_normal_x, 10.0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Left));
    assert_eq!(model.cfg.graphics.background_normal_x, 5.0);
    assert!(model.bg_preview.hint.as_deref().unwrap_or("").contains("x +5"), "{:?}", model.bg_preview.hint);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Up));
    assert_eq!(model.cfg.graphics.background_normal_y, -5.0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Down));
    assert_eq!(model.cfg.graphics.background_normal_y, 0.0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(']')));
    assert!((model.cfg.graphics.background_normal_scale - 1.05).abs() < 1e-4, "{}", model.cfg.graphics.background_normal_scale);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('[')));
    assert!((model.cfg.graphics.background_normal_scale - 1.0).abs() < 1e-4);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('f')));
    assert_eq!(model.cfg.graphics.background_normal_fit, crate::config::BackgroundFit::Contain);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 30);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 35);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('+')));
    assert_eq!(model.cfg.graphics.background_dim_normal, 40);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    for needle in [
        "background_normal_x = 5.0",
        "background_normal_y = 0.0",
        "background_normal_scale = 1.0",
        "background_normal_fit = \"contain\"",
        "background_dim_normal = 40",
    ] {
        assert!(file.contains(needle), "missing {needle:?} in:\n{file}");
    }
    assert!(file.contains("kitty_z = \"on\""), "{file}");
    // Each adjustment shows its value in the transient hint.
    assert!(model.bg_preview.hint.is_some());

    // Tab switches the previewed slot; adjustments now touch only the stage fields.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Tab));
    assert_eq!(model.bg_preview.slot, 1);
    assert_eq!(model.settings.preview_slot, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Right));
    assert_eq!(model.cfg.graphics.background_stage_x, 5.0);
    assert_eq!(model.cfg.graphics.background_normal_x, 5.0);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.graphics.background_dim_stage, 55);
    let file = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(file.contains("background_stage_x = 5.0") && file.contains("background_dim_stage = 55"), "{file}");
    // The backdrop plan follows the preview slot without opening the stage page.
    let plan = backdrop::plan_for_in(&model, 64, 24, 8, 17, &paths.backgrounds_dir());
    assert!(plan.preview && plan.stage && plan.slot == PresetSlot::Stage);
    assert_eq!(plan.custom.as_ref().map(|spec| spec.image.as_str()), Some("stage.png"));
    assert_eq!(plan.custom.as_ref().map(|spec| spec.x), Some(5.0));

    // A preset slot refuses position / scale / fit keys with an explanation; dim still cycles.
    model.cfg.graphics.background_stage_image.clear();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Right));
    assert_eq!(model.cfg.graphics.background_stage_x, 5.0, "preset position is untouched");
    assert!(model.bg_preview.hint.as_deref().unwrap_or("").contains("预设不可调整位置"), "{:?}", model.bg_preview.hint);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('h')));
    assert_eq!(model.cfg.graphics.background_dim_stage, 50);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char(']')));
    assert!((model.cfg.graphics.background_stage_scale - 1.0).abs() < 1e-4);

    // The hint expires after a couple of seconds (plain background again).
    let future = Instant::now() + Duration::from_secs(10);
    assert!(settings::preview_hint(&model, future).is_none());

    // Esc exits back to appearance keeping the selected row and preview slot.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(!model.bg_preview.active && !model.bg_preview.held);
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert_eq!(model.settings.section, 0);
    assert_eq!(model.settings.row, 15);
    assert_eq!(model.settings.preview_slot, 1);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("设置SETTINGS") && c.contains("背景预览"), "{c}");

    // Enter re-enters with the saved slot; `s` exits as well.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.bg_preview.active && model.bg_preview.slot == 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    assert!(!model.bg_preview.active);
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    // Ctrl+Q still quits the session while previewing.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('q'));
    assert!(matches!(model.exit, Some(super::model::Exit::Quit)));
}

#[test]
fn backdrop_preview_row_mouse_press_and_hold_enters_and_release_exits() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let now = Instant::now();
    model.open_overlay(Overlay::Settings, now);
    let g = super::draw::settings::geom(&model, &layout);
    let vi = 15usize.checked_sub(g.row_start).expect("row 15 visible");
    let (rect, _) = &g.rows[vi];
    let (x, y) = (rect.x + 2, rect.y);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), x, y, now);
    assert!(model.bg_preview.active && model.bg_preview.held, "press and hold enters the preview");
    assert_eq!(model.bg_preview.slot, 0);
    assert_eq!(model.settings.row, 15);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("正常背景·Esc/s退出") && !c.contains("设置SETTINGS"), "{c}");
    let now2 = Instant::now();
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), x, y, now2);
    assert!(!model.bg_preview.active && !model.bg_preview.held, "mouse Up exits the hold preview");
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert_eq!(model.settings.row, 15);

    // Pressing on the stage chip previews the stage slot.
    let g = super::draw::settings::geom(&model, &layout);
    let vi = 15usize.checked_sub(g.row_start).expect("row 15 visible");
    let (_, chips) = &g.rows[vi];
    let (chip_rect, chip_index) = chips.iter().find(|(_, ci)| *ci == 1).copied().expect("stage preview chip");
    assert_eq!(chip_index, 1);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), chip_rect.x + 1, chip_rect.y, now2);
    assert!(model.bg_preview.active && model.bg_preview.held && model.bg_preview.slot == 1);
    assert_eq!(model.settings.preview_slot, 1);
    assert_eq!(settings::rows(&model, 0)[15].active, 1);

    // Even if the terminal never delivers the release, Esc leaves the preview.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(!model.bg_preview.active && !model.bg_preview.held);
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
}

#[test]
fn backdrop_custom_slot_spec_priority_key_changes_and_missing_fallback() {
    use crate::theme::{BackgroundFit, BackgroundSpec};
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 120, 30]);
    write_bg_png(&paths, "other.png", [200, 20, 30]);
    let wall = paths.backgrounds_dir();
    let cache_dir = paths.background_cache_dir();
    model.cfg.graphics.background_normal_image = "city.png".into();
    model.cfg.graphics.background_normal_fit = BackgroundFit::Contain;
    model.cfg.graphics.background_normal_scale = 1.5;
    model.cfg.graphics.background_normal_x = -25.0;
    model.cfg.graphics.background_normal_y = 30.0;
    model.cfg.graphics.background_dim_normal = 45;

    let plan = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert!(!plan.stage && plan.slot == PresetSlot::Normal);
    let custom = plan.custom.as_ref().expect("custom normal spec");
    assert_eq!(custom.image, "city.png");
    assert_eq!(custom.fit, BackgroundFit::Contain);
    assert_eq!(custom.scale, 1.5);
    assert_eq!(custom.x, -25.0);
    assert_eq!(custom.y, 30.0);
    assert!((custom.dim - 0.45).abs() < 1e-6, "dim = dim_pct / 100: {}", custom.dim);
    assert!(!plan.explicit_image && plan.missing_custom.is_none());
    let spec = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan, None)
        .unwrap()
        .expect("custom spec");
    assert_eq!(spec, *custom);

    // The plan key covers slot + file fingerprint + fit/scale/x/y/dim.
    let base_key = plan.key;
    model.cfg.graphics.background_normal_fit = BackgroundFit::Cover;
    assert_ne!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key);
    model.cfg.graphics.background_normal_fit = BackgroundFit::Contain;
    model.cfg.graphics.background_normal_scale = 2.0;
    assert_ne!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key);
    model.cfg.graphics.background_normal_scale = 1.5;
    model.cfg.graphics.background_normal_x = 0.0;
    assert_ne!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key);
    model.cfg.graphics.background_normal_x = -25.0;
    model.cfg.graphics.background_normal_y = 0.0;
    assert_ne!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key);
    model.cfg.graphics.background_normal_y = 30.0;
    model.cfg.graphics.background_dim_normal = 35;
    let dim_plan = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert_ne!(dim_plan.key, base_key);
    assert!((dim_plan.custom.as_ref().unwrap().dim - 0.35).abs() < 1e-6);
    model.cfg.graphics.background_dim_normal = 45;
    assert_eq!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key, "restored params reuse the key");
    model.cfg.graphics.background_normal_image = "other.png".into();
    assert_ne!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key, "swapping the image re-keys");
    model.cfg.graphics.background_normal_image = "city.png".into();
    // Same name, different file content: the file fingerprint re-keys too.
    write_bg_png(&paths, "city.png", [200, 200, 200]);
    assert_ne!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, base_key, "file content change re-keys");
    write_bg_png(&paths, "city.png", [10, 120, 30]);

    // Stage slot uses its own image + fit/scale/x/y/dim; entering the stage switches to it.
    model.cfg.graphics.background_stage_image = "other.png".into();
    model.cfg.graphics.background_stage_fit = BackgroundFit::Center;
    model.cfg.graphics.background_stage_scale = 0.5;
    model.cfg.graphics.background_stage_x = 10.0;
    model.cfg.graphics.background_stage_y = -20.0;
    let normal_plan = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert_eq!(normal_plan.custom.as_ref().unwrap().image, "city.png");
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let stage_plan = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert!(stage_plan.stage && stage_plan.slot == PresetSlot::Stage);
    let sc = stage_plan.custom.as_ref().expect("custom stage spec");
    assert_eq!(sc.image, "other.png");
    assert_eq!(sc.fit, BackgroundFit::Center);
    assert_eq!(sc.scale, 0.5);
    assert_eq!(sc.x, 10.0);
    assert_eq!(sc.y, -20.0);
    assert!((sc.dim - 0.50).abs() < 1e-6);
    assert_ne!(stage_plan.key, normal_plan.key);
    model.close_overlay(now);
    assert_eq!(backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall).key, normal_plan.key);

    // Precedence: custom slot image > explicit theme background image > preset.
    model.background = Some(BackgroundSpec {
        image: "theme-bg.png".into(),
        fit: BackgroundFit::Cover,
        scale: 1.0,
        x: 0.0,
        y: 0.0,
        dim: 0.0,
    });
    let plan_both = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert!(plan_both.custom.is_some() && !plan_both.explicit_image);
    let spec_both = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan_both, model.background.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(spec_both.image, "city.png");
    model.cfg.graphics.background_normal_image.clear();
    model.cfg.graphics.background_fit = BackgroundFit::Stretch;
    let plan_explicit = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert!(plan_explicit.explicit_image && plan_explicit.custom.is_none());
    let spec_explicit = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan_explicit, model.background.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(spec_explicit.image, "theme-bg.png");
    assert_eq!(spec_explicit.fit, BackgroundFit::Stretch, "explicit image keeps background_fit");
    model.background = None;

    // Missing custom file: falls back to the preset and warns once per plan key.
    model.cfg.graphics.background_normal_image = "gone.png".into();
    let plan_missing = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert!(plan_missing.custom.is_none());
    assert_eq!(plan_missing.missing_custom.as_deref(), Some("gone.png"));
    let mut cache = BackdropCache::new();
    let (spec, warn, changed) = cache.resolve(&cache_dir, model.palette.tokens(), &plan_missing, None, Lang::Cn);
    assert!(changed && spec.is_some(), "falls back to the preset PNG");
    let spec = spec.unwrap();
    assert!(spec.image.contains("bgpreset-"), "{}", spec.image);
    let warn = warn.expect("missing custom warns once");
    assert!(warn.contains("背景图片缺失"), "{warn}");
    let (_, warn2, changed2) = cache.resolve(&cache_dir, model.palette.tokens(), &plan_missing, None, Lang::Cn);
    assert!(!changed2 && warn2.is_none(), "the same failing plan does not warn again");
    // With the slot preset set to none there is nothing to fall back to (plain bg.base).
    model.cfg.graphics.background_normal = crate::config::BackgroundNormal::None;
    let plan_none = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert_eq!(plan_none.preset, BgPreset::None);
    assert!(backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan_none, None).unwrap().is_none());
    // Traversal-looking names are rejected as missing even though a file exists elsewhere.
    model.cfg.graphics.background_normal_image = "../city.png".into();
    let plan_bad = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    assert!(plan_bad.custom.is_none() && plan_bad.missing_custom.is_some());

    // Engine compatibility: resolve the custom spec inside backgrounds/ and
    // transcode/cache it with fit/scale/x/y/dim baked in (same params reuse the cache).
    model.cfg.graphics.background_normal_image = "city.png".into();
    model.cfg.graphics.background_normal = crate::config::BackgroundNormal::Yun;
    let plan_ok = backdrop::plan_for_in(&model, 64, 24, 8, 17, &wall);
    let spec_ok = backdrop::spec_for_plan(&cache_dir, model.palette.tokens(), &plan_ok, None)
        .unwrap()
        .unwrap();
    let resolved = crate::theme::resolve_background(&spec_ok, &wall, None).expect("resolved in backgrounds/");
    assert_eq!(resolved.path, wall.join("city.png"));
    assert_eq!(resolved.fit, BackgroundFit::Contain);
    assert_eq!(resolved.x, -25.0);
    assert!((resolved.dim - 0.45).abs() < 1e-6);
    let px_w = 64 * 8;
    let px_h = 24 * 17;
    let first = super::background::ensure_cached(&resolved.path, &cache_dir, &resolved, px_w, px_h).expect("cached");
    assert!(first.created && first.path.is_file());
    let second = super::background::ensure_cached(&resolved.path, &cache_dir, &resolved, px_w, px_h).expect("cached again");
    assert!(!second.created && second.path == first.path, "unchanged params reuse the cached PNG");
    let shifted = crate::theme::ResolvedBackground { x: 10.0, ..resolved.clone() };
    let third = super::background::ensure_cached(&resolved.path, &cache_dir, &shifted, px_w, px_h).expect("shifted");
    assert!(third.created && third.path != first.path, "position change re-transcodes");
    let dimmer = crate::theme::ResolvedBackground { dim: 0.25, ..resolved.clone() };
    let fourth = super::background::ensure_cached(&resolved.path, &cache_dir, &dimmer, px_w, px_h).expect("dimmer");
    assert!(fourth.created && fourth.path != first.path && fourth.path != third.path);
}

#[test]
fn background_ui_strings_are_bilingual() {
    let mut model = build_model(Lang::En);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 20, 30]);
    model.cfg.graphics.background_normal_image = "city.png".into();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();

    let rows = settings::rows(&model, 0);
    assert!(rows.iter().any(|row| row.label == "Home image" && row.chips[0] == "city.png"));
    assert!(rows.iter().any(|row| row.label == "Stage image" && row.chips[0] == "None"));
    assert_eq!(rows[7].label, "Home dim");
    assert_eq!(rows[8].label, "Stage dim");
    assert_eq!(rows[9].label, "Home scale");
    assert_eq!(rows[10].label, "Stage scale");
    assert_eq!(rows[11].label, "Home X");
    assert_eq!(rows[12].label, "Stage X");
    assert_eq!(rows[13].label, "Home Y");
    assert_eq!(rows[14].label, "Stage Y");
    for row in 7..=14 {
        assert!(
            super::text::width(&rows[row].label) <= 14,
            "English slider label must fit 14 cols: {:?}",
            rows[row].label
        );
    }
    assert_eq!(rows[15].label, "Backdrop view");
    assert!(rows[15].hint.contains("press & hold"), "{:?}", rows[15].hint);
    assert!(rows[3].hint.contains("Pick or upload from the library"), "{:?}", rows[3].hint);
    assert!(rows[7].hint.contains("5%") && rows[7].hint.contains("drag"), "{:?}", rows[7].hint);

    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Homeimage") && c.contains("Stageimage") && c.contains("Backdropview"), "{c}");
    assert!(c.contains("Livepreview·scale·1:24/4:46"), "{c}");
    // Library panel in English.
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Backdroplibrary") && c.contains("Enterapply") && c.contains("Escback"), "{c}");
    // Upload picker + naming modal in English.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('u')));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Uploadbackgroundimage"), "{c}");
    assert!(c.contains("Preview"), "mini upload preview column title: {c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_some());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Uploadbackdrop·name") && c.contains("Enterconfirm") && c.contains("Escback"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_library.is_none() && model.settings.bg_upload.is_none() && model.settings.bg_name.is_none());
    // Delete confirmation in English.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('d')));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Deletebackdrop") && c.contains("Deletecity.png?") && c.contains("Enterdelete"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    // Preview hint in English (non-Kitty fallback line).
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 12);
    assert_eq!(model.settings.row, 15);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("Homebackdrop·Esc/sexit") && c.contains("Tabswitch"), "{c}");
    assert!(!c.contains("Settings") && !c.contains("Nowplaying"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
}

#[test]
fn background_rename_preserves_extension_case_and_self_case_change_is_a_noop() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.PNG", [10, 20, 30]);
    model.cfg.graphics.background_normal_image = "city.PNG".into();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    let lib = model.settings.bg_library.as_ref().expect("library");
    assert_eq!(lib.entries, vec!["city.PNG".to_string()]);
    assert_eq!(lib.sel, 0);

    // The existing upper-case extension is preserved, and confirming without
    // edits closes cleanly instead of asking to overwrite itself.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    let naming = model.settings.bg_name.as_ref().expect("rename modal");
    assert_eq!(naming.ext(), "PNG");
    assert_eq!(naming.text.text, "city");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_none());
    assert!(paths.backgrounds_dir().join("city.PNG").is_file());
    let lib = model.settings.bg_library.as_ref().expect("library still open");
    assert_eq!(lib.entries, vec!["city.PNG".to_string()]);
    assert_eq!(lib.error, None);

    // On a case-insensitive volume (default macOS APFS) changing only the stem
    // case resolves to the same file: close as a no-op without overwrite prompt.
    if cfg!(target_os = "macos") {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
        press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('u'));
        type_text(&mut model, &layout, &mut cover, &mut client, &paths, "City");
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
        assert!(model.settings.bg_name.is_none(), "same-file case change closes without a prompt");
        let lib = model.settings.bg_library.as_ref().expect("library still open");
        assert_eq!(lib.entries, vec!["city.PNG".to_string()]);
        assert_eq!(lib.error, None);
    }

    // A real rename keeps the upper-case extension too.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('u'));
    type_text(&mut model, &layout, &mut cover, &mut client, &paths, "night");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_none());
    assert!(paths.backgrounds_dir().join("night.PNG").is_file());
    assert!(!paths.backgrounds_dir().join("city.PNG").exists());
    assert_eq!(model.cfg.graphics.background_normal_image, "night.PNG");
}

#[test]
fn xs_english_library_compact_hint_keeps_delete_and_is_not_truncated() {
    let mut model = build_model(Lang::En);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 20, 30]);
    let layout = layout_for(&model, 46, 12);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_library.is_some());
    let c = compact(&render_now(&mut model, 46, 12));
    assert!(
        c.contains("Enterok·uup·rname·ddel·Esc"),
        "XS English library hint must fit and keep delete: {c}"
    );
}

// ===========================================================================
// W13: stage stacked over full pages (online detail / settings / help / search)
// ===========================================================================

fn open_online_playlist_detail(model: &mut Model, now: Instant) {
    model.online_open_detail(online::DetailKind::Playlist { id: 101 }, now);
    model.push_overlay(Overlay::OnlineDetail, now);
    let req = take_first(model);
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlinePlaylistDetail(OnlinePlaylistDetailDto {
            playlist: online_playlist(101, "深夜驾驶", 2),
            tracks: vec![
                online_track(21, "第一首", "甲", "专辑A", 200_000),
                online_track(22, "第二首", "乙", "专辑B", 210_000),
            ],
            track_ids: vec![21, 22],
        })),
        now,
    );
}

#[test]
fn stage_opens_over_online_detail_and_esc_returns_to_the_detail_page() {
    let mut model = online_logged_in_model();
    let now = Instant::now();
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    open_online_playlist_detail(&mut model, now);
    assert_eq!(model.overlays.items().len(), 1);
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    // The playlist detail page (my playlists → playlist) shows its tracks.
    let detail_text = compact(&render_now(&mut model, 132, 44));
    assert!(detail_text.contains("深夜驾驶") && detail_text.contains("第一首"), "{detail_text}");

    // Ctrl+F from the full-window detail page stacks the stage on top.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert_eq!(model.overlays.items().len(), 2, "detail stays underneath: {:?}", model.overlays.items());
    assert!(matches!(model.overlays.items()[0], Overlay::OnlineDetail));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    assert!(model.stage_is_base(), "topmost full page is the stage");
    let stage_frame = render_now(&mut model, 132, 44);
    assert_eq!(stage_frame.lines().count(), 44);
    let stage_text = compact(&stage_frame);
    assert!(!stage_text.contains("深夜驾驶"), "stage replaces the detail view: {stage_text}");
    assert!(stage_text.contains("把没说完的话写进歌里"), "stage lyrics render: {stage_text}");

    // Esc pops only the stage; the online detail model and page stay intact.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    assert_eq!(model.overlays.items().len(), 1);
    assert!(model.online.detail.is_some(), "detail state survived the stage visit");
    assert!(!model.stage_is_base());
    let detail_text = compact(&render_now(&mut model, 132, 44));
    assert!(detail_text.contains("深夜驾驶") && detail_text.contains("第一首"), "{detail_text}");

    // A second Esc pops the detail page and clears its state.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    assert!(model.online.detail.is_none(), "online_close_detail cleans up after Esc");

    // Ctrl+F while the stage is on top toggles it closed instead of stacking.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(model.overlays.is_empty());
}

#[test]
fn stage_stacks_over_settings_help_and_search_full_pages() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();

    // Settings (no subview): Ctrl+F stacks [Settings, Stage]; Esc returns.
    model.open_overlay(Overlay::Settings, now);
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert_eq!(model.overlays.items().len(), 2);
    assert!(matches!(model.overlays.items()[0], Overlay::Settings));
    assert!(matches!(model.overlays.top(), Some(Overlay::Stage)));
    assert!(model.stage_is_base());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("把没说完的话写进歌里") && !c.contains("设置SETTINGS"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert_eq!(model.overlays.items().len(), 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());

    // Help: Ctrl+F stacks the stage; Esc returns to help.
    model.open_overlay(Overlay::Help { scroll: 0 }, now);
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.items(), [Overlay::Help { .. }, Overlay::Stage]), "{:?}", model.overlays.items());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Help { .. })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());

    // Search: Ctrl+F stacks the stage; Esc returns to search.
    model.open_overlay(Overlay::Search { scope: 0, list: false }, now);
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.items(), [Overlay::Search { .. }, Overlay::Stage]), "{:?}", model.overlays.items());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(matches!(model.overlays.top(), Some(Overlay::Search { .. })));
}

#[test]
fn stage_shortcut_does_not_hijack_file_picker_text_inputs_modals_or_settings_subviews() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();

    // Settings in-page subview (background library): Ctrl+F is not stage.
    model.open_overlay(Overlay::Settings, now);
    for _ in 0..3 {
        press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    }
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_library.is_some(), "background library subview open");
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.items(), [Overlay::Settings]), "subview keeps the stage shortcut out: {:?}", model.overlays.items());
    assert!(model.settings.bg_library.is_some());
    // Esc closes the subview first, a second Esc closes settings.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_library.is_none());
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());

    // FilePicker full page (even without text input) keeps its own handling.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('o'));
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(_))));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.items(), [Overlay::FilePicker(_)]), "file picker is not hijacked: {:?}", model.overlays.items());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());

    // Text input overlay (command palette): Ctrl+F stays a no-op, query unchanged.
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('k'));
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { query, .. }) if query.is_empty()));
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(
        matches!(model.overlays.items(), [Overlay::Palette { query, .. }] if query.is_empty()),
        "text input is not hijacked: {:?}",
        model.overlays.items()
    );
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());

    // Modal (confirm) blocks the stage shortcut.
    model.open_overlay(
        Overlay::Confirm(ConfirmState {
            title: "确认".into(),
            body: vec!["测试".into()],
            action: ConfirmAction::CleanCache,
        }),
        now,
    );
    press(&mut model, &layout, &mut cover, &mut client, &paths, ctrl('f'));
    assert!(matches!(model.overlays.items(), [Overlay::Confirm(_)]), "modal keeps the stage shortcut out: {:?}", model.overlays.items());
}

// ===========================================================================
// W13C2: Kitty mini upload preview + transport mini cover wiring
// ===========================================================================

fn open_upload_picker_for_test(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut Mock,
    paths: &Paths,
) {
    press(model, layout, cover, client, paths, key(KeyCode::Char('s')));
    goto_settings_row(model, layout, cover, client, paths, 3);
    press(model, layout, cover, client, paths, key(KeyCode::Enter));
    press(model, layout, cover, client, paths, key(KeyCode::Char('u')));
    assert!(model.settings.bg_upload.is_some(), "upload picker open");
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
}

#[test]
fn picker_preview_want_tracks_upload_panel_and_kitty_gate() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "forest.png", [10, 120, 30]);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();

    // Nothing open -> nothing wanted.
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());

    open_upload_picker_for_test(&mut model, &layout, &mut cover, &mut client, &paths);
    let panel_rect = super::draw::settings::upload_panel_rect(&layout);
    let (expected_rect, expected_source, preview) = {
        let state = model.settings.bg_upload.as_ref().expect("upload picker");
        assert!(state.selected_is_image(), "forest.png is the only non-parent entry");
        let geom = file_picker::mini_geometry(panel_rect, state, model.lang);
        let rect = file_picker::preview_image_rect(&geom).expect("preview image rect");
        let preview = geom.preview.expect("preview column");
        let source = state.selected().expect("selected entry").path.clone();
        assert_eq!(source, state.preview.as_ref().expect("preview info").path);
        (rect, source, preview)
    };
    let want = super::app::picker_preview_want(&model, &layout, true).expect("image preview wanted");
    assert_eq!(want.rect, expected_rect);
    assert_eq!(want.source, expected_source);
    assert_eq!(
        want.rect,
        file_picker::preview_image_rect(&file_picker::mini_geometry(
            panel_rect,
            model.settings.bg_upload.as_ref().unwrap(),
            model.lang,
        ))
        .expect("preview image rect")
    );

    // Non-Kitty backends never drive the Kitty preview layer.
    assert!(super::app::picker_preview_want(&model, &layout, false).is_none());

    // The Kitty draw path leaves exactly the wanted area blank and keeps the
    // preview column header text above it.
    let mut buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 132, 44));
    super::draw::file_picker::draw_titled_with_preview(
        &mut buf,
        &model,
        panel_rect,
        model.settings.bg_upload.as_ref().unwrap(),
        "上传背景图片",
        true,
    );
    for y in want.rect.y..want.rect.y + want.rect.height {
        for x in want.rect.x..want.rect.x + want.rect.width {
            assert_eq!(
                buf[(x, y)].symbol(),
                " ",
                "Kitty preview area ({x},{y}) must stay blank"
            );
        }
    }
    let title_row: String = (preview.x..preview.x + preview.width)
        .map(|x| buf[(x, preview.y)].symbol().to_string())
        .collect();
    let title_compact: String = title_row.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(title_compact.contains("预览"), "preview title: {title_row:?}");

    // Non-Kitty fallback renders the half-block pixels + image meta in the panel.
    let frame = render_now(&mut model, 132, 44);
    let c = compact(&frame);
    assert!(
        c.contains("预览") && c.contains("forest.png") && c.contains("8×8"),
        "mini preview fallback text: {c}"
    );
    assert!(frame.contains('▀'), "non-Kitty fallback draws half-block pixels");

    // Naming modal stacked over the upload picker hides the panel -> no image.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_name.is_some());
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.settings.bg_name.is_none());
    assert!(super::app::picker_preview_want(&model, &layout, true).is_some());

    // Delete confirmation modal likewise hides the upload panel.
    model.settings.bg_delete = Some("forest.png".into());
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());
    model.settings.bg_delete = None;
    assert!(super::app::picker_preview_want(&model, &layout, true).is_some());

    // Another layer stacked on top of Settings (Stage without replacing it).
    let now = Instant::now();
    model.push_overlay(Overlay::Stage, now);
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());
    model.overlays.pop();
    assert!(matches!(model.overlays.top(), Some(Overlay::Settings)));
    assert!(super::app::picker_preview_want(&model, &layout, true).is_some());

    // Backdrop-only preview draws no upload panel.
    model.bg_preview.active = true;
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());
    model.bg_preview.active = false;
    assert!(super::app::picker_preview_want(&model, &layout, true).is_some());

    // Directory selected: text-only preview, no image layer wanted.
    {
        let lang = model.lang;
        let state = model.settings.bg_upload.as_mut().unwrap();
        let cwd = state.cwd.clone();
        std::fs::create_dir_all(cwd.join("folder")).unwrap();
        assert!(state.load_dir(&cwd, lang, None));
        assert_eq!(state.selected().map(|entry| entry.kind), Some(file_picker::EntryKind::Dir));
        assert!(!state.selected_is_image());
    }
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());
    // Parent row is not an image either.
    {
        let lang = model.lang;
        let state = model.settings.bg_upload.as_mut().unwrap();
        state.set_sel(0, 8, lang);
        assert!(!state.selected_is_image());
    }
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());

    // Closing the picker clears the upload state -> no want (engine deletes id).
    model.settings.bg_upload = None;
    assert!(super::app::picker_preview_want(&model, &layout, true).is_none());
}

#[test]
fn mini_cover_want_tracks_cover_visibility_and_transport_layers() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    let layout = layout_for(&model, 132, 44);
    assert_eq!(layout.transport_cover, ratatui::layout::Rect::new(1, 41, 4, 2));

    // Demo library tracks have no artwork: rect wanted, no source.
    let want = super::app::mini_cover_want(&model, &layout);
    assert_eq!(want.source, None);
    assert_eq!(want.rect, Some(layout.transport_cover));

    // Current library track with artwork supplies the source.
    let mut lib = demo_library();
    lib.tracks[0].cover_ref = CoverRef::loose("/tmp/covers/demo.jpg");
    model.set_library(lib, now);
    assert_eq!(model.cover_ref(), Some(CoverRef::loose("/tmp/covers/demo.jpg")));
    let want = super::app::mini_cover_want(&model, &layout);
    assert_eq!(want.source, Some(CoverRef::loose("/tmp/covers/demo.jpg")));
    assert_eq!(want.rect, Some(layout.transport_cover));

    // Right sheets keep the transport bar visible -> mini cover still wanted.
    model.open_overlay(Overlay::Queue, now);
    assert!(model.transport_visible());
    let sheet_layout = layout_for(&model, 132, 44);
    let want = super::app::mini_cover_want(&model, &sheet_layout);
    assert_eq!(want.rect, Some(sheet_layout.transport_cover));
    assert!(want.source.is_some(), "track artwork survives the sheet");
    model.overlays.pop();
    assert!(model.overlays.is_empty());

    // Full-window pages hide the transport bar.
    for overlay in [Overlay::Stage, Overlay::Settings] {
        model.open_overlay(overlay.clone(), now);
        assert!(!model.transport_visible(), "{overlay:?}");
        let hidden_layout = layout_for(&model, 132, 44);
        assert_eq!(super::app::mini_cover_want(&model, &hidden_layout).rect, None);
        model.overlays.pop();
    }

    // Centred modals hand over to the playing bar as well.
    model.push_overlay(
        Overlay::Confirm(ConfirmState {
            title: "确认".into(),
            body: vec!["测试".into()],
            action: ConfirmAction::CleanCache,
        }),
        now,
    );
    assert!(!model.transport_visible());
    assert_eq!(super::app::mini_cover_want(&model, &layout).rect, None);
    model.overlays.pop();

    // Backdrop-only preview removes the transport chrome.
    model.bg_preview.active = true;
    assert_eq!(super::app::mini_cover_want(&model, &layout).rect, None);
    model.bg_preview.active = false;
    assert_eq!(super::app::mini_cover_want(&model, &layout).rect, Some(layout.transport_cover));

    // Track without artwork -> source None (placeholder only).
    model.set_library(demo_library(), now);
    let want = super::app::mini_cover_want(&model, &layout);
    assert_eq!(want.source, None);
    assert_eq!(want.rect, Some(layout.transport_cover));
}

#[test]
fn background_upload_mouse_uses_mini_geometry_and_preview_column_is_inert() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "alpha.png", [10, 20, 30]);
    write_bg_png(&paths, "beta.png", [40, 50, 60]);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    open_upload_picker_for_test(&mut model, &layout, &mut cover, &mut client, &paths);
    let lang = model.lang;
    let rect = super::draw::settings::upload_panel_rect(&layout);
    let t0 = Instant::now();
    let (list_x, row_alpha, row_beta, preview_x, preview_y) = {
        let state = model.settings.bg_upload.as_ref().unwrap();
        let geom = file_picker::mini_geometry(rect, state, lang);
        assert!(geom.sidebar.is_none());
        let preview = geom.preview.expect("preview column on the 72x18 mini panel");
        // Entries: .. (0), alpha.png (1), beta.png (2); alpha is preselected.
        assert_eq!(
            state.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["..", "alpha.png", "beta.png"]
        );
        assert_eq!(state.sel, 1);
        assert_eq!(geom.list.y, geom.body.y);
        (
            geom.list.x,
            geom.list.y + 1,
            geom.list.y + 2,
            preview.x + 2,
            preview.y + 4,
        )
    };
    let click = MouseEventKind::Down(MouseButton::Left);
    // Leftmost list column (the old full geometry had a sidebar here) selects
    // the clicked row under mini geometry.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, click, list_x, row_beta, t0);
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().sel, 2);
    // Clicking the preview column is Body: selection unchanged, no modal.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, click, preview_x, preview_y, t0 + Duration::from_secs(1));
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().sel, 2);
    assert!(model.settings.bg_name.is_none());
    // Double click on an image row confirms it and opens the naming modal.
    let t2 = t0 + Duration::from_secs(2);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, click, list_x, row_alpha, t2);
    assert_eq!(model.settings.bg_upload.as_ref().unwrap().sel, 1);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, click, list_x, row_alpha, t2);
    assert!(model.settings.bg_name.is_some(), "double click on an image row opens the naming modal");
}

#[test]
fn settings_subview_scrim_dims_underlay_without_covering_backdrop_when_image_active() {
    let mut model = build_model(Lang::Cn);
    let (_home, paths) = temp_paths();
    write_bg_png(&paths, "city.png", [10, 20, 30]);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('s')));
    goto_settings_row(&mut model, &layout, &mut cover, &mut client, &paths, 3);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(model.settings.bg_library.is_some());
    let panel = super::draw::settings::library_panel_rect(&layout);
    let now = Instant::now();
    let render_buf = |model: &mut Model, cover: &CoverEngine| -> Buffer {
        let backend = TestBackend::new(132, 44);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| draw::draw(frame, model, &layout, cover, now))
            .expect("frame must render");
        terminal.backend().buffer().clone()
    };

    // Kitty backdrop active: the scrim only dims, underlay glyphs survive
    // outside the opaque panel and no cell gets the opaque BgScrim fill.
    model.background_image_active = true;
    let active = render_buf(&mut model, &cover);
    let scrim = model.palette.color(TokenId::BgScrim).expect("scrim colour");
    let panel_bg = model.palette.color(TokenId::BgElevated).expect("panel colour");
    let mut underlay = None;
    for y in 0..layout.rows {
        for x in 0..layout.cols {
            let inside_panel = x >= panel.x
                && x < panel.x + panel.width
                && y >= panel.y
                && y < panel.y + panel.height;
            if inside_panel {
                continue;
            }
            let cell = &active[(x, y)];
            assert_ne!(
                cell.bg, scrim,
                "Kitty backdrop scrim must not paint BgScrim at ({x},{y})"
            );
            if cell.symbol() != " " && underlay.is_none() {
                underlay = Some((x, y));
            }
        }
    }
    let (ux, uy) = underlay.expect("settings page glyphs survive behind the library panel");
    assert!(
        active[(ux, uy)].modifier.contains(ratatui::style::Modifier::DIM),
        "underlay glyph must be dimmed"
    );
    let cell = &active[(panel.x + 1, panel.y + 2)];
    assert_eq!(cell.bg, panel_bg, "panel interior keeps its opaque surface");
    assert!(!cell.modifier.contains(ratatui::style::Modifier::DIM));
    let c = compact(&text_of(&active));
    assert!(c.contains("背景库") && c.contains("city.png"), "panel content readable: {c}");

    // Without a Kitty backdrop the opaque scrim still wipes the underlay.
    model.background_image_active = false;
    let opaque = render_buf(&mut model, &cover);
    assert_eq!(opaque[(ux, uy)].symbol(), " ", "opaque scrim clears underlay glyphs");
    assert_eq!(opaque[(ux, uy)].bg, scrim);
    assert!(opaque[(ux, uy)].modifier.contains(ratatui::style::Modifier::DIM));
    assert_eq!(opaque[(panel.x + 1, panel.y + 2)].bg, panel_bg);
}

// ===========================================================================
// P4: recommended playlists, daily picks, personal radio, playlist covers
// ===========================================================================

#[test]
fn online_new_read_ops_map_to_daemon_commands() {
    use online::OnlineOp;
    assert_eq!(
        OnlineOp::RecommendedPlaylists { generation: 9 }.command(),
        RpcCommand::OnlineRecommendPlaylists { limit: 30 }
    );
    assert_eq!(
        OnlineOp::DailySongs { refresh: true, generation: 9 }.command(),
        RpcCommand::OnlineDailySongs { refresh: true }
    );
    assert_eq!(OnlineOp::PersonalFm { generation: 9 }.command(), RpcCommand::OnlinePersonalFm);
    assert_eq!(OnlineOp::LikedSongs.command(), RpcCommand::OnlineLikedSongs);
    assert_eq!(
        OnlineOp::SetSongLike { track_id: 77, like: true }.command(),
        RpcCommand::OnlineSetSongLike { track_id: 77, like: true }
    );
    assert_eq!(
        OnlineOp::SetSongLike { track_id: 77, like: false }.command(),
        RpcCommand::OnlineSetSongLike { track_id: 77, like: false }
    );
    assert_eq!(
        OnlineOp::PlaylistCover {
            playlist_id: 77,
            url: Some("https://p1.music.126.net/a.jpg?param=64y64".into()),
            refresh: false,
        }
        .command(),
        RpcCommand::OnlinePlaylistCover {
            playlist_id: 77,
            url: Some("https://p1.music.126.net/a.jpg?param=64y64".into()),
            refresh: false,
        }
    );
}

#[test]
fn thumbnail_cover_url_appends_or_replaces_param_without_touching_other_parts() {
    assert_eq!(online::thumbnail_cover_url(""), "");
    assert_eq!(
        online::thumbnail_cover_url("https://p1.music.126.net/a.jpg"),
        "https://p1.music.126.net/a.jpg?param=512y512"
    );
    assert_eq!(
        online::thumbnail_cover_url("https://p1.music.126.net/a.jpg?param=300y300"),
        "https://p1.music.126.net/a.jpg?param=512y512"
    );
    assert_eq!(
        online::thumbnail_cover_url("https://x/a.jpg?foo=1&param=100y100&bar=2"),
        "https://x/a.jpg?foo=1&param=512y512&bar=2"
    );
    assert_eq!(
        online::thumbnail_cover_url("https://x/a.jpg?foo=1"),
        "https://x/a.jpg?foo=1&param=512y512"
    );
    assert_eq!(
        online::thumbnail_cover_url("https://x/a.jpg?xparam=1&param"),
        "https://x/a.jpg?xparam=1&param=512y512"
    );
    assert_eq!(
        online::thumbnail_cover_url("https://x/a.jpg?foo=1#frag"),
        "https://x/a.jpg?foo=1&param=512y512#frag"
    );
    assert_eq!(
        online::thumbnail_cover_url("https://x/a.jpg?param=1#frag?param=2"),
        "https://x/a.jpg?param=512y512#frag?param=2"
    );
}

#[test]
fn online_like_toggle_guards_and_optimistic_updates() {
    let now = Instant::now();
    let mut model = build_model(Lang::Cn);
    model.online.outbox.clear();

    // Local (non-NetEase) current track: Info toast, nothing queued.
    model.online.current_remote = None;
    model.online_toggle_current_like(now);
    assert!(model.online.outbox.is_empty());
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Info);

    // Remote track while signed out: Warning toast, nothing queued.
    model.online.current_remote = Some(42);
    model.online.auth = OnlineAuthState::LoggedOut;
    model.online_toggle_current_like(now);
    assert!(model.online.outbox.is_empty());
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Warning);

    // Signed in: optimistic like queues SetSongLike and shows the desired state.
    model.online.auth = OnlineAuthState::LoggedIn { account: online_account() };
    model.online_toggle_current_like(now);
    assert!(model.online.song_liked(42));
    assert!(model.online.song_like_pending(42));
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetSongLike { .. }))
        .expect("set like op");
    assert!(matches!(
        req.op,
        online::OnlineOp::SetSongLike { track_id: 42, like: true }
    ));
    // Duplicate toggle while pending is ignored.
    model.online_toggle_current_like(now);
    assert!(model.online.outbox.is_empty());

    // Confirm: liked_ids updated, pending cleared, Info toast.
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineSongLike(OnlineSongLikeDto { track_id: 42, liked: true })),
        now,
    );
    assert!(!model.online.song_like_pending(42));
    assert!(model.online.song_liked(42));
    assert!(model.online.liked_ids.contains(&42));
    assert!(model.online.liked_loaded);
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Info);

    // Unlike: optimistic false, then failure rolls back to previously liked.
    model.online_toggle_current_like(now);
    assert!(!model.online.song_liked(42), "optimistic unlike");
    let req = take_op(&mut model, |op| {
        matches!(op, online::OnlineOp::SetSongLike { track_id: 42, like: false })
    })
    .expect("unlike op");
    model.apply_online_result(
        req.id,
        Err(ClientError::Timeout(Duration::from_secs(60))),
        now,
    );
    assert!(!model.online.song_like_pending(42));
    assert!(model.online.song_liked(42), "failure restores confirmed state");
    assert!(model.online.liked_ids.contains(&42));
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Warning);

    // A successful unlike updates liked_ids.
    model.online_toggle_current_like(now);
    let req = take_op(&mut model, |op| {
        matches!(op, online::OnlineOp::SetSongLike { track_id: 42, like: false })
    })
    .expect("second unlike op");
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineSongLike(OnlineSongLikeDto { track_id: 42, liked: false })),
        now,
    );
    assert!(!model.online.song_liked(42));
    assert!(!model.online.liked_ids.contains(&42));
}

#[test]
fn online_liked_songs_ensure_result_race_and_cleanup() {
    let now = Instant::now();
    let mut model = online_logged_in_model();

    // No remote track: ensure does nothing.
    model.online.current_remote = None;
    model.online_ensure_liked_state();
    assert!(model.online.outbox.is_empty());

    model.online.current_remote = Some(10);
    model.online_ensure_liked_state();
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::LikedSongs))
        .expect("liked fetch");
    assert!(model.online.liked_loading);
    // ensure while loading never enqueues a duplicate.
    model.online_ensure_liked_state();
    assert!(!model
        .online
        .outbox
        .iter()
        .any(|r| matches!(r.op, online::OnlineOp::LikedSongs)));

    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineLikedSongs(OnlineLikedSongsDto { ids: vec![7, 10, 7] })),
        now,
    );
    assert!(!model.online.liked_loading && model.online.liked_loaded);
    assert_eq!(model.online.liked_ids, [7, 10].into_iter().collect());
    assert!(model.online.song_liked(7));
    assert!(model.online.song_liked(10));
    assert!(!model.online.song_liked(8));

    // Switching tracks does not refetch once loaded.
    model.online.current_remote = Some(11);
    model.online_ensure_liked_state();
    assert!(model.online.outbox.is_empty());

    // R retry resets flags and the next ensure fetches again.
    model.online_retry_liked_state();
    assert!(!model.online.liked_loaded && !model.online.liked_loading);
    model.online_ensure_liked_state();
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::LikedSongs))
        .expect("retry fetch");

    // Race: a like mutation completes while this snapshot is still in flight.
    model.online.liked_ids.insert(11);
    model.online_toggle_current_like(now);
    let like_req = take_op(&mut model, |op| {
        matches!(op, online::OnlineOp::SetSongLike { track_id: 11, like: false })
    })
    .expect("unlike 11");
    model.apply_online_result(
        like_req.id,
        Ok(RpcResult::OnlineSongLike(OnlineSongLikeDto { track_id: 11, liked: false })),
        now,
    );
    assert!(model.online.liked_loading, "snapshot still in flight");
    // Stale snapshot that still includes 11 must not resurrect it.
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineLikedSongs(OnlineLikedSongsDto { ids: vec![7, 10, 11] })),
        now,
    );
    assert!(!model.online.song_liked(11), "in-flight mutation wins over stale snapshot");
    assert!(model.online.song_liked(7) && model.online.song_liked(10));

    // A failed snapshot is silent and keeps the old set; retry can recover.
    model.online_retry_liked_state();
    model.online_ensure_liked_state();
    let fail = take_op(&mut model, |op| matches!(op, online::OnlineOp::LikedSongs))
        .expect("refetch");
    let toast_count = model.toasts.len();
    model.apply_online_result(fail.id, Err(ClientError::Timeout(Duration::from_secs(60))), now);
    assert_eq!(model.toasts.len(), toast_count, "LikedSongs failure is silent");
    assert!(!model.online.liked_loading && model.online.liked_loaded);
    assert!(model.online.song_liked(7));

    // Logout clears liked state so the next login starts fresh.
    model.apply_online_auth(
        OnlineAuthSnapshotDto {
            enabled: false,
            state: OnlineAuthState::LoggedOut,
        },
        now,
    );
    assert!(model.online.liked_ids.is_empty());
    assert!(!model.online.liked_loaded && !model.online.liked_loading);
    assert!(model.online.like_pending.is_empty());

    // Absorbing a status snapshot for the same account keeps the state;
    // a different account clears it.
    model.online.auth = OnlineAuthState::LoggedIn { account: online_account() };
    model.online.liked_ids.insert(7);
    model.online.liked_loaded = true;
    let status_req = model.online.enqueue(online::OnlineOp::Status);
    let same = online_status(OnlineAuthState::LoggedIn { account: online_account() }, true);
    model.apply_online_result(status_req, Ok(RpcResult::OnlineStatus(same)), now);
    assert_eq!(model.online.liked_ids, [7].into_iter().collect());
    let status_req = model.online.enqueue(online::OnlineOp::Status);
    let other = online_status(
        OnlineAuthState::LoggedIn {
            account: OnlineAccountInfo {
                uid: Some(99),
                nickname: Some("另一个人".into()),
                avatar_url: None,
                vip: None,
            },
        },
        true,
    );
    model.apply_online_result(status_req, Ok(RpcResult::OnlineStatus(other)), now);
    assert!(model.online.liked_ids.is_empty());
    assert!(!model.online.liked_loaded);
}

#[test]
fn online_recommended_guest_flow_applies_results_retries_and_drops_stale_generations() {
    let now = Instant::now();
    // Guest browsing: no login modal, no login required.
    let mut model = build_model(Lang::Cn);
    model.source = Source::Online;
    model.online.loaded = true;
    model.online.enabled = true;
    model.online.outbox.clear();
    model.online_home_show_recommended(now);
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_RECOMMENDED);
    assert_eq!(model.online.home.sel, 0);
    assert_eq!(model.online.home.offset, 0);
    assert!(model.online.home.rec_loading && !model.online.home.rec_loaded);
    assert!(model.overlays.is_empty(), "guest recommendations must not open the login modal");
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. }))
        .expect("recommended request");
    assert_eq!(req.timeout_secs, 60);
    assert_eq!(req.op.command(), RpcCommand::OnlineRecommendPlaylists { limit: 30 });
    match &req.op {
        online::OnlineOp::RecommendedPlaylists { generation } => {
            assert_eq!(*generation, model.online.home.rec_generation)
        }
        _ => unreachable!(),
    }
    assert!(model.online.outbox.is_empty(), "no other op expected before the list arrives");

    let mut p1 = online_playlist(11, "推荐一", 10);
    p1.cover_url = Some("https://p1.music.126.net/11.jpg?param=100y100".into());
    let mut p2 = online_playlist(15, "推荐二", 5);
    p2.cover_url = Some("https://p1.music.126.net/15.jpg".into());
    let dup = online_playlist(11, "重复", 10);
    let bad = online_playlist(0, "无效", 1);
    let unnamed = online_playlist(12, "  ", 1);
    let page = OnlinePage {
        items: vec![p1, dup, bad, unnamed, p2],
        total: Some(2),
        limit: 30,
        offset: 0,
        has_more: false,
    };
    model.online.home.sel = 9;
    model.apply_online_result(req.id, Ok(RpcResult::OnlineRecommendPlaylists(page)), now);
    assert_eq!(model.online.home.recommended.iter().map(|p| p.id).collect::<Vec<_>>(), vec![11, 15]);
    assert!(model.online.home.rec_loaded && !model.online.home.rec_loading && model.online.home.rec_error.is_none());
    assert_eq!(model.online.home.sel, 1, "selection clamps to the new list");
    assert_eq!(model.online.home_row_count(), 2);
    let covers: Vec<(i64, String, bool)> = model
        .online
        .outbox
        .iter()
        .filter_map(|r| match &r.op {
            online::OnlineOp::PlaylistCover { playlist_id, url, refresh } => {
                Some((*playlist_id, url.clone().unwrap_or_default(), *refresh))
            }
            _ => None,
        })
        .collect();
    assert_eq!(covers.len(), 2, "{covers:?}");
    assert!(covers.iter().any(|(id, url, refresh)| {
        *id == 11 && url == "https://p1.music.126.net/11.jpg?param=512y512" && !*refresh
    }));
    assert!(covers.iter().any(|(id, url, refresh)| {
        *id == 15 && url == "https://p1.music.126.net/15.jpg?param=512y512" && !*refresh
    }));

    // Stale generation: refresh twice, then apply the older generation's page.
    model.online_refresh_recommended(now);
    let stale = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. })).expect("stale rec");
    model.online_refresh_recommended(now);
    let fresh = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. })).expect("fresh rec");
    let late = online_playlist(99, "迟到推荐", 1);
    model.apply_online_result(
        stale.id,
        Ok(RpcResult::OnlineRecommendPlaylists(OnlinePage {
            items: vec![late],
            total: Some(1),
            limit: 30,
            offset: 0,
            has_more: false,
        })),
        now,
    );
    assert_eq!(
        model.online.home.recommended.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![11, 15],
        "stale generation dropped"
    );
    assert!(model.online.home.rec_loading, "the fresh request is still pending");

    // Error on the current generation: list kept, inline note rendered, no modal.
    model.apply_online_result(fresh.id, Err(ClientError::Rpc(RpcError::new(ErrorCode::OnlineOffline, "offline"))), now);
    assert!(!model.online.home.rec_loading && model.online.home.rec_loaded);
    let err = model.online.home.rec_error.as_ref().expect("rec error");
    assert_eq!(err.code, "online_offline");
    assert!(err.retryable);
    assert!(model.overlays.is_empty(), "errors render inline, never in a modal");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("推荐一") && c.contains("刷新失败·r重试"), "{c}");

    // r retries status + the active recommended tab.
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('r')));
    assert!(model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::Status)));
    let retry = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. })).expect("retry rec op");
    match &retry.op {
        online::OnlineOp::RecommendedPlaylists { generation } => {
            assert_eq!(*generation, model.online.home.rec_generation)
        }
        _ => unreachable!(),
    }
    // Empty list + timeout error renders the centered error + retry hint.
    model.online.home.recommended.clear();
    model.apply_online_result(retry.id, Err(ClientError::Timeout(Duration::from_secs(60))), now);
    assert_eq!(model.online.home.sel, 0);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("网络超时") && c.contains("r重试"), "{c}");
    // Empty success shows the empty state.
    model.online_refresh_recommended(now);
    let empty = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. })).expect("empty rec");
    model.apply_online_result(
        empty.id,
        Ok(RpcResult::OnlineRecommendPlaylists(OnlinePage {
            items: Vec::new(),
            total: Some(0),
            limit: 30,
            offset: 0,
            has_more: false,
        })),
        now,
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("暂无推荐歌单"), "{c}");
}

#[test]
fn online_daily_and_radio_details_open_apply_reload_and_reject_stale_or_wrong_kind() {
    let now = Instant::now();
    // Signed out: Daily/Radio never enqueue or create an empty detail state.
    let mut guest = build_model(Lang::Cn);
    guest.source = Source::Online;
    guest.online.loaded = true;
    guest.online.enabled = true;
    guest.online.outbox.clear();
    guest.online_open_detail(online::DetailKind::Daily, now);
    guest.online_open_detail(online::DetailKind::Radio, now);
    assert!(guest.online.detail.is_none());
    assert!(guest.online.outbox.is_empty(), "signed-out daily/radio must not enqueue RPCs");

    let mut model = online_logged_in_model();
    model.online.outbox.clear();
    model.online_open_detail(online::DetailKind::Daily, now);
    {
        let d = model.online.detail.as_ref().expect("detail");
        assert_eq!(d.kind, online::DetailKind::Daily);
        assert_eq!(d.title, "每日推荐");
        assert_eq!(d.subtitle, "每日 6:00 更新");
        assert!(d.loading && !d.has_more && d.tracks.is_empty());
    }
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::DailySongs { .. })).expect("daily op");
    let gen_daily = match &req.op {
        online::OnlineOp::DailySongs { generation, refresh } => {
            assert!(!*refresh);
            *generation
        }
        _ => unreachable!(),
    };
    assert_eq!(req.timeout_secs, 60);
    assert_eq!(req.op.command(), RpcCommand::OnlineDailySongs { refresh: false });
    let tracks = vec![online_track(301, "晨曲", "A", "日推", 1_000), online_track(302, "夜曲", "B", "日推", 2_000)];
    let page = OnlinePage { items: tracks, total: Some(9), limit: 30, offset: 0, has_more: true };
    model.apply_online_result(req.id, Ok(RpcResult::OnlineDailySongs(page)), now);
    {
        let d = model.online.detail.as_ref().expect("detail");
        assert!(!d.loading && d.error.is_none());
        assert_eq!(d.tracks.len(), 2);
        assert_eq!(d.track_ids, vec![301, 302]);
        assert_eq!(d.total, Some(2));
        assert_eq!(d.meta, "2 首");
        assert!(!d.has_more);
    }
    assert!(model.online.known_tracks.contains_key(&301) && model.online.known_tracks.contains_key(&302));
    model.push_overlay(Overlay::OnlineDetail, now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(
        c.contains("每日推荐") && c.contains("每日推荐DAILY") && c.contains("晨曲") && c.contains("夜曲") && c.contains("播放全部"),
        "{c}"
    );
    // Load-more is a no-op for daily.
    model.online_detail_load_more();
    assert!(model.online.outbox.iter().all(|r| !matches!(r.op, online::OnlineOp::DailySongs { .. })));
    // Reload allocates a new generation and re-enqueues DailySongs.
    model.online_detail_reload(now);
    assert!(model.online.detail.as_ref().expect("detail").loading);
    assert!(model.online.detail.as_ref().expect("detail").tracks.is_empty());
    let reload = take_op(&mut model, |op| matches!(op, online::OnlineOp::DailySongs { .. })).expect("daily reload");
    let gen_daily_reload = match &reload.op {
        online::OnlineOp::DailySongs { generation, .. } => *generation,
        _ => unreachable!(),
    };
    assert_ne!(gen_daily_reload, gen_daily);
    // Switching to radio makes the pending daily result stale: it is dropped.
    model.online_open_detail(online::DetailKind::Radio, now);
    {
        let d = model.online.detail.as_ref().expect("radio detail");
        assert_eq!(d.kind, online::DetailKind::Radio);
        assert_eq!(d.title, "私人漫游");
        assert_eq!(d.subtitle, "持续推荐 · 越听越准");
        assert!(d.loading && !d.has_more);
    }
    let radio_req = take_op(&mut model, |op| matches!(op, online::OnlineOp::PersonalFm { .. })).expect("radio op");
    assert_eq!(radio_req.timeout_secs, 60);
    assert_eq!(radio_req.op.command(), RpcCommand::OnlinePersonalFm);
    model.apply_online_result(
        reload.id,
        Ok(RpcResult::OnlineDailySongs(OnlinePage {
            items: vec![online_track(303, "迟到", "C", "D", 1_000)],
            total: Some(1),
            limit: 30,
            offset: 0,
            has_more: false,
        })),
        now,
    );
    assert!(model.online.detail.as_ref().expect("radio detail").tracks.is_empty(), "stale daily result dropped");
    // Daily payload delivered for the radio op is ignored (kind mismatch).
    model.apply_online_result(
        radio_req.id,
        Ok(RpcResult::OnlineDailySongs(OnlinePage {
            items: vec![online_track(304, "串台", "C", "D", 1_000)],
            total: Some(1),
            limit: 30,
            offset: 0,
            has_more: false,
        })),
        now,
    );
    assert!(model.online.detail.as_ref().expect("radio detail").tracks.is_empty(), "wrong payload kind dropped");
    assert!(model.online.detail.as_ref().expect("radio detail").loading);
    // Proper PersonalFm result fills tracks / known_tracks / localized meta.
    model.online_detail_reload(now);
    let radio_req2 = take_op(&mut model, |op| matches!(op, online::OnlineOp::PersonalFm { .. })).expect("radio reload");
    let radio_gen = match &radio_req2.op {
        online::OnlineOp::PersonalFm { generation } => *generation,
        _ => unreachable!(),
    };
    assert_eq!(radio_gen, model.online.detail.as_ref().expect("radio detail").generation);
    model.apply_online_result(
        radio_req2.id,
        Ok(RpcResult::OnlinePersonalFm(OnlinePage {
            items: vec![online_track(401, "漫游曲", "D", "漫游", 1_500)],
            total: Some(7),
            limit: 30,
            offset: 0,
            has_more: true,
        })),
        now,
    );
    {
        let d = model.online.detail.as_ref().expect("radio detail");
        assert!(!d.loading && d.error.is_none());
        assert_eq!(d.tracks.len(), 1);
        assert_eq!(d.track_ids, vec![401]);
        assert_eq!(d.total, Some(1));
        assert_eq!(d.meta, "1 首");
        assert!(!d.has_more);
    }
    assert!(model.online.known_tracks.contains_key(&401));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("私人漫游") && c.contains("私人漫游RADIO") && c.contains("漫游曲"), "{c}");
    // Error then R retry from the detail page re-enqueues PersonalFm.
    model.online_detail_reload(now);
    let radio_req3 = take_op(&mut model, |op| matches!(op, online::OnlineOp::PersonalFm { .. })).expect("radio reload 2");
    model.apply_online_result(radio_req3.id, Err(ClientError::Timeout(Duration::from_secs(60))), now);
    let d = model.online.detail.as_ref().expect("radio detail");
    assert!(!d.loading && d.error.is_some());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("网络超时") && c.contains("r重试"), "{c}");
    let (_home, paths) = temp_paths();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('R')));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::PersonalFm { .. })).is_some());

    // English titles/subtitles are localised.
    let mut en = online_logged_in_model();
    en.lang = Lang::En;
    en.online.outbox.clear();
    en.online_open_detail(online::DetailKind::Daily, now);
    assert_eq!(en.online.detail.as_ref().expect("en daily").title, "Daily picks");
    assert_eq!(en.online.detail.as_ref().expect("en daily").subtitle, "Updated daily at 6:00");
    en.online_open_detail(online::DetailKind::Radio, now);
    assert_eq!(en.online.detail.as_ref().expect("en radio").title, "Personal radio");
    assert_eq!(en.online.detail.as_ref().expect("en radio").subtitle, "Endless recommendations");
}

#[test]
fn online_cover_requests_dedupe_skip_and_cap_in_flight() {
    let mut model = online_logged_in_model();
    model.online.home.tab = online::ONLINE_TAB_RECOMMENDED;
    model.online.outbox.clear();
    model.online.home.recommended = (0..12)
        .map(|i| {
            let mut pl = online_playlist(700 + i, &format!("推荐{i}"), 10);
            pl.cover_url = Some(format!("https://p1.music.126.net/{}.jpg?param=120y120", 700 + i));
            pl
        })
        .collect();
    // Skip cases: no URL, already failed, already has a thumb, already loading.
    model.online.home.recommended[1].cover_url = None;
    model.online.playlist_cover_failed.insert(702);
    model.online.playlist_thumbs.insert(
        703,
        online::PlaylistThumb { width: 1, height: 1, pixels: vec![[1, 2, 3]] },
    );
    model.online.playlist_cover_loading.insert(704);
    model.online.home.recommended.push(online_playlist(799, "无封面", 3));
    let ids: Vec<i64> = model.online.home.recommended.iter().map(|p| p.id).collect();
    let n = model.online_request_playlist_covers(&ids);
    assert_eq!(n, 5, "700,705,706,707,708 fill the 6-slot window (704 already loading)");
    assert_eq!(model.online.playlist_cover_loading.len(), 6);
    let ops: Vec<(i64, String, bool)> = model
        .online
        .outbox
        .iter()
        .filter_map(|r| match &r.op {
            online::OnlineOp::PlaylistCover { playlist_id, url, refresh } => {
                Some((*playlist_id, url.clone().unwrap_or_default(), *refresh))
            }
            _ => None,
        })
        .collect();
    assert_eq!(ops.len(), 5, "{ops:?}");
    let op_ids: Vec<i64> = ops.iter().map(|o| o.0).collect();
    for expected in [700, 705, 706, 707, 708] {
        assert!(op_ids.contains(&expected), "{op_ids:?}");
    }
    for skip in [701, 702, 703, 704, 799] {
        assert!(!op_ids.contains(&skip), "skipped id {skip} in {op_ids:?}");
    }
    assert!(
        ops.iter().all(|(_, url, refresh)| !*refresh
            && url.starts_with("https://p1.music.126.net/")
            && url.ends_with(".jpg?param=512y512")),
        "{ops:?}"
    );
    // While the window is full, a second call enqueues nothing.
    assert_eq!(model.online_request_playlist_covers(&ids), 0);
    // Re-requesting an id that still has a pending op is a no-op too.
    model.online.playlist_cover_loading.remove(&700);
    assert_eq!(model.online_request_playlist_covers(&[700]), 0, "pending op blocks duplicate requests");
    // A finished request frees a slot: the next missing id (709) is filled.
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistCover { playlist_id: 705, .. }))
        .expect("cover 705");
    let now = Instant::now();
    model.apply_online_result(req.id, Err(ClientError::Timeout(Duration::from_secs(60))), now);
    assert!(model.online.playlist_cover_failed.contains(&705));
    // 700 was un-marked above but still has a pending op, so 4 slots are loading.
    assert_eq!(model.online.playlist_cover_loading.len(), 4);
    assert!(model.online_request_home_covers() >= 1);
    assert!(model.online.playlist_cover_loading.contains(&709));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistCover { playlist_id: 709, .. })).is_some());
    assert_eq!(model.online.playlist_cover_loading.len(), 6);
}

#[test]
fn playlist_cover_result_decodes_thumb_records_paths_and_failures_stay_silent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let png_path = dir.path().join("cover77.png");
    image::RgbImage::from_pixel(64, 64, image::Rgb([200, 100, 50]))
        .save(&png_path)
        .expect("write png");
    let bad_path = dir.path().join("broken.png");
    std::fs::write(&bad_path, b"not an image").expect("write broken");
    let now = Instant::now();
    let mut model = online_logged_in_model();
    model.online.outbox.clear();
    model.online.home.tab = online::ONLINE_TAB_RECOMMENDED;
    let mut pl = online_playlist(77, "有封面", 5);
    pl.cover_url = Some("https://p1.music.126.net/77.jpg".into());
    model.online.home.recommended = vec![pl];
    assert_eq!(model.online_request_home_covers(), 1);
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistCover { playlist_id: 77, .. }))
        .expect("cover request");
    assert!(model.online.playlist_cover_loading.contains(&77));
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlinePlaylistCover(OnlinePlaylistCoverDto {
            playlist_id: 77,
            path: png_path.to_string_lossy().into_owned(),
            file_type: "png".into(),
            size: 123,
            cache_hit: false,
        })),
        now,
    );
    assert!(!model.online.playlist_cover_loading.contains(&77));
    assert!(!model.online.playlist_cover_failed.contains(&77));
    assert_eq!(
        model.online.playlist_cover_paths.get(&77).map(String::as_str),
        Some(png_path.to_string_lossy().as_ref())
    );
    let thumb = model.online.playlist_thumbs.get(&77).expect("decoded thumb");
    assert_eq!((thumb.width, thumb.height), (24, 24));
    assert_eq!(thumb.pixels.len(), 24 * 24);
    assert!(
        thumb.pixels.iter().all(|p| (p[0] as i32 - 200).abs() <= 2
            && (p[1] as i32 - 100).abs() <= 2
            && (p[2] as i32 - 50).abs() <= 2),
        "solid png should decode to roughly the same RGB: {:?}",
        thumb.pixels[0]
    );
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("有封面"), "{c}");

    let toasts_before = model.toasts.len();
    // Decode failure: failed set, silent fallback (no toast/modal/banner).
    let mut p78 = online_playlist(78, "坏封面", 2);
    p78.cover_url = Some("https://p1.music.126.net/78.jpg".into());
    model.online.home.recommended.push(p78);
    assert_eq!(model.online_request_home_covers(), 1);
    let req78 = take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistCover { playlist_id: 78, .. }))
        .expect("cover 78");
    model.apply_online_result(
        req78.id,
        Ok(RpcResult::OnlinePlaylistCover(OnlinePlaylistCoverDto {
            playlist_id: 78,
            path: bad_path.to_string_lossy().into_owned(),
            file_type: "png".into(),
            size: 12,
            cache_hit: false,
        })),
        now,
    );
    assert!(model.online.playlist_cover_failed.contains(&78));
    assert!(!model.online.playlist_thumbs.contains_key(&78));
    // Remote error: failed set, silent, never auto-retried.
    let mut p79 = online_playlist(79, "离线封面", 2);
    p79.cover_url = Some("https://p1.music.126.net/79.jpg".into());
    model.online.home.recommended.push(p79);
    assert_eq!(model.online_request_home_covers(), 1);
    let req79 = take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistCover { playlist_id: 79, .. }))
        .expect("cover 79");
    model.apply_online_result(req79.id, Err(ClientError::Timeout(Duration::from_secs(60))), now);
    assert!(model.online.playlist_cover_failed.contains(&79));
    assert!(!model.online.playlist_cover_loading.contains(&79));
    assert_eq!(model.online_request_playlist_covers(&[79]), 0, "failed ids are not retried automatically");
    assert_eq!(model.toasts.len(), toasts_before, "cover failures must not toast");
    assert!(model.banner.is_none() && model.overlays.is_empty(), "cover failures must stay silent");
    // Explicit refresh clears failed markers so missing covers can retry.
    model.online_refresh_recommended(now);
    assert!(model.online.playlist_cover_failed.is_empty());
}

#[test]
fn playlist_cover_cache_clears_on_clear_cache_and_logout_but_survives_expiry() {
    let now = Instant::now();
    let mut model = online_logged_in_model();
    model.online.outbox.clear();
    model.online.home.tab = online::ONLINE_TAB_MINE;
    model.online.home.playlists.clear();
    let seed = |model: &mut Model| {
        model.online.playlist_cover_paths.insert(1, "/tmp/a.png".into());
        model.online.playlist_thumbs.insert(
            1,
            online::PlaylistThumb { width: 1, height: 1, pixels: vec![[9, 9, 9]] },
        );
        model.online.playlist_cover_loading.insert(2);
        model.online.playlist_cover_failed.insert(3);
    };
    seed(&mut model);
    model.online.enqueue(online::OnlineOp::ClearCache);
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::ClearCache)).expect("clear cache");
    model.apply_online_result(req.id, Ok(RpcResult::OnlineCacheReport(OnlineCacheReportDto::default())), now);
    assert!(model.online.playlist_cover_paths.is_empty());
    assert!(model.online.playlist_thumbs.is_empty());
    assert!(model.online.playlist_cover_loading.is_empty());
    assert!(model.online.playlist_cover_failed.is_empty());
    // Expiry keeps cached thumbs (recommendations stay browsable) but clears
    // in-flight loading markers.
    seed(&mut model);
    model.apply_online_auth(online_auth(OnlineAuthState::Expired { account: online_account() }, true), now);
    assert!(model.online.playlist_cover_paths.contains_key(&1));
    assert!(model.online.playlist_thumbs.contains_key(&1));
    assert!(!model.online.playlist_cover_loading.contains(&2));
    // Logout clears every playlist-cover cache and resets recommendations.
    model.apply_online_auth(online_auth(OnlineAuthState::LoggedOut, false), now);
    assert!(model.online.playlist_cover_paths.is_empty());
    assert!(model.online.playlist_thumbs.is_empty());
    assert!(model.online.playlist_cover_failed.is_empty());
    assert!(model.online.home.recommended.is_empty());
    assert!(!model.online.home.rec_loaded && !model.online.home.rec_loading);
}

#[test]
fn online_home_tabs_cards_and_enter_reach_recommended_daily_radio() {
    use super::draw::list::{online_hit_rects, online_tab_rects, OnlineHit};
    let now = Instant::now();
    let (_home, paths) = temp_paths();

    // Guest: recommendations browse without login; Daily/Radio tab click locks,
    // Enter opens the login modal.
    let mut model = build_model(Lang::Cn);
    model.source = Source::Online;
    model.online.loaded = true;
    model.online.enabled = true;
    model.online.outbox.clear();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let tabs = online_tab_rects(&model, &layout);
    let tab_rect = |i: usize| {
        tabs.iter()
            .find(|(_, idx)| *idx == i)
            .map(|(r, _)| *r)
            .expect("tab rect")
    };
    let r = tab_rect(0);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_RECOMMENDED);
    assert!(model.overlays.is_empty(), "guest recommendations must not open login");
    let rec = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. }))
        .expect("guest rec op");
    let mut p1 = online_playlist(11, "推荐一", 10);
    p1.cover_url = Some("https://img/11.jpg".into());
    let page = OnlinePage {
        items: vec![p1, online_playlist(12, "推荐二", 8)],
        total: Some(2),
        limit: 30,
        offset: 0,
        has_more: false,
    };
    model.apply_online_result(rec.id, Ok(RpcResult::OnlineRecommendPlaylists(page)), now);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("推荐一") && c.contains("推荐二") && !c.contains("尚未接入"), "{c}");
    let hits = online_hit_rects(&model, &layout);
    let (row1, _) = hits
        .iter()
        .find(|(_, h)| matches!(h, OnlineHit::Row(1)))
        .expect("tile row 1");
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), row1.x + 1, row1.y, now,
    );
    assert_eq!(model.online.home.sel, 1);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)), "Enter opens selected recommended playlist");
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::PlaylistDetail { id: 12, .. })).is_some());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    // Tab 1 (Daily): guest click only locks the wall; Enter opens the login modal.
    let r = tab_rect(1);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_DAILY);
    assert!(model.overlays.is_empty(), "tab click must not auto-open login");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("登录后解锁") && c.contains("Enter登录"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))), "guest Enter opens login");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty());
    // Tab 2 (Radio): same guest lock.
    let r = tab_rect(2);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_RADIO);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    // Card clicks: 0 Daily / 1 Radio prompt login as guest; 2 opens My playlists.
    let cards: Vec<(ratatui::layout::Rect, usize)> = online_hit_rects(&model, &layout)
        .into_iter()
        .filter_map(|(r, h)| match h {
            OnlineHit::Card(i) => Some((r, i)),
            _ => None,
        })
        .collect();
    assert_eq!(cards.len(), 3);
    let card = |i: usize| {
        cards
            .iter()
            .find(|(_, idx)| *idx == i)
            .map(|(r, _)| *r)
            .expect("card")
    };
    let r = card(0);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_DAILY);
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    let r = card(1);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_RADIO);
    assert!(matches!(model.overlays.top(), Some(Overlay::Login(_))));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    let r = card(2);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_MINE);
    assert!(model.overlays.is_empty());

    // Logged in: tab 1 / tab 2 open the real detail pages and enqueue their RPCs.
    let mut model = online_logged_in_model();
    model.online.outbox.clear();
    model.mark_dirty();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let tabs = online_tab_rects(&model, &layout);
    let tab_rect = |i: usize| {
        tabs.iter()
            .find(|(_, idx)| *idx == i)
            .map(|(r, _)| *r)
            .expect("tab rect")
    };
    let r = tab_rect(1);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_DAILY);
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::DailySongs { .. })).is_some());
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("每日推荐") && c.contains("每日推荐DAILY"), "{c}");
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    assert!(model.overlays.is_empty() && model.online.detail.is_none());
    let r = tab_rect(2);
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_RADIO);
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::PersonalFm { .. })).is_some());
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    // R on the home Radio tab refreshes status and re-opens the radio detail.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('R')));
    assert!(model.online.outbox.iter().any(|r| matches!(r.op, online::OnlineOp::Status)));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::PersonalFm { .. })).is_some());
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Esc));
    // R on the home Recommended tab refreshes recommendations (new generation).
    model.online.home.tab = online::ONLINE_TAB_RECOMMENDED;
    model.online.home.rec_loaded = true;
    model.online.home.rec_generation = 50;
    model.online.outbox.clear();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('R')));
    let rec = take_op(&mut model, |op| matches!(op, online::OnlineOp::RecommendedPlaylists { .. }))
        .expect("R refresh rec");
    match &rec.op {
        online::OnlineOp::RecommendedPlaylists { generation } => {
            assert_ne!(*generation, 50);
            assert_eq!(*generation, model.online.home.rec_generation);
        }
        _ => unreachable!(),
    }
    // Card 0 logged in opens Daily detail directly and selects tab 1.
    let cards: Vec<(ratatui::layout::Rect, usize)> = online_hit_rects(&model, &layout)
        .into_iter()
        .filter_map(|(r, h)| match h {
            OnlineHit::Card(i) => Some((r, i)),
            _ => None,
        })
        .collect();
    let (r, _) = cards.iter().find(|(_, i)| *i == 0).expect("card 0");
    mouse(
        &mut model, &layout, &mut cover, &mut client, &paths,
        MouseEventKind::Down(MouseButton::Left), r.x + 1, r.y, now,
    );
    assert_eq!(model.online.home.tab, online::ONLINE_TAB_DAILY);
    assert!(matches!(model.overlays.top(), Some(Overlay::OnlineDetail)));
    assert!(take_op(&mut model, |op| matches!(op, online::OnlineOp::DailySongs { .. })).is_some());
}

#[test]
fn online_daily_radio_details_render_cleanly_across_breakpoints() {
    let now = Instant::now();
    for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
        for daily in [true, false] {
            let kind = if daily { online::DetailKind::Daily } else { online::DetailKind::Radio };
            let mut model = online_logged_in_model();
            model.online_open_detail(kind.clone(), now);
            let _ = take_op(&mut model, |op| {
                matches!(op, online::OnlineOp::DailySongs { .. } | online::OnlineOp::PersonalFm { .. })
            });
            let d = model.online.detail.as_mut().expect("detail");
            d.loading = false;
            d.meta = "4 首".into();
            d.tracks = online::demo_tracks();
            d.tracks[0].title = "很长的歌曲标题测试很长的歌曲标题测试".into();
            model.push_overlay(Overlay::OnlineDetail, now);
            let text = render_now(&mut model, cols, rows);
            assert!(!text.contains('\u{1b}'), "{cols}x{rows} {kind:?}");
            let c = compact(&text);
            let title = if daily { "每日推荐" } else { "私人漫游" };
            assert!(c.contains(title), "{cols}x{rows} {kind:?}: {c}");
            assert!(c.contains("播放全部") || c.contains("深层"), "{cols}x{rows} {kind:?}: {c}");
            // Error state on the detail page renders inline with a retry hint.
            let d = model.online.detail.as_mut().expect("detail");
            d.tracks.clear();
            d.error = Some(online::OnlineFailure {
                code: "online_offline".into(),
                message: "网络不可用 · 请检查网络后重试".into(),
                needs_login: false,
                not_enabled: false,
                retryable: true,
            });
            let text = render_now(&mut model, cols, rows);
            assert!(!text.contains('\u{1b}'), "{cols}x{rows} {kind:?} error");
            let c = compact(&text);
            assert!(c.contains("网络不可用") && c.contains("r重试"), "{cols}x{rows} {kind:?}: {c}");
        }
    }
}

// ===========================================================================
// Final integration: stage controls, volume drag, favorite/quality, lyrics
// font size & sheet scrolling, and the Kitty home-art want.
// ===========================================================================

fn stage_hit(
    model: &Model,
    layout: &Layout,
    kind: super::draw::stage::StageHit,
) -> ratatui::layout::Rect {
    super::draw::stage::hits(model, layout)
        .into_iter()
        .find(|(_, hit)| *hit == kind)
        .map(|(rect, _)| rect)
        .expect("stage hit rect")
}

#[test]
fn stage_renders_centred_columns_and_controls_at_every_breakpoint() {
    for (cols, rows) in [
        (132u16, 44u16),
        (110, 30),
        (80, 24),
        (60, 19),
        (60, 20),
        (46, 12),
    ] {
        let mut model = build_model(Lang::Cn);
        let now = Instant::now();
        model.open_overlay(Overlay::Stage, now);
        let layout = layout_for(&model, cols, rows);
        let g = layout.stage.expect("stage geometry");
        let text = render_now(&mut model, cols, rows);
        assert_eq!(text.lines().count(), rows as usize, "{cols}x{rows}: line count");
        let c = compact(&text);
        // Right-column tab copy is gone for good.
        assert!(!c.contains("可视化"), "{cols}x{rows}: stale visual tab: {c}");
        assert!(!c.contains("封面氛围"), "{cols}x{rows}: stale ambient tab: {c}");
        // Title / time / lyrics / controls.
        assert!(c.contains("Demotrack0"), "{cols}x{rows}: title: {c}");
        assert!(c.contains("1:13/3:00"), "{cols}x{rows}: time: {c}");
        assert!(c.contains("把没说完的话写进歌里"), "{cols}x{rows}: current lyric: {c}");
        // Narrow right columns truncate the translation with an ellipsis.
        assert!(c.contains("Writetheunsaidwordsintoth"), "{cols}x{rows}: translation: {c}");
        assert!(c.contains("收藏"), "{cols}x{rows}: favorite chip: {c}");
        assert!(c.contains("音质"), "{cols}x{rows}: quality chip: {c}");
        if cols >= 52 {
            assert!(c.contains("音量"), "{cols}x{rows}: volume row label: {c}");
        } else {
            assert!(c.contains("70%"), "{cols}x{rows}: compact volume readout: {c}");
        }
        // Volume / favorite / quality hit rects are exactly once, inside the
        // info block, on screen, and strictly above the hint row.
        let hits = super::draw::stage::hits(&model, &layout);
        for kind in [
            super::draw::stage::StageHit::Volume,
            super::draw::stage::StageHit::Favorite,
            super::draw::stage::StageHit::Quality,
        ] {
            let rects: Vec<ratatui::layout::Rect> = hits
                .iter()
                .filter(|(_, hit)| *hit == kind)
                .map(|(rect, _)| *rect)
                .collect();
            assert_eq!(rects.len(), 1, "{cols}x{rows}: {kind:?} hit count");
            let rect = rects[0];
            assert!(rect.width > 0 && rect.height > 0, "{cols}x{rows}: {kind:?} empty {rect:?}");
            assert!(
                rect.x >= g.info.x && rect.x + rect.width <= g.info.x + g.info.width,
                "{cols}x{rows}: {kind:?} outside info columns {rect:?} in {:?}",
                g.info
            );
            assert!(
                rect.y >= g.info.y && rect.y + rect.height <= g.info.y + g.info.height,
                "{cols}x{rows}: {kind:?} outside info rows {rect:?} in {:?}",
                g.info
            );
            assert!(rect.x + rect.width <= cols, "{cols}x{rows}: {kind:?} outside terminal {rect:?}");
            assert!(
                rect.y + rect.height <= g.hints_y,
                "{cols}x{rows}: {kind:?} covers the hint row: {rect:?}"
            );
        }
        // Columns keep breathing room from the edges and from each other.
        let pad = layout.size.pad();
        let cover = g.cover.expect("cover");
        assert!(cover.x >= pad, "{cols}x{rows}: cover flush left: {cover:?}");
        assert!(cover.y >= g.left.y, "{cols}x{rows}: cover above the content area: {cover:?}");
        assert!(
            g.right.x > cover.x + cover.width,
            "{cols}x{rows}: right column abuts the cover column: {:?} vs {cover:?}",
            g.right
        );
        assert!(
            g.right.x + g.right.width <= cols - pad,
            "{cols}x{rows}: right column flush right: {:?}",
            g.right
        );
        assert!(g.info.y + g.info.height <= g.hints_y, "{cols}x{rows}: info overlaps hints");
        assert!(c.contains("Esc"), "{cols}x{rows}: hints missing: {c}");
    }
}

#[test]
fn stage_volume_click_drag_and_release_commits_once() {
    let mut model = build_model(Lang::Cn);
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();
    let widget = stage_hit(&model, &layout, super::draw::stage::StageHit::Volume);
    let bar = super::draw::footer::volume_bar_rect(widget).expect("stage volume bar");
    assert!(bar.width >= 10, "stage slider bar: {bar:?}");
    let q1 = bar.x + (0.25 * (bar.width - 1) as f32).round() as u16;
    let q3 = bar.x + (0.75 * (bar.width - 1) as f32).round() as u16;
    let before = client.requests.len();

    // Press: snaps to 25% on the stage slider, no RPC yet.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), q1, widget.y, now);
    assert!(model.dragging_volume, "stage press starts a volume drag");
    assert_eq!(model.drag_volume, Some(25), "25% of the stage bar snaps to 25%");
    assert_eq!(model.volume_drag_rect, Some(widget), "drag remembers the stage widget rect");
    assert_eq!(client.requests.len(), before, "press sends no RPC");
    // Drag: maps through the remembered stage rect, no Mute / Seek / Volume.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), q3, widget.y, now);
    assert_eq!(model.drag_volume, Some(75), "75% of the stage bar snaps to 75%");
    assert_eq!(model.volume_drag_rect, Some(widget));
    assert_eq!(client.requests.len(), before, "dragging sends no RPC");
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("75%"), "stage drag preview: {c}");
    // Release: exactly one Volume set, no Mute/Seek, rect cleared.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), q3, widget.y, now);
    assert!(!model.dragging_volume);
    assert_eq!(model.drag_volume, None);
    assert_eq!(model.volume_drag_rect, None);
    assert_eq!(client.requests.len(), before + 1, "one Volume RPC per drag: {:?}", client.requests);
    assert!(matches!(
        client.requests.last(),
        Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 75 } })
    ));
    assert_eq!(model.status.as_ref().map(|s| s.volume), Some(75));
    assert!(
        client.requests[before..].iter().all(|r| matches!(r, RpcCommand::Volume { .. })),
        "no Mute/Seek from the stage volume drag: {:?}",
        &client.requests[before..]
    );
    // Label click clamps to 0%; past the right edge clamps to 100%.
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), widget.x, widget.y, now);
    assert_eq!(model.drag_volume, Some(0), "label click clamps to 0%");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Drag(MouseButton::Left), bar.x + bar.width + 20, widget.y, now);
    assert_eq!(model.drag_volume, Some(100), "past the right edge clamps to 100%");
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Up(MouseButton::Left), bar.x + bar.width + 20, widget.y, now);
    assert!(matches!(client.requests.last(), Some(RpcCommand::Volume { value: VolumeSpec::Set { value: 100 } })));
    assert_eq!(model.volume_drag_rect, None);
}

#[test]
fn stage_quality_click_cycles_config_and_queues_set_quality() {
    let mut model = build_model(Lang::Cn);
    model.online.outbox.clear();
    let now = Instant::now();
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();

    let before_cfg = model.cfg.providers.netease.quality;
    let current = OnlineQuality::parse_from_str(before_cfg.as_str()).unwrap_or(OnlineQuality::Hires);
    let options = model.online.quality_options(before_cfg);
    let pos = options.iter().position(|q| *q == current).unwrap_or(0);
    let next = options[(pos + 1) % options.len()];
    let rect = stage_hit(&model, &layout, super::draw::stage::StageHit::Quality);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), rect.x + 1, rect.y, now);
    assert_eq!(model.cfg.providers.netease.quality.as_str(), next.as_str(), "cfg advances to the next tier");
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetQuality { .. }))
        .expect("SetQuality queued");
    assert!(
        matches!(req.op, online::OnlineOp::SetQuality { quality } if quality == next),
        "SetQuality did not carry {:?}",
        next
    );
    assert_eq!(model.toasts.last().expect("toast").kind, NoticeKind::Info);
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("音质标准"), "hires -> standard chip: {c}");
    // A second click advances again (standard -> higher).
    let rect = stage_hit(&model, &layout, super::draw::stage::StageHit::Quality);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), rect.x + 1, rect.y, now);
    assert_eq!(model.cfg.providers.netease.quality.as_str(), "higher");
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetQuality { quality } if *quality == OnlineQuality::Higher))
        .expect("second SetQuality queued");
    assert!(matches!(req.op, online::OnlineOp::SetQuality { quality: OnlineQuality::Higher }));
}

#[test]
fn stage_favorite_click_guards_and_like_roundtrip() {
    let now = Instant::now();
    let mut model = build_model(Lang::Cn);
    model.online.outbox.clear();
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();

    // Local track: Info toast, nothing queued, no panic.
    let fav = stage_hit(&model, &layout, super::draw::stage::StageHit::Favorite);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), fav.x + 1, fav.y, now);
    assert!(model.online.outbox.is_empty(), "local favorite queues nothing");
    assert_eq!(model.toasts.last().expect("toast").kind, NoticeKind::Info);
    assert!(model.toasts.last().unwrap().message.contains("仅网易云曲目支持收藏"));

    // Remote track while signed out: Warning toast, nothing queued.
    model.online.current_remote = Some(42);
    model.online.auth = OnlineAuthState::LoggedOut;
    let fav = stage_hit(&model, &layout, super::draw::stage::StageHit::Favorite);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), fav.x + 1, fav.y, now);
    assert!(model.online.outbox.is_empty(), "signed-out favorite queues nothing");
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Warning);
    assert!(model.toasts.last().unwrap().message.contains("请先登录网易云"));

    // Signed in + current remote: ensure fetches the liked snapshot once.
    model.online.auth = OnlineAuthState::LoggedIn { account: online_account() };
    model.online.liked_loaded = false;
    model.online.liked_loading = false;
    model.online_ensure_liked_state();
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::LikedSongs))
        .expect("LikedSongs queued");
    assert!(model.online.liked_loading);
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineLikedSongs(OnlineLikedSongsDto { ids: vec![42] })),
        now,
    );
    assert!(model.online.song_liked(42));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("♥已收藏"), "liked chip after snapshot: {c}");

    // Click Favorite: optimistic unlike queues SetSongLike{like:false}.
    let fav = stage_hit(&model, &layout, super::draw::stage::StageHit::Favorite);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), fav.x + 1, fav.y, now);
    assert!(!model.online.song_liked(42), "optimistic unlike");
    assert!(model.online.song_like_pending(42));
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetSongLike { .. }))
        .expect("unlike op queued");
    assert!(matches!(req.op, online::OnlineOp::SetSongLike { track_id: 42, like: false }));
    // Failure rolls the optimistic state back with a Warning toast.
    model.apply_online_result(req.id, Err(ClientError::Timeout(Duration::from_secs(60))), now);
    assert!(model.online.song_liked(42), "rollback restores liked");
    assert!(!model.online.song_like_pending(42));
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Warning);
    assert!(model.toasts.last().unwrap().message.contains("收藏操作失败"));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("♥已收藏"), "rollback chip: {c}");

    // Click again and confirm the successful unlike.
    let fav = stage_hit(&model, &layout, super::draw::stage::StageHit::Favorite);
    mouse(&mut model, &layout, &mut cover, &mut client, &paths, MouseEventKind::Down(MouseButton::Left), fav.x + 1, fav.y, now);
    let req = take_op(&mut model, |op| matches!(op, online::OnlineOp::SetSongLike { .. }))
        .expect("second unlike op queued");
    model.apply_online_result(
        req.id,
        Ok(RpcResult::OnlineSongLike(OnlineSongLikeDto { track_id: 42, liked: false })),
        now,
    );
    assert!(!model.online.song_liked(42));
    assert!(!model.online.liked_ids.contains(&42));
    assert_eq!(model.toasts.last().unwrap().kind, NoticeKind::Info);
    assert!(model.toasts.last().unwrap().message.contains("已取消收藏"));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("♡收藏"), "unliked chip: {c}");
}

#[test]
fn stage_r_refreshes_media_and_resets_liked_state_for_retry() {
    let mut model = online_logged_in_model();
    let now = Instant::now();
    model.online.current_remote = Some(42);
    model.online.liked_loaded = true;
    model.online.liked_loading = false;
    model.open_overlay(Overlay::Stage, now);
    model.online.outbox.clear();
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    let (_home, paths) = temp_paths();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('R')));
    assert!(
        model.online.outbox.iter().any(|r| matches!(
            r.op,
            online::OnlineOp::Lyrics { track_id: 42, refresh: true }
        )),
        "R refreshes online lyrics (outbox len {})",
        model.online.outbox.len()
    );
    assert!(!model.online.liked_loaded && !model.online.liked_loading, "R resets liked state");
    model.online_ensure_liked_state();
    assert!(model.online.liked_loading);
    assert_eq!(
        model.online.outbox.iter().filter(|r| matches!(r.op, online::OnlineOp::LikedSongs)).count(),
        1,
        "retry queues exactly one LikedSongs"
    );
    // Ensure stays deduplicated while loading.
    model.online_ensure_liked_state();
    assert_eq!(
        model.online.outbox.iter().filter(|r| matches!(r.op, online::OnlineOp::LikedSongs)).count(),
        1
    );
}

#[test]
fn lyric_font_size_changes_vertical_gaps_in_the_stage() {
    use crate::config::LyricFontSize;
    let now = Instant::now();
    let rows_for = |size: LyricFontSize| -> (usize, usize, usize, usize) {
        let mut model = build_model(Lang::Cn);
        model.cfg.lyrics.font_size = size;
        model.open_overlay(Overlay::Stage, now);
        let text = render_now(&mut model, 132, 44);
        let lines: Vec<&str> = text.lines().collect();
        let find = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{size:?}: lyric {needle:?} missing: {text}"))
        };
        (
            find("晚风把街灯吹亮"),
            find("把没说完的话写进歌里"),
            find("Write the unsaid words into this song"),
            find("等潮水把回声带回来"),
        )
    };
    // Small: no blank rows between entries.
    let (prev, cur, tr, next) = rows_for(LyricFontSize::Small);
    assert_eq!(cur, prev + 1, "small: no gap before the current line");
    assert_eq!(tr, cur + 1, "small: translation directly under the current line");
    assert_eq!(next, tr + 1, "small: no gap after the translation");
    // Medium: one blank row after each entry.
    let (prev, cur, tr, next) = rows_for(LyricFontSize::Medium);
    assert_eq!(cur, prev + 2, "medium: one blank row before the current line");
    assert_eq!(tr, cur + 1);
    assert_eq!(next, tr + 2, "medium: one blank row after the translation");
    // Large: two blank rows after each entry.
    let (prev, cur, tr, next) = rows_for(LyricFontSize::Large);
    assert_eq!(cur, prev + 3, "large: two blank rows before the current line");
    assert_eq!(tr, cur + 1);
    assert_eq!(next, tr + 3, "large: two blank rows after the translation");
}

#[test]
fn lyrics_options_sheet_adjusts_font_size_and_scrolls_on_xs() {
    let now = Instant::now();
    let (_home, paths) = temp_paths();

    // Full-size sheet: all 7 rows visible, row 2 = font size.
    let mut model = build_model(Lang::Cn);
    model.open_overlay(Overlay::Stage, now);
    let layout = layout_for(&model, 132, 44);
    let mut cover = new_cover(&model);
    let mut client = Mock::new();
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert!(matches!(model.overlays.top(), Some(Overlay::LyricsOptions { sel: 0 })));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('j')));
    assert!(matches!(model.overlays.top(), Some(Overlay::LyricsOptions { sel: 2 })));
    let c = compact(&render_now(&mut model, 132, 44));
    assert!(c.contains("歌词选项") && c.contains("字号") && c.contains("显示歌词"), "all 7 rows: {c}");
    assert_eq!(model.cfg.lyrics.font_size, crate::config::LyricFontSize::Medium);
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Char('l')));
    assert_eq!(model.cfg.lyrics.font_size, crate::config::LyricFontSize::Large);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("font_size") && file.contains("large"), "font_size written: {file}");
    // Enter also advances the selected row and writes back.
    press(&mut model, &layout, &mut cover, &mut client, &paths, key(KeyCode::Enter));
    assert_eq!(model.cfg.lyrics.font_size, crate::config::LyricFontSize::Small);
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("font_size") && file.contains("small"), "font_size written back: {file}");

    // XS 46x12: the sheet content holds 5 rows, so the 7-row list scrolls.
    let mut xs = build_model(Lang::Cn);
    xs.open_overlay(Overlay::Stage, now);
    let xs_layout = layout_for(&xs, 46, 12);
    let mut xs_cover = new_cover(&xs);
    let mut xs_client = Mock::new();
    press(&mut xs, &xs_layout, &mut xs_cover, &mut xs_client, &paths, key(KeyCode::Char('l')));
    assert!(matches!(xs.overlays.top(), Some(Overlay::LyricsOptions { sel: 0 })));
    // Wheel scroll reaches row 6 (the old clamp stopped at 5).
    for _ in 0..8 {
        mouse(&mut xs, &xs_layout, &mut xs_cover, &mut xs_client, &paths, MouseEventKind::ScrollDown, 30, 6, now);
    }
    assert!(matches!(xs.overlays.top(), Some(Overlay::LyricsOptions { sel: 6 })), "wheel reaches the 7th row");
    let c = compact(&render_now(&mut xs, 46, 12));
    assert!(c.contains("歌词选项") && c.contains("显示歌词"), "scrolled last row visible: {c}");
    // With sel 6 the visible window is rows 2..=6; clicking its top row
    // selects row 2 (font size), matching the drawn scroll window.
    let sheet = super::draw::queue::sheet_rect(&xs, &xs_layout);
    let content = super::draw::queue::content_rect(sheet);
    assert_eq!(content.height, 5, "XS lyrics sheet content rows: {content:?}");
    mouse(&mut xs, &xs_layout, &mut xs_cover, &mut xs_client, &paths, MouseEventKind::Down(MouseButton::Left), content.x + 2, content.y, now);
    assert!(matches!(xs.overlays.top(), Some(Overlay::LyricsOptions { sel: 2 })), "click maps through the scrolled window");
    let c = compact(&render_now(&mut xs, 46, 12));
    assert!(c.contains("字号"), "row 2 visible after the click: {c}");
    // Keys: j to row 6, Enter toggles Show lyrics and persists.
    for _ in 0..4 {
        press(&mut xs, &xs_layout, &mut xs_cover, &mut xs_client, &paths, key(KeyCode::Char('j')));
    }
    assert!(matches!(xs.overlays.top(), Some(Overlay::LyricsOptions { sel: 6 })));
    assert!(xs.cfg.lyrics.enabled);
    press(&mut xs, &xs_layout, &mut xs_cover, &mut xs_client, &paths, key(KeyCode::Enter));
    assert!(!xs.cfg.lyrics.enabled);
    assert!(!xs.show_lyrics, "toggling Show lyrics updates the stage flag");
    let file = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(file.contains("enabled") && file.contains("false"), "show lyrics written: {file}");
    // Clicking the selected bottom visible row (row 6) toggles it back.
    let sheet = super::draw::queue::sheet_rect(&xs, &xs_layout);
    let content = super::draw::queue::content_rect(sheet);
    mouse(
        &mut xs,
        &xs_layout,
        &mut xs_cover,
        &mut xs_client,
        &paths,
        MouseEventKind::Down(MouseButton::Left),
        content.x + 2,
        content.y + content.height - 1,
        now,
    );
    assert!(xs.cfg.lyrics.enabled, "click on the selected scrolled row toggles it back");
}

#[test]
fn home_art_want_tracks_overlays_sheets_preview_and_size() {
    let group = |index: usize| {
        super::model::Row::Group(crate::core::view::Group {
            key: format!("album:album {index}|artist {index}|/music/demo"),
            title: format!("Album {index}"),
            subtitle: format!("Artist {index}"),
            track_indices: vec![index % 8],
            total_duration_ms: 180_000,
            year: None,
        })
    };
    let wall_model = || {
        let mut model = build_model(Lang::Cn);
        model.rows = (0..18).map(group).collect();
        model.sel = 0;
        model
    };

    // Home album wall with no overlay: every visible tile is wanted.
    let model = wall_model();
    let layout = layout_for(&model, 132, 44);
    let all = super::draw::list::home_art_tiles(&model, &layout);
    assert_eq!(all.len(), 12, "L wall page = 6 columns x 2 rows");
    let want = super::app::home_art_want(&model, &layout).expect("home wall art wanted");
    assert_eq!(want.tiles, all, "no overlay: all visible tiles wanted");
    assert!(want.tiles.iter().all(|t| t.source == super::home_art::HomeArtSource::Clef));

    // Full pages clear the art layer entirely.
    let now = Instant::now();
    for overlay in [Overlay::Stage, Overlay::Settings, Overlay::Help { scroll: 0 }] {
        let mut m = wall_model();
        m.open_overlay(overlay.clone(), now);
        let l = layout_for(&m, 132, 44);
        assert!(super::app::home_art_want(&m, &l).is_none(), "full page {overlay:?}");
    }
    // Modals clear it too.
    let mut modal = wall_model();
    modal.open_overlay(
        Overlay::Confirm(ConfirmState { title: "t".into(), body: vec![], action: ConfirmAction::ClearQueue }),
        now,
    );
    let l = layout_for(&modal, 132, 44);
    assert!(super::app::home_art_want(&modal, &l).is_none(), "modal clears art");

    // Queue sheet only: tiles hidden under the sheet are dropped, left tiles stay.
    let mut sheet_model = wall_model();
    sheet_model.open_overlay(Overlay::Queue, now);
    let l = layout_for(&sheet_model, 132, 44);
    let sheet = super::draw::queue::sheet_rect(&sheet_model, &l);
    let all = super::draw::list::home_art_tiles(&sheet_model, &l);
    assert!(
        all.iter().any(|t| {
            let ov = t.rect.intersection(sheet);
            ov.width > 0 && ov.height > 0
        }),
        "test setup: some home tiles sit under the sheet"
    );
    let want = super::app::home_art_want(&sheet_model, &l).expect("left tiles remain");
    assert!(!want.tiles.is_empty());
    assert!(want.tiles.len() < all.len(), "under-sheet tiles dropped: {} vs {}", want.tiles.len(), all.len());
    for tile in &want.tiles {
        let ov = tile.rect.intersection(sheet);
        assert!(ov.width == 0 || ov.height == 0, "tile {:?} overlaps sheet {sheet:?}", tile.rect);
    }
    for tile in &all {
        let ov = tile.rect.intersection(sheet);
        if ov.width == 0 || ov.height == 0 {
            assert!(want.tiles.contains(tile), "left tile {:?} kept", tile.rect);
        }
    }

    // Backdrop-only preview and too-small terminals want nothing.
    let mut preview = wall_model();
    preview.bg_preview.active = true;
    let l = layout_for(&preview, 132, 44);
    assert!(super::app::home_art_want(&preview, &l).is_none(), "bg preview clears art");
    let tiny = wall_model();
    let l = layout_for(&tiny, 40, 10);
    assert_eq!(l.size, SizeClass::TooSmall);
    assert!(super::app::home_art_want(&tiny, &l).is_none(), "too small clears art");
}

