//! Off-screen tests for the Midnight Broadcast TUI (design §10).
//!
//! Everything here runs without a terminal and without a daemon: the model is
//! built from synthetic snapshots, frames are rendered into a
//! \`TestBackend\`, and the graphics stream is captured into a byte sink.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Terminal;

use crate::config::{
    self, AnimationMode, BackgroundMode, Config, Density, IconSet, KittyZ, LayoutMode, Paths,
    StageTab,
};
use crate::core::view::BrowseView;
use crate::core::{CoverRef, PlaybackOrder, Repeat};
use crate::daemon::{
    ClientError, LibraryTrack, LibraryView, NoticeKind, PlaylistAction, PlaylistDetail,
    PlaylistEntry, PlaylistInfo, QueueAction, QueueSnapshot, RpcCommand, RpcResult, SeekSpec,
};
use crate::graphics::{KittyZState, Protocol, SyncOutcome};
use crate::i18n::Lang;
use crate::term::Caps;
use crate::theme::{self, ColorDepth, TokenId};

use super::actions::{self, RpcClient};
use super::app::Ui;
use super::background::{BackgroundEngine, BackgroundOutcome, BackgroundWant};
use super::cover::{CoverEngine, CoverState, CoverWant};
use super::draw;
use super::draw::overlays as overlay_draw;
use super::file_picker::{self, FilePicker, PickerHit, PickerInput, PickerMode, QuickLocation};
use super::draw::{
    footer as footer_draw, header as header_draw, list as list_draw, queue as queue_draw,
    stage as stage_draw,
};
use super::help;
use super::input::{candidates, KeyMap};
use super::layout::{HeightTier, Layout, LayoutOpts, WidthTier};
use super::model::{ConnState, DragHandle, Model, ModelInit, Row};
use super::overlay::{intersects, DrawerKind, MenuAction, Overlay, OverlayKind, OverlayStack};
use super::settings::{self, SettingsAction, SliderKind};
use super::palette::{self, PaletteItem, PaletteKind, PalettePayload};
use super::spectrum::Spectrum;
use super::strings::action_label;
use super::style::{Glyphs, IconTier, Palette};

// ---- helpers --------------------------------------------------------------

fn caps() -> Caps {
    let mut caps = Caps::default();
    caps.kitty = false;
    caps.iterm = false;
    caps.light = false;
    caps.cell_w = 8;
    caps.cell_h = 17;
    caps
}

fn build_model(lang: Lang, cfg: Config) -> Model {
    let resolved = theme::resolve(
        &cfg.theme,
        &cfg.theme_auto_dark,
        &cfg.theme_auto_light,
        false,
        None,
    );
    let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
    let glyphs = Glyphs::resolve(cfg.ui.icons, true);
    let keymap = KeyMap::from_config(&cfg);
    let spectrum_bands = cfg.graphics.spectrum_bands as usize;
    let mut model = Model::new(ModelInit {
        cfg,
        lang,
        session: "test".to_string(),
        palette,
        glyphs,
        keymap,
        theme_name: resolved.name,
        theme_source: resolved.source,
        theme_warnings: resolved.warnings,
        animations: false,
        spectrum_bands,
        themes: vec!["midnight".to_string(), "paper".to_string()],
        caps: caps(),
        background: resolved.background.clone(),
    });
    let now = Instant::now();
    model.conn = ConnState::Connected;
    model.set_library(super::demo_library(), now);
    model.apply_queue(super::demo_queue());
    model.apply_status(super::demo_status(), now);
    model.spectrum.push(&super::demo_bands(), now);
    model
}

fn layout_for(model: &Model, cols: u16, rows: u16) -> Layout {
    Layout::compute(
        cols,
        rows,
        &model.cfg,
        LayoutOpts {
            cover: model.show_cover,
            spectrum: model.show_spectrum,
            lyrics: model.show_lyrics,
            left_collapsed: model.left_collapsed,
            stage_collapsed: model.stage_collapsed,
            left_pref: model.left_pref,
            queue_expanded: model.queue_expanded,
            queue_pref_height: model.queue_pref_height,
            hide_queue: model.view_hides_queue(),
            settings: model.view == BrowseView::Settings,
        },
    )
}

fn idle_cover() -> CoverEngine {
    let cfg = Config::default();
    CoverEngine::new(Protocol::Off, 8, 17, &cfg.graphics, &caps())
}

fn render(model: &mut Model, cols: u16, rows: u16, cover: &CoverEngine) -> (Buffer, Layout) {
    let layout = layout_for(model, cols, rows);
    let backend = TestBackend::new(cols, rows);
    let mut terminal = Terminal::new(backend).expect("test backend");
    let now = Instant::now();
    let frame = terminal
        .draw(|frame| draw::draw(frame, model, &layout, cover, now))
        .expect("frame must render");
    // The frame buffer is what the UI paints; the backend buffer would be
    // missing every cell ratatui's diff skips after a wide grapheme.
    (frame.buffer.clone(), layout)
}

fn text_of(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut out = String::new();
    for y in area.y..area.y + area.height {
        let mut x = area.x;
        while x < area.x + area.width {
            let symbol = buffer[(x, y)].symbol();
            out.push_str(symbol);
            // Skip the cells a wide grapheme covers: ratatui resets them.
            x += super::text::width(symbol).max(1) as u16;
        }
        out.push('\n');
    }
    out
}

fn write_cover_png() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("cover.png");
    image::RgbImage::from_pixel(16, 16, image::Rgb([200, 40, 90]))
        .save(&path)
        .expect("png must be written");
    (dir, path)
}

/// Graphics configuration that always reserves a cover rectangle.
fn cover_cfg() -> Config {
    let mut cfg = Config::default();
    cfg.graphics.cover = true;
    cfg.graphics.cover_min_width = 8;
    cfg.graphics.cover_min_height = 4;
    cfg.graphics.cover_max_cols = 32;
    cfg
}

fn kitty_engine(cfg: &Config, z: KittyZ) -> CoverEngine {
    let mut graphics = cfg.graphics.clone();
    graphics.kitty_z = z;
    let mut caps = caps();
    caps.kitty = true;
    CoverEngine::new(Protocol::Kitty, caps.cell_w, caps.cell_h, &graphics, &caps)
}

/// Drive the engine until the worker delivered artwork (or give up).
fn wait_ready(cover: &mut CoverEngine, want: &CoverWant, sink: &mut Vec<u8>) -> bool {
    for _ in 0..400 {
        cover.sync(sink, want, Instant::now()).expect("sync");
        if matches!(cover.state(), CoverState::Ready) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

// ---- layout ---------------------------------------------------------------

#[test]
fn layout_matches_the_documented_breakpoints() {
    let model = build_model(Lang::Cn, Config::default());
    let cases: [(u16, u16, WidthTier, HeightTier, u8, bool, bool); 8] = [
        (132, 44, WidthTier::W1, HeightTier::H1, 2, false, false),
        (110, 30, WidthTier::W2, HeightTier::H2, 2, false, false),
        (80, 24, WidthTier::W4, HeightTier::H3, 2, false, false),
        (60, 24, WidthTier::W5, HeightTier::H3, 2, false, false),
        (46, 12, WidthTier::W6, HeightTier::H4, 2, false, false),
        (60, 50, WidthTier::W5, HeightTier::H1, 2, false, false),
        (200, 14, WidthTier::W1, HeightTier::H4, 2, false, false),
        (40, 10, WidthTier::W7, HeightTier::H5, 0, true, false),
    ];
    for (cols, rows, width_tier, height_tier, columns, too_small, tiny) in cases {
        let layout = layout_for(&model, cols, rows);
        assert_eq!(layout.width_tier, width_tier, "{cols}x{rows} width tier");
        assert_eq!(layout.height_tier, height_tier, "{cols}x{rows} height tier");
        assert_eq!(layout.columns, columns, "{cols}x{rows} columns");
        assert_eq!(layout.too_small, too_small, "{cols}x{rows} too_small");
        assert_eq!(layout.tiny, tiny, "{cols}x{rows} tiny");
        if !too_small {
            assert!(layout.left.is_some(), "{cols}x{rows} left pane");
            assert!(layout.stage.is_some(), "{cols}x{rows} stage pane");
            assert!(layout.left_divider.is_some(), "{cols}x{rows} divider");
            assert!(layout.list.is_some(), "{cols}x{rows} list");
            assert!(layout.queue_bar.is_some(), "{cols}x{rows} collapsed queue bar");
            assert!(layout.queue.is_none());
            assert!(!layout.stage_tabs && !layout.queue_rail && !layout.drawer);
            // Panes never overlap: divider sits exactly between left and stage.
            let left = layout.left.unwrap();
            let stage = layout.stage.unwrap();
            let divider = layout.left_divider.unwrap();
            assert_eq!(left.x + left.width, divider.x);
            assert_eq!(divider.x + divider.width, stage.x);
            assert_eq!(stage.x + stage.width, layout.body.x + layout.body.width);
        }
    }
}

#[test]
fn left_pane_list_and_queue_geometry_follow_state() {
    let mut model = build_model(Lang::Cn, Config::default());
    let layout = layout_for(&model, 132, 44);
    let left = layout.left.unwrap();
    let list = layout.list.unwrap();
    let bar = layout.queue_bar.unwrap();
    assert_eq!(left.x, list.x);
    assert_eq!(left.width, list.width);
    assert_eq!(bar.y + bar.height, left.y + left.height, "bar hugs the bottom");
    assert_eq!(bar.width, left.width, "bar spans the full left width");
    assert_eq!(list.y + list.height, bar.y);

    // Expanded queue: divider row above the panel, opts split the left pane.
    model.queue_expanded = true;
    let layout = layout_for(&model, 132, 44);
    let queue = layout.queue.expect("expanded queue panel");
    let divider = layout.queue_divider.expect("queue divider");
    let list = layout.list.unwrap();
    assert_eq!(list.y + list.height, divider.y);
    assert_eq!(divider.y + divider.height, queue.y);
    assert_eq!(queue.y + queue.height, left.y + left.height);
    assert!(queue.height >= ymp_min_queue_rows());
    assert!(list.height >= 3);
    assert!(layout.queue_bar.is_none());

    // Settings and Folders hide the queue panel and the collapsed bar.
    for view in [BrowseView::Settings, BrowseView::Folders] {
        model.set_view(view);
        model.queue_expanded = true;
        let layout = layout_for(&model, 132, 44);
        assert!(layout.queue.is_none(), "{view:?} hides expanded queue");
        assert!(layout.queue_bar.is_none(), "{view:?} hides the queue bar");
        assert!(layout.queue_divider.is_none());
        assert!(!layout.queue_available);
        assert_eq!(layout.list.unwrap().height, layout.left.unwrap().height);
    }
    // Switching back to All restores the expanded state.
    model.set_view(BrowseView::All);
    let layout = layout_for(&model, 132, 44);
    assert!(layout.queue.is_some(), "queue state is preserved across views");
}

fn ymp_min_queue_rows() -> u16 {
    super::layout::QUEUE_MIN_ROWS
}

#[test]
fn stage_group_is_centered_and_reflows_when_panels_toggle() {
    let mut model = build_model(Lang::Cn, Config::default());
    // 132x44 with both panes: cover + lyrics form one horizontally centred group.
    let layout = layout_for(&model, 132, 44);
    let stage = layout.stage.expect("stage");
    let cover = layout.cover.expect("cover at 132x44");
    let lyrics = layout.lyrics.expect("lyrics column at 132x44");
    assert!(layout.info.is_some());
    assert!(layout.spectrum.is_some());
    assert!(cover.x + cover.width <= lyrics.x, "cover column left of lyrics");
    assert!(inside(stage, lyrics.x, lyrics.y), "lyrics top-left inside stage");
    assert!(
        inside(stage, lyrics.x + lyrics.width - 1, lyrics.y + lyrics.height - 1),
        "lyrics bottom-right inside stage"
    );
    assert!(inside(stage, cover.x, cover.y));
    assert!(inside(stage, cover.x + cover.width - 1, cover.y + cover.height - 1));
    let left_margin = (cover.x - stage.x) as i32;
    let right_margin = (stage.x + stage.width - (lyrics.x + lyrics.width)) as i32;
    assert!(
        (left_margin - right_margin).abs() <= 1,
        "group must be centred: left={left_margin} right={right_margin}"
    );
    // Cover is vertically centred: top margin == bottom margin (±1) around the
    // cover column block (cover + gap + info + gap + spectrum).
    let spectrum = layout.spectrum.unwrap();
    let block_top = cover.y;
    let block_bottom = spectrum.y + spectrum.height;
    let top = (block_top - stage.y) as i32;
    let bottom = (stage.y + stage.height - block_bottom) as i32;
    assert!((top - bottom).abs() <= 2, "vertical centring: top={top} bottom={bottom}");

    // No lyrics: cover column alone is centred horizontally in the stage.
    model.show_lyrics = false;
    let layout = layout_for(&model, 132, 44);
    let stage = layout.stage.unwrap();
    let cover = layout.cover.unwrap();
    assert!(layout.lyrics.is_none());
    let left_margin = (cover.x - stage.x) as i32;
    let right_margin = (stage.x + stage.width - (cover.x + cover.width)) as i32;
    // cover column is at most the info/spectrum column width; centre within ±1.
    let info = layout.info.unwrap();
    let col_left = info.x.min(cover.x);
    let col_right = (info.x + info.width).max(cover.x + cover.width);
    let l = (col_left - stage.x) as i32;
    let r = (stage.x + stage.width - col_right) as i32;
    assert!((l - r).abs() <= 1, "solo cover column centred: l={l} r={r} cover={cover:?}");
    let _ = (left_margin, right_margin);

    // Collapsing the left pane gives the stage the whole remaining width and
    // the group re-centres (and may grow) instead of staying squeezed.
    model.show_lyrics = true;
    model.left_collapsed = true;
    let layout = layout_for(&model, 132, 44);
    let stage = layout.stage.unwrap();
    assert!(layout.left.is_none());
    assert_eq!(stage.x, 1);
    assert_eq!(stage.width, 131);
    let cover2 = layout.cover.unwrap();
    let lyrics2 = layout.lyrics.unwrap();
    let l = (cover2.x - stage.x) as i32;
    let r = (stage.x + stage.width - (lyrics2.x + lyrics2.width)) as i32;
    assert!((l - r).abs() <= 1, "re-centred after left collapse: l={l} r={r}");
    assert!(lyrics2.width > lyrics.width, "lyrics uses the extra width");
    assert!(cover2.width >= cover.width, "cover can grow up to its cap");

    // Turning cover + spectrum off re-centres the remaining info + lyrics.
    model.show_cover = false;
    model.show_spectrum = false;
    let layout = layout_for(&model, 132, 44);
    assert!(layout.cover.is_none());
    assert!(layout.spectrum.is_none());
    let info = layout.info.unwrap();
    let lyrics = layout.lyrics.unwrap();
    let stage = layout.stage.unwrap();
    let l = (info.x - stage.x) as i32;
    let r = (stage.x + stage.width - (lyrics.x + lyrics.width)) as i32;
    assert!((l - r).abs() <= 1, "info+lyrics centred: l={l} r={r}");

    // With everything visual off the info column stays centred.
    model.show_lyrics = false;
    let layout = layout_for(&model, 132, 44);
    let info = layout.info.unwrap();
    let stage = layout.stage.unwrap();
    let l = (info.x - stage.x) as i32;
    let r = (stage.x + stage.width - (info.x + info.width)) as i32;
    assert!((l - r).abs() <= 1, "info alone centred: l={l} r={r}");
}

#[test]
fn collapsed_panes_leave_edge_handles_and_restore_widths() {
    let mut model = build_model(Lang::Cn, Config::default());
    let wide = layout_for(&model, 132, 44);
    let left_w = wide.left.unwrap().width;
    let stage_w = wide.stage.unwrap().width;

    model.left_collapsed = true;
    let collapsed = layout_for(&model, 132, 44);
    assert!(collapsed.left.is_none());
    assert!(collapsed.stage.is_some());
    let handle = collapsed.left_divider.expect("left edge handle");
    assert_eq!((handle.x, handle.width), (0, 1));
    assert_eq!(collapsed.stage.unwrap().x, 1);
    assert_eq!(collapsed.columns, 1);
    model.left_collapsed = false;

    model.stage_collapsed = true;
    let collapsed = layout_for(&model, 132, 44);
    assert!(collapsed.stage.is_none());
    let left = collapsed.left.expect("left keeps the body");
    let handle = collapsed.left_divider.expect("right edge handle");
    assert_eq!(handle.x + handle.width, 132);
    assert_eq!(left.width, 131);
    assert_eq!(collapsed.columns, 1);
    model.stage_collapsed = false;

    // A pref width is clamped to the legal range (min pane sizes).
    model.left_pref = Some(5);
    let small = layout_for(&model, 132, 44);
    assert_eq!(small.left.unwrap().width, super::layout::LEFT_MIN_COLS);
    model.left_pref = Some(120);
    let huge = layout_for(&model, 132, 44);
    assert_eq!(
        huge.left.unwrap().width,
        132 - 1 - super::layout::STAGE_MIN_COLS
    );
    assert!(huge.stage.unwrap().width >= super::layout::STAGE_MIN_COLS);
    let _ = (left_w, stage_w);
}

#[test]
fn every_documented_size_renders_in_both_languages() {
    let cover = idle_cover();
    for lang in [Lang::Cn, Lang::En] {
        for (cols, rows) in [
            (132u16, 44u16),
            (110, 30),
            (80, 24),
            (60, 24),
            (46, 12),
            (60, 50),
            (200, 14),
            (40, 10),
        ] {
            let mut model = build_model(lang, Config::default());
            let (buffer, layout) = render(&mut model, cols, rows, &cover);
            assert_eq!(buffer.area.width, cols);
            assert_eq!(buffer.area.height, rows);
            let text = text_of(&buffer);
            assert!(
                text.chars().any(|c| !c.is_whitespace()),
                "{cols}x{rows} must draw something"
            );
            if layout.too_small {
                let expected = match lang {
                    Lang::Cn => "终端太小",
                    Lang::En => "terminal too small",
                };
                assert!(
                    text.contains(expected),
                    "{cols}x{rows} must show the too-small page ({expected})"
                );
            } else {
                assert!(layout.header.height > 0, "{cols}x{rows} header");
                assert!(layout.footer.height > 0, "{cols}x{rows} footer");
                assert!(layout.list.is_some(), "{cols}x{rows} list");
            }
        }
    }
}

#[test]
fn tiny_terminals_print_a_single_line() {
    let cover = idle_cover();
    let mut model = build_model(Lang::En, Config::default());
    let (buffer, layout) = render(&mut model, 18, 4, &cover);
    assert!(layout.tiny);
    let text = text_of(&buffer);
    let first = text.lines().next().unwrap_or_default();
    assert!(first.starts_with("ymp:"), "{text}");
    assert!(
        text.lines().skip(1).all(|line| line.trim().is_empty()),
        "only the first row may carry text: {text}"
    );
}

#[test]
fn welcome_page_appears_for_an_empty_library() {
    let cover = idle_cover();
    for (lang, expected) in [
        (Lang::Cn, "午夜电台"),
        (Lang::En, "midnight broadcast"),
    ] {
        let cfg = Config::default();
        let resolved = theme::resolve(
            &cfg.theme,
            &cfg.theme_auto_dark,
            &cfg.theme_auto_light,
            false,
            None,
        );
        let mut model = Model::new(ModelInit {
            cfg,
            lang,
            session: "test".to_string(),
            palette: Palette::new(resolved.tokens, ColorDepth::Truecolor, false),
            glyphs: Glyphs::resolve(IconSet::Auto, true),
            keymap: KeyMap::from_config(&Config::default()),
            theme_name: resolved.name,
            theme_source: resolved.source,
            theme_warnings: resolved.warnings,
            animations: false,
            spectrum_bands: 16,
            themes: Vec::new(),
            caps: caps(),
            background: resolved.background.clone(),
        });
        model.conn = ConnState::Connected;
        let (buffer, _) = render(&mut model, 132, 44, &cover);
        let text = text_of(&buffer);
        assert!(text.contains(expected), "welcome page must mention {expected}");
        assert!(text.contains("ymp"));
    }
}

// ---- cover and graphics ---------------------------------------------------

#[test]
fn cover_rectangle_cells_are_reset_and_empty() {
    let cfg = cover_cfg();
    let mut model = build_model(Lang::Cn, cfg.clone());
    let (_dir, path) = write_cover_png();
    let mut cover = kitty_engine(&cfg, KittyZ::On);
    let layout = layout_for(&model, 132, 44);
    let rect = layout.cover.expect("132x44 must reserve a cover rectangle");
    let want = CoverWant {
        source: Some(CoverRef::Loose { path }),
        rect: Some(rect),
        hidden: false,
    };
    let mut sink: Vec<u8> = Vec::new();
    assert!(wait_ready(&mut cover, &want, &mut sink), "worker must deliver art");
    assert!(!sink.is_empty(), "placing the cover writes graphics commands");

    let (buffer, layout) = render(&mut model, 132, 44, &cover);
    let rect = layout.cover.expect("cover rectangle");
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let cell = &buffer[(x, y)];
            assert_eq!(
                cell.bg,
                Color::Reset,
                "cover cell ({x},{y}) must not paint a background (H1)"
            );
            assert!(
                cell.symbol().trim().is_empty(),
                "cover cell ({x},{y}) must not contain a glyph (H1): {:?}",
                cell.symbol()
            );
        }
    }
}

#[test]
fn kitty_z_on_writes_nothing_while_an_overlay_opens_and_closes() {
    let cfg = cover_cfg();
    let mut model = build_model(Lang::Cn, cfg.clone());
    let (_dir, path) = write_cover_png();
    let mut cover = kitty_engine(&cfg, KittyZ::On);
    assert!(cover.z_enabled(), "kitty_z = on must enable z");
    assert!(!cover.needs_overlay_hiding(), "plan A needs no hiding");

    let layout = layout_for(&model, 132, 44);
    let rect = layout.cover.expect("cover rectangle");
    let want = CoverWant {
        source: Some(CoverRef::Loose { path }),
        rect: Some(rect),
        hidden: false,
    };
    let mut sink: Vec<u8> = Vec::new();
    assert!(wait_ready(&mut cover, &want, &mut sink));

    let now = Instant::now();
    model.open_overlay(Overlay::Help { scroll: 0 }, now);
    let layout = layout_for(&model, 132, 44);
    assert!(overlay_draw::hides_cover(&model, &layout, now));
    let hidden_want = CoverWant {
        source: want.source.clone(),
        rect: Some(rect),
        hidden: false,
    };
    let before = sink.len();
    let sync = cover.sync(&mut sink, &hidden_want, now).expect("sync");
    assert_eq!(sync.bytes, 0, "z-on overlay open must not talk to the terminal");
    assert_eq!(sync.outcome, SyncOutcome::Unchanged);

    model.close_overlay(now);
    let after = sink.len();
    let sync = cover.sync(&mut sink, &hidden_want, now).expect("sync");
    assert_eq!(sync.bytes, 0, "z-on overlay close must not talk to the terminal");
    assert_eq!(sink.len(), after);
    assert_eq!(before, after);
}

#[test]
fn kitty_z_off_hides_the_cover_under_an_overlay_and_restores_it() {
    let cfg = cover_cfg();
    let (_dir, path) = write_cover_png();
    let mut cover = kitty_engine(&cfg, KittyZ::Off);
    assert!(!cover.z_enabled());
    assert!(cover.needs_overlay_hiding(), "plan B must hide intersecting art");

    let mut model = build_model(Lang::Cn, cfg.clone());
    let layout = layout_for(&model, 132, 44);
    let rect = layout.cover.expect("cover rectangle");
    let source = Some(CoverRef::Loose { path });
    let shown = CoverWant {
        source: source.clone(),
        rect: Some(rect),
        hidden: false,
    };
    let mut sink: Vec<u8> = Vec::new();
    assert!(wait_ready(&mut cover, &shown, &mut sink));
    let placed = sink.len();
    assert!(placed > 0);

    let now = Instant::now();
    model.open_overlay(Overlay::Help { scroll: 0 }, now);
    let layout = layout_for(&model, 132, 44);
    assert!(overlay_draw::hides_cover(&model, &layout, now));
    let hidden = CoverWant {
        source: source.clone(),
        rect: Some(rect),
        hidden: true,
    };
    let sync = cover.sync(&mut sink, &hidden, now).expect("sync");
    assert!(sync.bytes > 0, "plan B must delete the placement");
    assert_eq!(sync.outcome, SyncOutcome::Cleared);
    assert!(matches!(cover.state(), CoverState::Hidden));

    model.close_overlay(now);
    let before_restore = sink.len();
    assert!(
        wait_ready(&mut cover, &shown, &mut sink),
        "the cover must come back after the overlay closes"
    );
    assert!(
        sink.len() > before_restore,
        "restoring the cover re-uploads it once"
    );
}

#[test]
fn graphics_stream_never_contains_a_global_delete() {
    let cfg = cover_cfg();
    let (_dir, path) = write_cover_png();
    let mut cover = kitty_engine(&cfg, KittyZ::Off);
    let model = build_model(Lang::Cn, cfg.clone());
    let layout = layout_for(&model, 132, 44);
    let rect = layout.cover.expect("cover rectangle");
    let source = Some(CoverRef::Loose { path });
    let shown = CoverWant {
        source: source.clone(),
        rect: Some(rect),
        hidden: false,
    };
    let hidden = CoverWant {
        source,
        rect: Some(rect),
        hidden: true,
    };
    let mut sink: Vec<u8> = Vec::new();
    assert!(wait_ready(&mut cover, &shown, &mut sink));
    cover.sync(&mut sink, &hidden, Instant::now()).expect("sync");
    assert!(wait_ready(&mut cover, &shown, &mut sink));
    cover.clear_own(&mut sink).expect("clear own");

    let all = sink.clone();
    assert!(!all.is_empty());
    assert!(
        !all.windows(3).any(|window| window == b"d=A"),
        "a global image delete (d=A) must never be sent"
    );
}

#[test]
fn cover_engine_syncs_none_when_no_rectangle_is_reserved() {
    let cfg = Config::default();
    let mut cover = CoverEngine::new(Protocol::Kitty, 8, 17, &cfg.graphics, &caps());
    let want = CoverWant {
        source: None,
        rect: None,
        hidden: false,
    };
    let mut sink: Vec<u8> = Vec::new();
    let sync = cover.sync(&mut sink, &want, Instant::now()).expect("sync");
    assert_eq!(sync.bytes, 0);
    assert!(matches!(cover.state(), CoverState::Hidden));
}

// ---- input ----------------------------------------------------------------

#[test]
fn key_candidates_cover_shift_ctrl_and_backtab() {
    let plain = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    assert_eq!(candidates(&plain), vec!["q".to_string()]);

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(candidates(&ctrl_c), vec!["ctrl+c".to_string(), "c".to_string()]);

    let backtab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
    assert_eq!(
        candidates(&backtab),
        vec!["shift+tab".to_string(), "tab".to_string()]
    );
    let upper = KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT);
    assert_eq!(
        candidates(&upper),
        vec!["shift+Q".to_string(), "Q".to_string(), "q".to_string()]
    );
}

#[test]
fn keymap_resolves_defaults_and_honours_unbinding() {
    let cfg = Config::default();
    let map = KeyMap::from_config(&cfg);
    assert_eq!(map.action_for("q"), Some("detach"));
    assert_eq!(map.action_for("ctrl+c"), Some("detach"));
    assert_eq!(map.action_for("ctrl+q"), Some("quit"));
    assert_eq!(map.action_for("esc"), Some("back"));
    assert_eq!(map.keys_for("detach").len(), 2);
    assert_eq!(map.keys_for("detach")[0], "q");
    assert_eq!(map.display_keys("detach"), "q / ctrl+c");
    let event = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    assert_eq!(map.resolve(&event).as_deref(), Some("detach"));

    let mut unbound = Config::default();
    unbound.keys.insert("detach".to_string(), Vec::new());
    let map = KeyMap::from_config(&unbound);
    assert!(map.keys_for("detach").is_empty());
    assert_eq!(map.display_keys("detach"), "\u{2014}");
    assert_eq!(map.action_for("q"), None);
}

#[test]
fn every_action_has_a_label_in_both_languages() {
    assert_eq!(config::KEY_ACTIONS.len(), config::DEFAULT_KEYS.len());
    for action in config::KEY_ACTIONS {
        for lang in [Lang::Cn, Lang::En] {
            let label = action_label(lang, action)
                .unwrap_or_else(|| panic!("missing label for {action}"));
            assert!(!label.trim().is_empty(), "empty label for {action}");
        }
    }
}

#[test]
fn help_lists_every_action_with_dynamic_keys_and_the_path_block() {
    let mut model = build_model(Lang::Cn, Config::default());
    let groups = help::build(&model);
    let total: usize = groups.iter().map(|group| group.entries.len()).sum();
    assert_eq!(total, config::KEY_ACTIONS.len());
    assert!(overlay_draw::help_line_count(&model) > config::KEY_ACTIONS.len());

    let detach = groups
        .iter()
        .flat_map(|group| group.entries.iter())
        .find(|entry| entry.action == "detach")
        .expect("detach entry");
    assert!(detach.bound);
    assert_eq!(detach.keys, "q / ctrl+c", "help must show the bound keys");
    assert!(help::path_block(Lang::Cn)
        .iter()
        .any(|(_, value)| *value == "~/.config/ym/ymp/config.toml"));

    // The path block closes the overlay: scrolling to the end must show it.
    let now = Instant::now();
    model.open_overlay(Overlay::Help { scroll: 10_000 }, now);
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let text = text_of(&buffer);
    assert!(text.contains("~/.config/ym/ymp/config.toml"), "{text}");
    assert!(text.contains("按键帮助"), "the panel title stays visible");

    let mut unbound = Config::default();
    unbound.keys.insert("detach".to_string(), Vec::new());
    let model = build_model(Lang::En, unbound);
    let groups = help::build(&model);
    let detach = groups
        .iter()
        .flat_map(|group| group.entries.iter())
        .find(|entry| entry.action == "detach")
        .expect("detach entry");
    assert!(!detach.bound);
    assert_eq!(
        detach.keys, "\u{2014}",
        "an unbound action must show an em dash"
    );
}

// ---- overlays -------------------------------------------------------------

fn sample_overlays() -> Vec<Overlay> {
    vec![
        Overlay::Help { scroll: 0 },
        Overlay::Guide,
        Overlay::PlaylistSave {
            name: "mix".to_string(),
            from_library: false,
            error: None,
            exists: false,
        },
        Overlay::OpenDir {
            input: String::new(),
            error: None,            candidates: Vec::new(),
            sel: 0,
            scroll: 0,
        },
        Overlay::Palette {
            query: String::new(),
            sel: 0,
            category: 0,
            scroll: 0,
        },
        Overlay::Error {
            title: "ERROR".to_string(),
            message: "boom".to_string(),
        },
        Overlay::SessionEnded {
            reason: None,
            message: "gone".to_string(),
        },
        Overlay::PlaylistOpen {
            playlists: Vec::new(),
            sel: 0,
            detail: None,
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        },
        Overlay::Drawer {
            what: DrawerKind::Queue,
        },
    ]
}

#[test]
fn overlay_classification_matches_the_design() {
    for overlay in sample_overlays() {
        match &overlay {
            Overlay::Palette { .. } => {
                assert_eq!(overlay.kind(), OverlayKind::Palette);
                assert!(overlay.takes_text());
                assert!(overlay.wants_scrim());
            }
            Overlay::PlaylistSave { .. } | Overlay::OpenDir { .. } => {
                assert_eq!(overlay.kind(), OverlayKind::Modal);
                assert!(overlay.takes_text(), "text input owns every character key");
            }
            Overlay::PlaylistOpen { .. } => {
                assert_eq!(overlay.kind(), OverlayKind::Popover);
                assert!(!overlay.wants_scrim());
                assert!(!overlay.takes_text());
            }
            Overlay::Drawer { .. } => {
                assert_eq!(overlay.kind(), OverlayKind::Drawer);
                assert!(overlay.wants_scrim());
                assert!(!overlay.takes_text());
            }
            Overlay::Error { .. } | Overlay::SessionEnded { .. } => {
                assert!(overlay.is_priority());
                assert!(overlay.wants_scrim());
            }
            _ => {
                assert_eq!(overlay.kind(), OverlayKind::Modal);
                assert!(!overlay.takes_text());
            }
        }
    }
}

#[test]
fn overlay_stack_replacement_rules() {
    let mut stack = OverlayStack::new();
    stack.push(Overlay::Help { scroll: 0 });
    stack.push(Overlay::Guide);
    assert_eq!(stack.len(), 1, "a new modal replaces the old modal");
    stack.push(Overlay::PlaylistOpen {
        playlists: Vec::new(),
        sel: 0,
        detail: None,
        confirm_delete: false,
        detail_scroll: 0,
        list_scroll: 0,
    });
    assert_eq!(stack.len(), 2);
    stack.push(Overlay::Error {
        title: "t".to_string(),
        message: "m".to_string(),
    });
    assert_eq!(stack.len(), 1, "an error modal clears everything below it");
    assert!(stack.has_modal());
    assert!(!stack.has_text_input());
    stack.push(Overlay::Palette {
        query: String::new(),
        sel: 0,
        category: 0,
        scroll: 0,
    });
    assert!(stack.has_text_input());
    assert!(stack.pop().is_some());
    assert!(!stack.has_text_input());
}

#[test]fn overlay_rectangles_never_leave_the_body() {
    let model = build_model(Lang::Cn, Config::default());
    for (cols, rows) in [        (132u16, 44u16),        (110, 30),        (80, 24),
        (60, 24),
        (46, 12),
        (60, 50),
        (200, 14),
    ] {
        let layout = layout_for(&model, cols, rows);
        let area = layout.overlay_area();
        assert!(area.width > 0 && area.height > 0, "{cols}x{rows}");
        for overlay in sample_overlays() {
            let rect = overlay_draw::rect_for(&overlay, area);
            assert!(rect.x >= area.x, "{cols}x{rows}");
            assert!(rect.y >= area.y, "{cols}x{rows}");
            assert!(rect.x + rect.width <= area.x + area.width, "{cols}x{rows}");
            assert!(rect.y + rect.height <= area.y + area.height, "{cols}x{rows}");
            assert!(
                !intersects(rect, layout.header),
                "{cols}x{rows}: a modal must not cover the header"
            );
            assert!(
                !intersects(rect, layout.footer),
                "{cols}x{rows}: a modal must not cover the footer"
            );
        }
    }
}

#[test]
fn modal_panel_is_opaque_and_backdrop_stays_visible() {
    let mut model = build_model(Lang::Cn, Config::default());
    let now = Instant::now();
    model.open_overlay(
        Overlay::PlaylistSave {
            name: "mix".to_string(),
            from_library: false,
            error: None,
            exists: false,
        },
        now,
    );
    let (buffer, layout) = render(&mut model, 132, 44, &idle_cover());
    let top = model.overlays.top().cloned().expect("overlay");
    let rect = overlay_draw::rect_for(&top, layout.overlay_area());
    let midnight = theme::builtin("midnight").unwrap();
    let elevated = midnight
        .ratatui(TokenId::BgElevated, ColorDepth::Truecolor)
        .unwrap();
    let accent = midnight
        .ratatui(TokenId::AccentPrimary, ColorDepth::Truecolor)
        .unwrap();
    let scrim = midnight
        .ratatui(TokenId::BgScrim, ColorDepth::Truecolor)
        .unwrap();
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let bg = buffer[(x, y)].bg;
            assert!(
                bg == elevated || bg == accent,
                "panel cell ({x},{y}) must be opaque (bg.elevated or a title tag), got {bg:?}"
            );
        }
    }
    // The old full-body black scrim is gone: outside the panel the list and
    // stage stay visible (dimmed, not replaced by bg.scrim).
    let body = layout.body;
    let mut visible_glyphs = 0usize;
    for y in body.y..body.y + body.height {
        for x in body.x..body.x + body.width {
            let inside_panel =
                x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
            if inside_panel {
                continue;
            }
            assert_ne!(buffer[(x, y)].bg, scrim, "no opaque scrim at ({x},{y})");
            if !buffer[(x, y)].symbol().trim().is_empty() {
                visible_glyphs += 1;
            }
        }
    }
    assert!(
        visible_glyphs > 0,
        "underlying list/stage UI must remain visible around the panel"
    );
    let text = text_of(&buffer);
    assert!(text.contains("mix"), "the modal content must be visible");
    assert!(rect.y >= layout.header.y + layout.header.height);
    assert!(rect.y + rect.height <= layout.footer.y);
}

#[test]
fn guide_overlay_shows_the_install_commands() {
    let mut model = build_model(Lang::En, Config::default());
    model.open_overlay(Overlay::Guide, Instant::now());
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let text = text_of(&buffer);    assert!(text.contains("brew install --cask kitty"), "{text}");
    assert!(text.contains("Terminal graphics guide"));
}
#[test]
fn toast_is_drawn_inside_the_body() {
    let mut model = build_model(Lang::Cn, Config::default());
    let now = Instant::now();    model.push_toast(NoticeKind::Warning, "磁盘空间不足", now);
    let (buffer, layout) = render(&mut model, 132, 44, &idle_cover());
    let text = text_of(&buffer);
    assert!(text.contains("磁盘空间不足"), "{text}");
    let rects = overlay_draw::blocking_rects(&model, &layout, now);
    assert_eq!(rects.len(), 1, "only the toast covers something");
    let toast = rects[0];
    assert!(toast.y >= layout.body.y);
    assert!(toast.y < layout.body.y + layout.body.height);
}

// ---- model ----------------------------------------------------------------

#[test]
fn search_filters_rows_and_clearing_restores_them() {
    let mut model = build_model(Lang::Cn, Config::default());
    let total = model.row_count();
    assert_eq!(total, 8);
    model.start_search();
    assert!(model.searching);
    model.set_query("track 3".to_string());
    assert!(model.row_count() >= 1 && model.row_count() < total);
    model.commit_search();
    assert!(!model.searching);
    assert!(model.filter_active);
    model.clear_filter();
    assert_eq!(model.row_count(), total);
    assert!(!model.filter_active);
    assert!(model.query.is_empty());
}

#[test]
fn group_drill_down_updates_rows_and_breadcrumb() {
    let mut model = build_model(Lang::En, Config::default());
    model.set_view(BrowseView::Albums);
    assert!(!model.rows.is_empty());
    assert!(matches!(model.rows[0], Row::Group(_)));
    assert!(model.enter_selected_group());
    assert_eq!(model.drill.len(), 1);
    assert_eq!(model.breadcrumb().len(), 2);
    assert!(model.leave_drill());
    assert!(model.drill.is_empty());
    assert_eq!(model.breadcrumb().len(), 1);
    assert!(!model.leave_drill());
}

#[test]
fn visible_paths_follow_display_order() {
    let mut model = build_model(Lang::Cn, Config::default());
    let paths = model.visible_track_paths();
    assert_eq!(paths.len(), 8);
    assert_eq!(paths[0], "/music/demo/track-00.flac");
    model.set_sel(3);
    assert_eq!(model.selected_visible_position(), 3);
}

#[test]
fn toasts_expire_and_the_banner_persists_until_cleared() {
    let mut model = build_model(Lang::Cn, Config::default());
    let now = Instant::now();
    model.push_toast(NoticeKind::Info, "hello", now);
    assert!(model.active_toast(now).is_some());
    let later = now + Duration::from_millis(model.cfg.ui.toast_ms.max(500) as u64 + 1000);
    model.expire_toasts(later);
    assert!(model.active_toast(later).is_none());

    model.set_banner("boom", now);
    assert!(model.banner.is_some());
    model.clear_banner();
    assert!(model.banner.is_none());
}

#[test]
fn spectrum_smooths_decays_and_reports_quiet() {
    let now = Instant::now();
    let mut spectrum = Spectrum::new(4, 0.0);
    assert!(spectrum.is_quiet());
    spectrum.push(&[1.0, 0.5, 0.25, 0.0], now);
    assert!(!spectrum.is_quiet());
    assert!(spectrum.max_band() > 0.9);
    for _ in 0..40 {
        spectrum.decay(now + Duration::from_millis(500));
    }
    assert!(spectrum.is_quiet(), "a paused spectrum must decay to zero");
}

// ---- theme, style and configuration --------------------------------------

#[test]
fn palette_paints_colour_unless_no_color_is_set() {
    let painted = Palette::new(
        theme::resolve("midnight", "midnight", "paper", false, None).tokens,
        ColorDepth::Truecolor,
        false,
    );
    assert!(painted.paints());
    assert!(painted.color(TokenId::AccentPrimary).is_some());

    let plain = Palette::new(
        theme::resolve("midnight", "midnight", "paper", false, None).tokens,
        ColorDepth::Truecolor,
        true,
    );
    assert!(!plain.paints());
    assert!(plain.color(TokenId::AccentPrimary).is_none());
    assert!(plain.tag_text("ON AIR", TokenId::AccentPrimary).contains('['));

    let ansi = Palette::new(
        theme::resolve("midnight", "midnight", "paper", false, None).tokens,
        ColorDepth::Ansi16,
        false,
    );
    assert!(ansi.color(TokenId::AccentPrimary).is_some());
}

#[test]
fn glyph_tiers_follow_the_icon_set_and_the_locale() {
    assert_eq!(Glyphs::resolve(IconSet::Unicode, true).tier, IconTier::Unicode);
    assert_eq!(Glyphs::resolve(IconSet::Nerd, true).tier, IconTier::Nerd);
    assert_eq!(Glyphs::resolve(IconSet::Ascii, true).tier, IconTier::Ascii);
    assert_eq!(Glyphs::resolve(IconSet::Auto, true).tier, IconTier::Unicode);
    assert_eq!(Glyphs::resolve(IconSet::Auto, false).tier, IconTier::Ascii);
}

#[test]
fn animation_switch_follows_config_and_reduce_motion() {
    let mut cfg = Config::default();
    cfg.ui.animations = AnimationMode::On;
    cfg.ui.reduce_motion = true;
    assert!(super::app::animations_enabled(&cfg));
    cfg.ui.animations = AnimationMode::Off;
    assert!(!super::app::animations_enabled(&cfg));
    cfg.ui.animations = AnimationMode::Auto;
    assert!(!super::app::animations_enabled(&cfg), "reduce_motion wins on auto");
    cfg.ui.reduce_motion = false;
    assert!(super::app::animations_enabled(&cfg));
}

#[test]
fn new_ui_config_keys_parse_and_drive_the_ui() {
    let text = r#"
[ui]
icons = "ascii"
animations = "off"
reduce_motion = true
max_fps = 30
background = "solid"
progress_style = "minimal"
header_stats = false
toast_position = "top"
density = "roomy"
layout = "single"
stage = "lyrics"
show_cover_frame = false
lyrics_follow = false
toast_ms = 1500
mouse = false
progress_click_seek = false
scroll_lines = 5
show_help_hints = false
"#;
    let parsed = config::parse_str(text, "test.toml").expect("config must parse");
    let cfg = parsed.config;
    assert_eq!(cfg.ui.icons, IconSet::Ascii);
    assert_eq!(cfg.ui.animations, AnimationMode::Off);
    assert!(cfg.ui.reduce_motion);
    assert_eq!(cfg.ui.max_fps, 30);
    assert_eq!(cfg.ui.density, Density::Roomy);
    assert_eq!(cfg.ui.layout, LayoutMode::Single);
    assert_eq!(cfg.ui.stage, StageTab::Lyrics);
    assert!(!cfg.ui.show_cover_frame);
    assert!(!cfg.ui.lyrics_follow);
    assert_eq!(cfg.ui.toast_ms, 1500);
    assert_eq!(cfg.ui.scroll_lines, 5);

    let model = build_model(Lang::Cn, cfg);
    assert_eq!(model.glyphs.tier, IconTier::Ascii);
    assert!(model.show_lyrics);
    let layout = layout_for(&model, 132, 44);
    assert_eq!(layout.columns, 2, "left pane + stage");
    assert!(!layout.drawer && !layout.queue_rail);
    assert!(layout.progress.is_none(), "progress_style = minimal drops the bar");
}

// ---- command palette ------------------------------------------------------

#[test]
fn palette_items_cover_actions_tracks_and_themes() {
    let model = build_model(Lang::Cn, Config::default());
    let items = palette::build_items(&model, &model.themes, &model.playlists);
    let actions = items
        .iter()
        .filter(|item| item.kind == PaletteKind::Action)
        .count();
    assert_eq!(actions, config::KEY_ACTIONS.len());
    assert!(items.iter().any(|item| item.kind == PaletteKind::Track));
    assert!(items.iter().any(|item| item.kind == PaletteKind::Theme));
    assert!(items.iter().all(|item| !item.title.trim().is_empty()));
}

#[test]
fn palette_filter_ranks_prefix_before_substring() {
    let items = vec![
        PaletteItem {
            kind: PaletteKind::Action,
            title: "play".to_string(),
            subtitle: String::new(),
            key_hint: String::new(),
            payload: PalettePayload::Action("play_selected".to_string()),
        },
        PaletteItem {
            kind: PaletteKind::Action,
            title: "replay".to_string(),
            subtitle: String::new(),
            key_hint: String::new(),
            payload: PalettePayload::Action("play_pause".to_string()),
        },
    ];
    assert_eq!(palette::filter(&items, "play", 0, 10), vec![0, 1]);
    assert!(palette::score("play", "play").unwrap() > palette::score("play", "replay").unwrap());
    assert!(palette::score("zzz", "play").is_none());
    assert_eq!(palette::filter(&items, "", 1, 10).len(), 2);
    assert!(palette::filter(&items, "", 2, 10).is_empty());
    assert!(palette::filter(&items, "play", 0, 1).len() == 1);
}

#[test]
fn palette_overlay_renders_query_and_categories() {
    let mut model = build_model(Lang::Cn, Config::default());
    model.open_overlay(
        Overlay::Palette {
            query: "play".to_string(),
            sel: 0,
            category: 0,
            scroll: 0,
        },
        Instant::now(),
    );
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let text = text_of(&buffer);
    assert!(text.contains("命令面板"), "{text}");
    assert!(text.contains("play"), "the query must be visible");
}

// ---- interaction helpers --------------------------------------------------

#[derive(Default)]
struct FakeClient {
    requests: Vec<RpcCommand>,
    queue: Option<QueueSnapshot>,
    playlists: Vec<PlaylistInfo>,
    details: HashMap<String, PlaylistDetail>,
}

impl FakeClient {
    fn new() -> Self {
        Self::default()
    }

    fn has(&self, predicate: impl Fn(&RpcCommand) -> bool) -> bool {
        self.requests.iter().any(predicate)
    }
}

impl RpcClient for FakeClient {
    fn request(&mut self, command: RpcCommand) -> Result<RpcResult, ClientError> {
        self.requests.push(command.clone());
        match &command {
            RpcCommand::Playlist {
                action: PlaylistAction::List,
            } => Ok(RpcResult::PlaylistList {
                playlists: self.playlists.clone(),
            }),
            RpcCommand::Playlist {
                action: PlaylistAction::Show { name },
            } => match self.details.get(name) {
                Some(detail) => Ok(RpcResult::PlaylistShow(detail.clone())),
                None => Ok(RpcResult::ack_silent()),
            },
            _ => Ok(RpcResult::ack_silent()),
        }
    }

    fn queue_snapshot(&mut self) -> Result<QueueSnapshot, ClientError> {
        Ok(self.queue.clone().unwrap_or(QueueSnapshot {
            session: "test".to_string(),
            queue_len: 0,
            queue_pos: None,
            order: PlaybackOrder::Seq,
            repeat: Repeat::Off,
            shuffle: false,
            items: Vec::new(),
        }))
    }
}

fn temp_paths() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().expect("temp home");
    let paths = Paths::from_home(dir.path());
    (dir, paths)
}

#[allow(clippy::too_many_arguments)]
fn with_ui<R>(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut FakeClient,
    paths: &Paths,
    now: Instant,
    f: impl FnOnce(&mut Ui<'_>) -> R,
) -> R {
    let mut ui = Ui::new(
        model,
        layout,
        cover,
        client,
        paths,
        ColorDepth::Truecolor,
        false,
        now,
    );
    f(&mut ui)
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn inside(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0 && rect.height > 0 && x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn test_library(root: &str, specs: &[(&str, &str, &str, Option<&str>)]) -> LibraryView {
    let tracks = specs
        .iter()
        .map(|(artist, file, title, album)| LibraryTrack {
            path: format!("{root}/{file}"),
            title: (*title).to_string(),
            artist: (*artist).to_string(),
            album_artist: (*artist).to_string(),
            album: album.unwrap_or("").to_string(),
            disc_no: None,
            track_no: None,
            year: None,
            duration_ms: 60_000,
            cover_ref: CoverRef::None,
            error: None,
        })
        .collect();
    LibraryView {
        session: "test".to_string(),
        roots: vec![root.to_string()],
        tracks,
        scanning: false,
        errors: 0,
    }
}

fn group_row(model: &Model, title: &str) -> usize {
    model
        .rows
        .iter()
        .position(|row| matches!(row, Row::Group(group) if group.title == title))
        .unwrap_or_else(|| panic!("group {title:?} not found in {:?}", model.rows))
}

// ---- issue 1: space key ---------------------------------------------------

#[test]
fn space_candidates_and_keymap_resolve_play_pause() {
    let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
    assert_eq!(candidates(&space), vec!["space".to_string(), " ".to_string()]);
    let map = KeyMap::from_config(&Config::default());
    assert_eq!(map.resolve(&space).as_deref(), Some("play_pause"));

    let shift_space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT);
    assert_eq!(
        candidates(&shift_space),
        vec!["shift+space".to_string(), "space".to_string()]
    );

    // A literal single-space binding stays reachable as a compatibility candidate.
    let mut custom = Config::default();
    custom.keys.insert("detach".to_string(), vec![" ".to_string()]);
    let custom_map = KeyMap::from_config(&custom);
    assert_eq!(custom_map.action_for(" "), Some("detach"));    assert_eq!(custom_map.action_for("space"), Some("play_pause"));
}

#[test]
fn space_triggers_play_pause_and_types_in_inputs() {
    let (_dir, paths) = temp_paths();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let now = Instant::now();
    let space = key(KeyCode::Char(' '));

    // Normal interface: playback exists -> Toggle.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(space);
    });
    assert!(client.has(|c| matches!(c, RpcCommand::Toggle)));

    // Idle session -> play_selected sends Play.
    let mut idle = build_model(Lang::En, Config::default());
    idle.status = None;
    client.requests.clear();
    let idle_layout = layout_for(&idle, 132, 44);
    with_ui(&mut idle, &idle_layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(space);
    });
    assert!(client.has(|c| matches!(c, RpcCommand::Play { .. })));

    // Filter input: space belongs to the query, no playback action.
    model.start_search();
    let before = client.requests.len();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('a')));
        ui.on_key(space);
    });
    assert_eq!(model.query, "a ");
    assert_eq!(client.requests.len(), before);
    model.clear_filter();

    // Palette text input: space belongs to the query.
    model.open_overlay(
        Overlay::Palette {
            query: "a".to_string(),
            sel: 0,
            category: 0,
            scroll: 0,
        },
        now,
    );
    let before = client.requests.len();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(space);
    });
    assert_eq!(client.requests.len(), before);
    match model.overlays.top() {
        Some(Overlay::Palette { query, .. }) => assert_eq!(query, "a "),
        other => panic!("palette must stay open: {other:?}"),
    }
    model.close_overlay(now);

    // Non-input modal (help): space still triggers the global play_pause.
    model.open_overlay(Overlay::Help { scroll: 0 }, now);
    client.requests.clear();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(space);
    });
    assert!(client.has(|c| matches!(c, RpcCommand::Toggle)));
}

// ---- issue 2: artist view drill stack -------------------------------------

fn artist_library() -> LibraryView {
    test_library(
        "/Users/fumimutsumi/Music/ym_music/piano_BenTenz",
        &[
            ("Akami", "a1.flac", "A Journey", None),
            ("Pianeet", "p1.flac", "Aoi Tori", None),
            ("Akami", "a2.flac", "Colors", None),
            ("Pianeet", "p2.flac", "Beauty and the Beast", None),
            ("Akami", "a3.flac", "Distant Years", None),
        ],
    )
}

#[test]
fn artist_drill_stack_keeps_parent_levels_and_artist_tracks() {
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.set_library(artist_library(), now);
    model.set_view(BrowseView::Artists);
    assert_eq!(model.rows.len(), 2, "Akami + Pianeet");
    let akami = group_row(&model, "Akami");
    model.set_sel(akami);
    assert!(model.enter_selected_group());
    assert_eq!(model.drill.len(), 1);    assert_eq!(model.breadcrumb(), vec!["Artists", "Akami"]);
    assert_eq!(model.rows.len(), 1, "one album group for Akami");
    let album = group_row(&model, "piano_BenTenz");
    assert_eq!(album, 0);
    model.set_sel(album);
    assert!(model.enter_selected_group());
    assert_eq!(model.drill.len(), 2);
    assert_eq!(        model.breadcrumb(),
        vec!["Artists", "Akami", "piano_BenTenz"],
        "the parent artist level must stay in the breadcrumb"
    );    // Only Akami's three tracks are visible at this level.
    assert_eq!(model.rows.len(), 3, "rows: {:?}", model.rows);
    let paths = model.visible_track_paths();
    assert_eq!(paths.len(), 3);
    for path in &paths {
        let track = model
            .snapshot
            .tracks
            .iter()
            .find(|t| t.path.to_string_lossy() == *path)
            .expect("track");
        assert_eq!(track.artist, "Akami", "album level must not leak Pianeet tracks");
        assert!(path.contains("piano_BenTenz"), "album folder path: {path}");
    }
    // Selection-based queue actions stay inside the current level.
    model.set_sel(0);
    assert_eq!(model.selected_paths(), vec![paths[0].clone()]);

    // Search filters inside the current level only.
    model.start_search();
    model.set_query("Colors".to_string());
    assert_eq!(model.rows.len(), 1);
    model.commit_search();
    model.clear_filter();
    assert_eq!(model.rows.len(), 3);

    // Esc/back pops one level at a time.
    assert!(model.leave_drill());
    assert_eq!(model.drill.len(), 1);
    assert_eq!(model.breadcrumb(), vec!["Artists", "Akami"]);
    assert_eq!(model.rows.len(), 1);
    assert!(matches!(model.rows[0], Row::Group(_)));
    assert!(model.leave_drill());
    assert_eq!(model.drill.len(), 0);
    assert_eq!(model.breadcrumb(), vec!["Artists"]);
    assert_eq!(model.rows.len(), 2);
    assert!(!model.leave_drill());

    // Cn breadcrumb + rendered breadcrumb line.
    model.set_view(BrowseView::Artists);
    model.lang = Lang::Cn;
    let akami = group_row(&model, "Akami");
    model.set_sel(akami);
    assert!(model.enter_selected_group());
    model.set_sel(0);
    assert!(model.enter_selected_group());
    assert_eq!(model.breadcrumb(), vec!["艺术家", "Akami", "piano_BenTenz"]);
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let text = text_of(&buffer);
    assert!(
        text.contains("艺术家 / Akami / piano_BenTenz"),
        "rendered breadcrumb:\n{text}"
    );

    // Leaving the view entirely resets the stack.
    model.set_view(BrowseView::Albums);
    assert!(model.drill.is_empty());
    // Albums view enters straight to tracks for the first album group.
    assert!(model.enter_selected_group());
    assert_eq!(model.drill.len(), 1);
    assert!(model.rows.iter().all(|row| matches!(row, Row::Track(_))));
    assert!(model.rows.len() <= 3);
}

#[test]
fn drill_esc_chain_closes_overlay_clears_filter_pops_stack_then_detaches() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.set_library(artist_library(), now);
    model.set_view(BrowseView::Artists);
    let akami = group_row(&model, "Akami");
    model.set_sel(akami);
    assert!(model.enter_selected_group());
    model.set_sel(0);
    assert!(model.enter_selected_group());
    model.start_search();
    model.set_query("Colors".to_string());
    model.commit_search();
    assert_eq!(model.rows.len(), 1);
    model.open_overlay(Overlay::Help { scroll: 0 }, now);

    let layout = layout_for(&model, 132, 44);
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let esc = key(KeyCode::Esc);

    // Q2 default: q closes the top overlay instead of detaching.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('q')));
    });    assert!(model.overlays.is_empty());
    assert!(model.exit.is_none());
    model.open_overlay(Overlay::Help { scroll: 0 }, now);

    // 1. closes the overlay.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(esc);
    });
    assert!(model.overlays.is_empty());
    assert!(model.filter_active);
    assert_eq!(model.drill.len(), 2);
    // 2. clears the filter.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(esc);
    });
    assert!(!model.filter_active);
    assert_eq!(model.rows.len(), 3);
    assert_eq!(model.drill.len(), 2);
    // 3. pops one drill level.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(esc);
    });
    assert_eq!(model.drill.len(), 1);
    assert_eq!(model.rows.len(), 1);
    assert_eq!(model.breadcrumb(), vec!["Artists", "Akami"]);
    // 4. pops the next drill level.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(esc);
    });
    assert_eq!(model.drill.len(), 0);
    assert_eq!(model.rows.len(), 2);
    // 5. detaches when nothing else is open.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(esc);
    });
    assert_eq!(model.exit, Some(super::model::Exit::Detach));
}

// ---- issue 3: mouse -------------------------------------------------------

#[test]
fn mouse_wheel_moves_selection_and_highlight_follows() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::Cn, Config::default());
    let layout = layout_for(&model, 132, 44);
    let rows = list_draw::rows_rect(&layout).expect("list rows");
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, rows.x + 2, rows.y + 1));
    });
    assert_eq!(model.sel, 3, "one notch scrolls ui.scroll_lines");
    assert!(model.offset <= model.sel);
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let selection = theme::builtin("midnight")
        .unwrap()
        .ratatui(TokenId::BgSelection, ColorDepth::Truecolor)
        .unwrap();
    let sel_y = rows.y + (model.sel - model.offset) as u16;
    assert_eq!(
        buffer[(rows.x + 2, sel_y)].bg,
        selection,
        "rendered highlight must follow the wheel selection"
    );    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollUp, rows.x + 2, rows.y + 1));
    });
    assert_eq!(model.sel, 0);
}

#[test]
fn mouse_list_click_respects_header_row_and_double_click_plays() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    client.queue = Some(super::demo_queue());
    model.set_banner("boom", now);
    // Render once so list_height / offset are synced exactly like the real loop.
    let (_, layout) = render(&mut model, 132, 44, &idle_cover());
    let rows = list_draw::rows_rect(&layout).expect("list rows");
    assert_eq!(rows.y, layout.list.unwrap().y + 1, "banner occupies the first row");

    // Single click on the third row (banner header is NOT a row).
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), rows.x + 4, rows.y + 2));
    });
    assert_eq!(model.sel, 2);
    assert_eq!(model.focus, super::model::Focus::List);
    assert!(client.requests.is_empty());

    // Double click row 1 -> play_selected replaces the queue and plays it.
    let y = rows.y + 1;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), rows.x + 4, y));
    });
    assert_eq!(model.sel, 1);
    assert!(!client.has(|c| matches!(c, RpcCommand::Play { .. })), "first click only selects");
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), rows.x + 4, y));
        },
    );
    assert!(
        client.has(|c| matches!(c, RpcCommand::Play { paths, autoplay: false } if paths.len() == 8 && paths[0] == "/music/demo/track-00.flac")),
        "double click must play the visible list: {:?}",
        client.requests
    );
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::Queue {
            action: QueueAction::Play { index: 1 }
        }
    )));

    // Double click on a group row enters the group without sending Play.
    let mut model = build_model(Lang::En, Config::default());
    model.set_view(BrowseView::Albums);
    let (_, layout) = render(&mut model, 132, 44, &idle_cover());
    let rows = list_draw::rows_rect(&layout).expect("list rows");
    client.requests.clear();
    let x = rows.x + 4;
    let y = rows.y;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    });
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        },
    );
    assert_eq!(model.drill.len(), 1, "double click on a group enters it");
    assert!(!client.has(|c| matches!(c, RpcCommand::Play { .. })));
}

#[test]
fn mouse_queue_click_and_double_click_play() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.queue_expanded = true;
    let layout = layout_for(&model, 132, 44);
    let queue = layout.queue.expect("queue panel at 132 cols");
    let rows = queue_draw::rows_rect_in(queue).expect("queue rows");
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let x = rows.x + 2;
    let y = rows.y + 1;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    });
    assert_eq!(model.queue_sel, 1);
    assert_eq!(model.focus, super::model::Focus::Queue);
    assert_eq!(model.queue_offset, 0);
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(100),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        },
    );
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::Queue {
            action: QueueAction::Play { index: 1 }
        }
    )));
    // Wheel over the queue rail moves queue_sel without touching list sel.
    let list_sel = model.sel;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, rows.x + 2, rows.y));
    });
    assert_eq!(model.queue_sel, 2);
    assert_eq!(model.sel, list_sel);
}

#[test]
fn mouse_progress_click_previews_and_release_commits_seek() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let progress = layout.progress.expect("progress bar at 132x44");
    let mut cover = idle_cover();
    let mut client = FakeClient::new();    let duration = model.duration_ms();
    assert!(duration > 0);
    let half_x = progress.x + progress.width / 2;

    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), half_x, progress.y));
    });    assert!(model.dragging_progress);
    let expected_half = duration * (half_x - progress.x) as u64 / progress.width as u64;    assert_eq!(model.drag_seek, Some(expected_half));
    assert!(
        !client.has(|c| matches!(c, RpcCommand::Seek { .. })),
        "press must only preview, not seek yet"
    );

    let end_x = progress.x + progress.width - 1;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), end_x, progress.y));
    });
    let expected_end = duration * (end_x - progress.x) as u64 / progress.width as u64;
    assert_eq!(model.drag_seek, Some(expected_end));
    assert!(!client.has(|c| matches!(c, RpcCommand::Seek { .. })));

    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), end_x, progress.y));
    });
    assert!(!model.dragging_progress);
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::Seek {
            target: SeekSpec::Absolute { ms }
        } if *ms == expected_end
    )));
    // Optimistic preview stays until the daemon status arrives, then clears.
    assert_eq!(model.drag_seek, Some(expected_end));
    model.apply_status(super::demo_status(), now + Duration::from_millis(50));
    assert_eq!(model.drag_seek, None);

    // progress_click_seek = false disables the whole gesture.
    let mut cfg = Config::default();
    cfg.ui.progress_click_seek = false;
    let mut model = build_model(Lang::En, cfg);
    let layout = layout_for(&model, 132, 44);
    let progress = layout.progress.unwrap();
    client.requests.clear();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), progress.x + 10, progress.y));
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), progress.x + 10, progress.y));
    });
    assert!(!model.dragging_progress);
    assert!(!client.has(|c| matches!(c, RpcCommand::Seek { .. })));
}

#[test]
fn mouse_header_views_panel_toggles_and_menu() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    let tabs = header_draw::view_tab_rects(&model, &layout, now);
    assert_eq!(tabs.len(), 5, "all five view tabs (incl. Settings) are clickable");
    let (artists_rect, artists_view) = tabs
        .iter()
        .find(|(_, view)| *view == BrowseView::Artists)
        .expect("artists tab");
    assert_eq!(*artists_view, BrowseView::Artists);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            artists_rect.x + 1,
            artists_rect.y,
        ));
    });
    assert_eq!(model.view, BrowseView::Artists);

    // Settings tab switches the left pane to the settings page and hides the
    // queue bar.
    let (settings_rect, _) = tabs
        .iter()
        .find(|(_, view)| *view == BrowseView::Settings)
        .expect("settings tab");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            settings_rect.x + 1,
            settings_rect.y,
        ));
    });
    assert_eq!(model.view, BrowseView::Settings);
    let settings_layout = layout_for(&model, 132, 44);
    assert!(settings_layout.settings);
    assert!(settings_layout.queue_bar.is_none());
    // Back to All through the header tab.
    let all_tabs = header_draw::view_tab_rects(&model, &settings_layout, now);
    let (all_rect, _) = all_tabs.iter().find(|(_, v)| *v == BrowseView::All).unwrap();
    with_ui(&mut model, &settings_layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), all_rect.x + 1, all_rect.y));
    });
    assert_eq!(model.view, BrowseView::All);

    // Header hit rects expose clickable panel toggles and overlay entries.
    let hits = header_draw::hit_rects(&model, &layout, now);
    let find_action = |pred: &dyn Fn(&header_draw::HeaderAction) -> bool| -> (Rect, header_draw::HeaderAction) {
        hits.iter()
            .find(|(_, action)| pred(action))
            .cloned()
            .expect("header action")
    };

    // t chip collapses and restores the stage.
    let (t_rect, _) = find_action(&|a| matches!(a, header_draw::HeaderAction::ToggleStage));
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), t_rect.x, t_rect.y));
    });
    assert!(model.stage_collapsed);
    let collapsed_layout = layout_for(&model, 132, 44);
    assert!(collapsed_layout.stage.is_none());
    let t_rect2 = header_draw::hit_rects(&model, &collapsed_layout, now)
        .into_iter()
        .find(|(_, a)| matches!(a, header_draw::HeaderAction::ToggleStage))
        .map(|(r, _)| r)
        .unwrap();
    with_ui(&mut model, &collapsed_layout, &mut cover, &mut client, &paths, now + Duration::from_millis(30), |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), t_rect2.x, t_rect2.y));
    });
    assert!(!model.stage_collapsed);

    // s chip collapses and restores the left pane.
    let (s_rect, _) = find_action(&|a| matches!(a, header_draw::HeaderAction::ToggleLeft));
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), s_rect.x, s_rect.y));
    });
    assert!(model.left_collapsed);
    let left_collapsed_layout = layout_for(&model, 132, 44);
    let s_rect2 = header_draw::hit_rects(&model, &left_collapsed_layout, now)
        .into_iter()
        .find(|(_, a)| matches!(a, header_draw::HeaderAction::ToggleLeft))
        .map(|(r, _)| r)
        .unwrap();
    with_ui(&mut model, &left_collapsed_layout, &mut cover, &mut client, &paths, now + Duration::from_millis(30), |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), s_rect2.x, s_rect2.y));
    });
    assert!(!model.left_collapsed);

    // v chip expands/collapses the left queue panel.
    let (v_rect, _) = find_action(&|a| matches!(a, header_draw::HeaderAction::ToggleQueue));
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), v_rect.x, v_rect.y));
    });
    assert!(model.queue_expanded);
    assert!(layout_for(&model, 132, 44).queue.is_some());
    let v_rect2 = header_draw::hit_rects(&model, &layout, now)
        .into_iter()
        .find(|(_, a)| matches!(a, header_draw::HeaderAction::ToggleQueue))
        .map(|(r, _)| r)
        .unwrap();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(30), |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), v_rect2.x, v_rect2.y));
    });
    assert!(!model.queue_expanded);

    // Quick menu opens from the header and lists every overlay/shortcut entry.
    let (menu_rect, _) = find_action(&|a| matches!(a, header_draw::HeaderAction::Menu));
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), menu_rect.x, menu_rect.y));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::Menu { .. })));
    assert_eq!(super::overlay::MenuAction::ALL.len(), 12);

    // Narrow tiers (60 cols) may collapse tabs to a cycle chip; clicking it
    // cycles views and the rest of the header still fits.
    let mut narrow_model = build_model(Lang::En, Config::default());
    let narrow = layout_for(&narrow_model, 60, 24);
    let narrow_hits = header_draw::hit_rects(&narrow_model, &narrow, now);
    let cycle = narrow_hits.iter().find_map(|(rect, action)| {
        matches!(action, header_draw::HeaderAction::CycleView).then_some(*rect)
    });
    if let Some(rect) = cycle {
        assert!(header_draw::view_tab_rects(&narrow_model, &narrow, now).is_empty());
        with_ui(&mut narrow_model, &narrow, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y));
        });
        assert_eq!(narrow_model.view, BrowseView::Albums);
    }
    for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 24), (46, 12)] {
        let layout = layout_for(&model, cols, rows);
        let hits = header_draw::hit_rects(&model, &layout, now);
        assert!(!hits.is_empty(), "{cols}x{rows} header needs clickable entries");
        for (rect, _) in &hits {
            assert!(rect.x + rect.width <= cols, "{cols}x{rows} header rect out of bounds: {rect:?}");
        }
    }
}

#[test]
fn mouse_queue_panel_and_lyrics_wheel_scroll() {    let (_dir, paths) = temp_paths();    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.queue_expanded = true;
    let layout = layout_for(&model, 80, 24);
    assert!(layout.queue.is_some(), "queue is a left-pane panel");
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    let _ = render(&mut model, 80, 24, &idle_cover());
    let panel = queue_draw::panel_rect(&model, &layout).expect("queue panel");
    let rows = queue_draw::rows_rect_in(panel).expect("queue rows");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, panel.x + 2, panel.y + 1));    });
    assert_eq!(model.queue_sel, 2, "3 scaled lines clamp to the last queue entry");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), rows.x + 2, rows.y));
    });
    assert_eq!(model.queue_sel, 0);
    assert_eq!(model.focus, super::model::Focus::Queue);

    // Lyrics column: wheel scrolls lyrics manually without stealing focus.
    model.focus = super::model::Focus::List;
    model.lyrics = crate::core::lyrics::Lyrics {
        lines: (0..30)
            .map(|index| crate::core::lyrics::LyricLine {
                time_ms: index * 1000,
                text: format!("line {index}"),
            })
            .collect(),
        ..Default::default()
    };
    let lyrics_rect = layout.lyrics.expect("lyrics column");
    let body_h = stage_draw::lyrics_body_height(&model, &layout).expect("lyrics body");
    let base = stage_draw::lyrics_effective_scroll(&model, body_h, now);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, lyrics_rect.x + 2, lyrics_rect.y + 3));
    });
    assert_eq!(model.lyrics_scroll, (base + 3).min(29));
    assert!(model.lyrics_manual_until.is_some());
    assert_eq!(model.focus, super::model::Focus::List, "wheel must not steal focus");
}

#[test]
fn mouse_disabled_and_unclickable_areas_are_safe() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    let mut cfg = Config::default();
    cfg.ui.mouse = false;
    let mut model = build_model(Lang::En, cfg);
    let layout = layout_for(&model, 132, 44);
    let rows = list_draw::rows_rect(&layout).unwrap();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), rows.x + 2, rows.y + 3));
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, rows.x + 2, rows.y + 3));
    });
    assert_eq!(model.sel, 0, "ui.mouse = false ignores every mouse event");

    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let before_sel = model.sel;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        // brand/header area, hints row, separator, and an empty footer cell
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 0));
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, layout.hints.map(|r| r.y).unwrap_or(23)));
        if let Some(sep) = layout.sep_top {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, sep.y));
        }
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, 2, 0));
    });
    assert_eq!(model.sel, before_sel);
    assert!(model.exit.is_none());
}

// ---- issue 4: overlay geometry, backdrop and mouse ------------------------

#[test]
fn overlays_use_large_panels_at_every_supported_size() {
    let model = build_model(Lang::En, Config::default());
    for (cols, rows) in [(132u16, 44u16), (80, 24), (60, 24), (46, 12)] {
        let layout = layout_for(&model, cols, rows);
        let area = layout.overlay_area();
        assert!(area.width > 0 && area.height > 0, "{cols}x{rows}");
        let full = [
            Overlay::Help { scroll: 0 },
            Overlay::Palette {
                query: String::new(),
                sel: 0,
                category: 0,
                scroll: 0,
            },
            Overlay::OpenDir {
                input: String::new(),
                error: None,
                candidates: Vec::new(),
                sel: 0,
                scroll: 0,
            },
            Overlay::Error {
                title: "ERROR".into(),
                message: "boom".into(),
            },        ];
        for overlay in &full {
            let rect = overlay_draw::rect_for(overlay, area);
            assert_eq!(rect.width, area.width.saturating_sub(2).max(1), "{cols}x{rows} {overlay:?}");
            assert_eq!(rect.height, area.height, "{cols}x{rows} {overlay:?}");
            assert!(rect.width >= area.width.saturating_sub(4));
            assert!(rect.y >= area.y && rect.y + rect.height <= area.y + area.height);
        }
        let save = Overlay::PlaylistSave {
            name: "mix".into(),
            from_library: false,
            error: None,
            exists: false,
        };
        let save_rect = overlay_draw::rect_for(&save, area);
        assert_eq!(
            save_rect.width,
            area.width.saturating_sub(2).min(128).max(1)
        );
        assert_eq!(save_rect.height, area.height.min(30).max(1));
        assert!(save_rect.width >= 40 || cols < 46, "save modal stays roomy at {cols}x{rows}");
        assert!(!intersects(save_rect, layout.header));
        assert!(!intersects(save_rect, layout.footer));
        let popover = Overlay::PlaylistOpen {
            playlists: Vec::new(),
            sel: 0,
            detail: None,
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        };
        let pop_rect = overlay_draw::rect_for(&popover, area);
        assert_eq!(pop_rect.width, area.width.saturating_sub(2).min(110).max(1));
        assert_eq!(pop_rect.height, area.height.min(24).max(1));
        assert!(pop_rect.width >= area.width.min(110).saturating_sub(4));
        // Every overlay still renders without panicking at this size.
        for overlay in full.into_iter().chain([save, popover]) {
            let mut model = build_model(Lang::En, Config::default());
            model.open_overlay(overlay, Instant::now());
            let _ = render(&mut model, cols, rows, &idle_cover());
        }
    }
}

#[test]
fn help_overlay_scrolls_with_wheel_and_fills_the_body() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    for (cols, rows) in [(132u16, 44u16), (80, 24), (46, 12)] {
        let mut model = build_model(Lang::Cn, Config::default());
        let layout = layout_for(&model, cols, rows);
        let area = layout.overlay_area();
        model.open_overlay(Overlay::Help { scroll: 0 }, now);
        let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
        assert_eq!(rect.height, area.height, "help fills the body height at {cols}x{rows}");
        assert!(rect.width >= area.width.saturating_sub(2));
        let mut cover = idle_cover();
        let mut client = FakeClient::new();
        let lines = model.cfg.ui.scroll_lines.max(1) as usize;
        with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_mouse(mouse(MouseEventKind::ScrollDown, rect.x + 3, rect.y + 3));
        });
        match model.overlays.top() {
            Some(Overlay::Help { scroll }) => {
                assert_eq!(*scroll, lines.min(overlay_draw::help_max_scroll(&model, &layout)));
            }
            other => panic!("{other:?}"),
        }
        // Keyboard End jumps to the last page and the path block is reachable.
        with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_key(key(KeyCode::End));
        });
        match model.overlays.top() {
            Some(Overlay::Help { scroll }) => {
                assert_eq!(*scroll, overlay_draw::help_max_scroll(&model, &layout));
            }
            other => panic!("{other:?}"),
        }
        let (buffer, _) = render(&mut model, cols, rows, &idle_cover());
        let text = text_of(&buffer);
        assert!(text.contains("按键帮助"), "panel title visible at {cols}x{rows}");
        // The last page holds the config path block.
        assert!(
            text.contains("config.toml") || overlay_draw::help_max_scroll(&model, &layout) == 0,
            "path block reachable at {cols}x{rows}:\n{text}"
        );
    }
}

#[test]
fn palette_overlay_wheel_click_and_double_click_execute() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let area = layout.overlay_area();
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    model.open_overlay(
        Overlay::Palette {
            query: String::new(),
            sel: 0,
            category: 4,
            scroll: 0,
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let items = overlay_draw::palette_items_area(rect);
    assert!(items.height >= 10, "palette fills the window: {items:?}");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, items.x + 4, items.y + 2));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { sel: 1, .. })));
    // Single click selects row 0 (midnight), no activation yet.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), items.x + 4, items.y));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::Palette { sel: 0, .. })));
    assert_eq!(model.theme_name, "midnight");

    // Double click executes the clicked item.
    model.close_overlay(now);
    model.last_click = None;
    model.open_overlay(
        Overlay::Palette {
            query: "paper".to_string(),
            sel: 0,
            category: 4,
            scroll: 0,
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let items = overlay_draw::palette_items_area(rect);
    assert_eq!(overlay_draw::selection_window(0, 0, items.height as usize, 1), 0);
    let x = items.x + 4;
    let y = items.y;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    });
    assert!(
        !model.overlays.is_empty(),
        "single click on the already-selected row keeps the palette open"
    );
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        },
    );
    assert!(model.overlays.is_empty(), "double click executes and closes");
    assert_eq!(model.theme_name, "paper");
    assert_eq!(model.cfg.theme, "paper");

    // A scrolled window must not jump under the pointer: clicking row 0 of a
    // window scrolled to item 10 selects item 10 and double-click executes
    // that same item (not item 0 after the window recomputed).
    let mut scrolled = build_model(Lang::En, Config::default());
    scrolled.themes = (0..40).map(|index| format!("theme-{index:02}")).collect();
    scrolled.open_overlay(
        Overlay::Palette {
            query: String::new(),
            sel: 35,
            category: 4,
            scroll: 8,
        },
        now,
    );
    let layout = layout_for(&scrolled, 132, 44);
    let rect = overlay_draw::placed_rect(
        &scrolled,
        scrolled.overlays.top().unwrap(),
        layout.overlay_area(),
        now,
    );
    let items = overlay_draw::palette_items_area(rect);
    let visible = items.height as usize;
    let start = overlay_draw::selection_window(8, 35, visible, 40);
    assert_eq!(start, 8);
    let x = items.x + 4;
    let y = items.y;
    with_ui(&mut scrolled, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    });
    assert!(matches!(scrolled.overlays.top(), Some(Overlay::Palette { sel: 8, scroll: 8, .. })));
    with_ui(
        &mut scrolled,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        },
    );
    assert!(scrolled.overlays.is_empty());
    assert_eq!(scrolled.cfg.theme, "theme-08", "the clicked row, not row 0, was activated");
}

#[test]
fn playlist_overlay_wheel_click_detail_scroll_and_buttons() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let area = layout.overlay_area();
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    client.playlists = vec![
        PlaylistInfo {
            name: "alpha".into(),
            entries: 12,
        },
        PlaylistInfo {
            name: "beta".into(),
            entries: 3,
        },
    ];
    let entries: Vec<PlaylistEntry> = (0..12)
        .map(|index| PlaylistEntry {
            path: format!("/m/{index}.flac"),
            title: Some(format!("Alpha {index}")),
            duration_ms: Some(1000),
            exists: true,
        })
        .collect();
    let alpha = PlaylistDetail {
        name: "alpha".into(),
        path: "/p/alpha".into(),
        entries,
        missing: 0,
    };
    let mut beta = alpha.clone();
    beta.name = "beta".into();
    beta.entries.truncate(3);
    client.details.insert("alpha".into(), alpha.clone());
    client.details.insert("beta".into(), beta.clone());
    model.playlists = client.playlists.clone();
    model.open_overlay(
        Overlay::PlaylistOpen {
            playlists: client.playlists.clone(),
            sel: 0,
            detail: Some(alpha.clone()),
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let (_, left, right, _) = overlay_draw::playlist_geometry(rect);
    assert!(left.height > 0 && right.height > 0);

    // Wheel over the detail pane scrolls entries, not the playlist selection.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, right.x + 2, right.y + 3));
    });
    match model.overlays.top() {
        Some(Overlay::PlaylistOpen {
            sel, detail_scroll, ..
        }) => {
            assert_eq!(*sel, 0);
            assert_eq!(*detail_scroll, 3);
        }
        other => panic!("{other:?}"),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollUp, right.x + 2, right.y + 3));
    });
    assert!(matches!(
        model.overlays.top(),
        Some(Overlay::PlaylistOpen { detail_scroll: 0, .. })
    ));

    // Wheel over the left list changes selection and refreshes detail via RPC.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, left.x + 1, left.y));
    });
    match model.overlays.top() {
        Some(Overlay::PlaylistOpen {
            sel, detail, ..
        }) => {
            assert_eq!(*sel, 1);
            assert_eq!(detail.as_ref().map(|d| d.name.as_str()), Some("beta"));
        }        other => panic!("{other:?}"),
    }
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::Playlist {
            action: PlaylistAction::Show { name }
        } if name == "beta"
    )));

    // Single click row 0 selects alpha again; double click row 1 plays beta.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), left.x + 1, left.y));
    });
    assert!(matches!(
        model.overlays.top(),
        Some(Overlay::PlaylistOpen { sel: 0, detail: Some(d), .. }) if d.name == "alpha"
    ));
    let row_y = left.y + 1;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), left.x + 1, row_y));
    });
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), left.x + 1, row_y));
        },
    );
    assert!(model.overlays.is_empty(), "playing a playlist closes the popover");
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::Playlist {
            action: PlaylistAction::Play { name }
        } if name == "beta"
    )));

    // Hint-bar buttons are clickable too.
    model.open_overlay(
        Overlay::PlaylistOpen {
            playlists: client.playlists.clone(),
            sel: 0,
            detail: Some(alpha.clone()),
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let buttons = overlay_draw::hint_buttons(&model, model.overlays.top().unwrap(), rect);
    let close = buttons
        .iter()
        .find(|b| b.action == overlay_draw::OverlayButton::Cancel)
        .expect("close button");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            close.rect.x,
            close.rect.y,
        ));
    });
    assert!(model.overlays.is_empty(), "clicking [esc] close closes the popover");

    // Clicking outside the popover closes it as well.
    model.open_overlay(
        Overlay::PlaylistOpen {
            playlists: client.playlists.clone(),
            sel: 0,
            detail: Some(alpha),
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        },
        now,
    );
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y + 2,
        ));
    });
    assert!(model.overlays.is_empty(), "clicking outside the popover closes it");
}

#[test]
fn open_dir_candidates_wheel_click_complete_and_apply() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(base.join("alpha_music")).unwrap();
    std::fs::create_dir_all(base.join("beta_music")).unwrap();
    std::fs::create_dir_all(base.join(".hidden_music")).unwrap();
    std::fs::write(base.join("note.txt"), b"x").unwrap();
    let dir_token = format!("{}/", base.display());
    let candidates = actions::open_dir_candidates(&dir_token, &[]);
    assert_eq!(
        candidates,
        vec![
            format!("{}/alpha_music/", base.display()),
            format!("{}/beta_music/", base.display()),
        ],
        "directories only, hidden skipped, sorted"
    );
    let filtered = actions::open_dir_candidates(&format!("{}/al", base.display()), &[]);
    assert_eq!(filtered.len(), 1);
    assert!(filtered[0].ends_with("alpha_music/"));

    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let area = layout.overlay_area();
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    model.open_overlay(
        Overlay::OpenDir {
            input: dir_token.clone(),
            error: None,
            candidates: candidates.clone(),
            sel: 0,
            scroll: 0,
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let list = overlay_draw::open_dir_candidates_area(rect);
    assert!(list.height >= 2, "candidate list visible at 132x44: {list:?}");
    // Even at the minimum supported size at least one candidate row fits.
    let small_layout = layout_for(&model, 46, 12);
    let small_rect = overlay_draw::rect_for(
        &Overlay::OpenDir {
            input: String::new(),
            error: None,
            candidates: Vec::new(),
            sel: 0,
            scroll: 0,
        },
        small_layout.overlay_area(),
    );
    assert!(
        overlay_draw::open_dir_candidates_area(small_rect).height >= 1,
        "open_dir keeps a candidate row at 46x12"
    );

    // Wheel moves the candidate selection.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, list.x + 2, list.y));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::OpenDir { sel: 1, .. })));

    // Single click fills the input with the clicked candidate.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), list.x + 2, list.y));
    });
    match model.overlays.top() {
        Some(Overlay::OpenDir { input, sel, .. }) => {
            assert_eq!(*input, candidates[0]);
            assert_eq!(*sel, 0);
        }
        other => panic!("{other:?}"),
    }

    // Double click fills and applies immediately (SetLibraryRoots).
    model.open_overlay(
        Overlay::OpenDir {
            input: dir_token.clone(),
            error: None,
            candidates: candidates.clone(),
            sel: 0,
            scroll: 0,
        },
        now,
    );
    let row_y = list.y + 1;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), list.x + 2, row_y));
    });
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), list.x + 2, row_y));
        },
    );
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::SetLibraryRoots { paths } if *paths == vec![candidates[1].clone()]
    )), "{:?}", client.requests);
    assert!(model.overlays.is_empty(), "applying closes the modal");

    // Keyboard still works: wheel to beta, Tab completes, Enter applies.
    model.open_overlay(
        Overlay::OpenDir {
            input: dir_token.clone(),
            error: None,
            candidates: candidates.clone(),
            sel: 0,
            scroll: 0,
        },
        now,
    );
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Tab));
    });
    match model.overlays.top() {
        Some(Overlay::OpenDir { input, .. }) => assert_eq!(*input, candidates[1]),
        other => panic!("{other:?}"),
    }
    client.requests.clear();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(client.has(|c| matches!(
        c,
        RpcCommand::SetLibraryRoots { paths } if *paths == vec![candidates[1].clone()]
    )));
    assert!(model.overlays.is_empty());
}

#[test]
fn modal_hint_buttons_toggle_and_outside_click_closes() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 80, 24);
    let area = layout.overlay_area();
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    // Error modal: hint button closes; clicking outside also closes.
    model.open_overlay(
        Overlay::Error {
            title: "ERROR".into(),
            message: "boom".into(),
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let close = overlay_draw::hint_buttons(&model, model.overlays.top().unwrap(), rect)
        .into_iter()
        .next()
        .expect("close hint button");
    assert_eq!(close.action, overlay_draw::OverlayButton::Close);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            close.rect.x + 1,
            close.rect.y,
        ));
    });
    assert!(model.overlays.is_empty());
    model.open_overlay(
        Overlay::Error {
            title: "ERROR".into(),
            message: "boom".into(),
        },
        now,
    );
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y + 2,
        ));
    });
    assert!(model.overlays.is_empty(), "outside click closes a modal");

    // PlaylistSave: checkbox toggles source; Save button submits with the value.
    model.open_overlay(
        Overlay::PlaylistSave {
            name: "mix".into(),
            from_library: false,
            error: None,
            exists: false,
        },
        now,
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let checkbox = overlay_draw::playlist_save_checkbox_rect(rect);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            checkbox.x + 2,
            checkbox.y,
        ));
    });
    assert!(matches!(
        model.overlays.top(),
        Some(Overlay::PlaylistSave { from_library: true, .. })
    ));
    let save = overlay_draw::hint_buttons(&model, model.overlays.top().unwrap(), rect)
        .into_iter()
        .find(|b| b.action == overlay_draw::OverlayButton::Save)
        .expect("save button");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(            MouseEventKind::Down(MouseButton::Left),
            save.rect.x + 1,
            save.rect.y,
        ));
    });
    assert!(client.has(|c| matches!(
        c,        RpcCommand::Playlist {
            action: PlaylistAction::Save {
                name,                from_library: true,
                force: false
            }        } if name == "mix"
    )), "{:?}", client.requests);
    assert!(model.overlays.is_empty(), "saving closes the modal");

    // SessionEnded: outside click is ignored; Quit button exits.
    model.open_overlay(
        Overlay::SessionEnded {
            reason: None,
            message: "bye".into(),
        },
        now,
    );
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y + 2,
        ));
    });
    assert!(
        matches!(model.overlays.top(), Some(Overlay::SessionEnded { .. })),
        "session-ended modal needs an explicit key or button"
    );
    let rect = overlay_draw::placed_rect(&model, model.overlays.top().unwrap(), area, now);
    let quit = overlay_draw::hint_buttons(&model, model.overlays.top().unwrap(), rect)
        .into_iter()
        .find(|b| b.action == overlay_draw::OverlayButton::Quit)
        .expect("quit button");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            quit.rect.x + 1,
            quit.rect.y,
        ));
    });
    assert_eq!(model.exit, Some(super::model::Exit::Detach));
}

// ---- issue 5: selected-row contrast --------------------------------------

fn assert_readable_row(buffer: &Buffer, rect: Rect, label: &str) {
    let tokens = theme::builtin("midnight").unwrap();
    let selection = tokens
        .ratatui(TokenId::BgSelection, ColorDepth::Truecolor)
        .unwrap();
    let inverse = tokens
        .ratatui(TokenId::TextInverse, ColorDepth::Truecolor)
        .unwrap();
    let mut glyph_cells = 0usize;
    let mut selection_cells = 0usize;
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let cell = &buffer[(x, y)];
            if cell.bg == selection {
                selection_cells += 1;
            }
            if cell.symbol().trim().is_empty() {
                continue;
            }
            match (cell.fg, cell.bg) {
                (Color::Rgb(r, g, b), Color::Rgb(br, bg, bb)) => {
                    let ratio = crate::tui::style::contrast([r, g, b], [br, bg, bb]);
                    assert!(
                        ratio >= 4.5,
                        "{label}: ({x},{y}) {:?} fg/bg contrast {ratio:.2} < 4.5",
                        cell.symbol()
                    );
                    if cell.bg == selection {
                        assert_ne!(
                            cell.fg, inverse,
                            "{label}: text.inverse must never sit on bg.selection at ({x},{y})"
                        );
                    }
                    glyph_cells += 1;
                }
                (fg, bg) => panic!(
                    "{label}: glyph cell ({x},{y}) {:?} has non-rgb colours fg={fg:?} bg={bg:?}",
                    cell.symbol()
                ),
            }
        }
    }
    assert!(glyph_cells > 0, "{label}: no text glyphs in the selected row");
    assert!(selection_cells > 0, "{label}: selection background is missing");
}

#[test]
fn selected_rows_are_readable_in_list_queue_and_overlays() {
    let now = Instant::now();
    // List selection.
    let mut model = build_model(Lang::En, Config::default());    let layout = layout_for(&model, 132, 44);
    let rows = list_draw::rows_rect(&layout).unwrap();
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    assert_readable_row(
        &buffer,
        Rect::new(rows.x, rows.y, rows.width, 1),
        "list selected row",
    );

    // Queue panel selection (current entry has a NOW tag chip).
    model.queue_expanded = true;
    let layout = layout_for(&model, 132, 44);
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let queue = layout.queue.expect("queue panel");
    let qrows = queue_draw::rows_rect_in(queue).unwrap();
    assert_readable_row(
        &buffer,
        Rect::new(qrows.x, qrows.y, qrows.width, 1),
        "queue selected row",
    );

    // Palette selected row.
    let mut palette_model = build_model(Lang::En, Config::default());
    palette_model.open_overlay(
        Overlay::Palette {
            query: String::new(),
            sel: 0,
            category: 0,
            scroll: 0,
        },
        now,
    );
    let layout = layout_for(&palette_model, 132, 44);
    let rect = overlay_draw::placed_rect(
        &palette_model,
        palette_model.overlays.top().unwrap(),
        layout.overlay_area(),
        now,
    );
    let items = overlay_draw::palette_items_area(rect);
    let (buffer, _) = render(&mut palette_model, 132, 44, &idle_cover());
    assert_readable_row(
        &buffer,
        Rect::new(items.x, items.y, items.width, 1),
        "palette selected row",
    );

    // Playlist popover selected row.
    let mut playlist_model = build_model(Lang::En, Config::default());
    playlist_model.open_overlay(
        Overlay::PlaylistOpen {
            playlists: vec![
                PlaylistInfo {
                    name: "alpha".into(),
                    entries: 4,
                },
                PlaylistInfo {
                    name: "beta".into(),
                    entries: 2,
                },
            ],
            sel: 0,
            detail: None,
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        },
        now,
    );
    let layout = layout_for(&playlist_model, 132, 44);
    let rect = overlay_draw::placed_rect(
        &playlist_model,
        playlist_model.overlays.top().unwrap(),
        layout.overlay_area(),
        now,
    );
    let (_, left, _, _) = overlay_draw::playlist_geometry(rect);
    let (buffer, _) = render(&mut playlist_model, 132, 44, &idle_cover());
    assert_readable_row(
        &buffer,
        Rect::new(left.x, left.y, left.width, 1),
        "playlist selected row",
    );

    // OpenDir candidate selected row.
    let mut dir_model = build_model(Lang::En, Config::default());
    dir_model.open_overlay(
        Overlay::OpenDir {
            input: "/music/".into(),
            error: None,
            candidates: vec!["/music/alpha/".into(), "/music/beta/".into()],
            sel: 0,
            scroll: 0,
        },
        now,
    );
    let layout = layout_for(&dir_model, 132, 44);
    let rect = overlay_draw::placed_rect(
        &dir_model,
        dir_model.overlays.top().unwrap(),
        layout.overlay_area(),
        now,
    );
    let list = overlay_draw::open_dir_candidates_area(rect);
    assert!(list.height > 0);
    let (buffer, _) = render(&mut dir_model, 132, 44, &idle_cover());
    assert_readable_row(
        &buffer,
        Rect::new(list.x, list.y, list.width, 1),
        "open-dir selected candidate",
    );
}

#[test]
fn chinese_selected_row_keeps_selection_background_on_wide_cells() {
    let now = Instant::now();
    let mut model = build_model(Lang::Cn, Config::default());
    model.set_library(
        test_library(
            "/music/cn",
            &[("夜航电台", "夜曲.flac", "夜曲 · 第一章", None)],
        ),
        now,
    );
    model.new_tags.clear();
    let layout = layout_for(&model, 132, 44);
    let rows = list_draw::rows_rect(&layout).unwrap();
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let selection = theme::builtin("midnight")
        .unwrap()
        .ratatui(TokenId::BgSelection, ColorDepth::Truecolor)
        .unwrap();
    // Every column of the selected row, including cells hidden under wide CJK
    // graphemes, keeps the opaque selection background (no punched hole).
    for x in rows.x..rows.x + rows.width {
        assert_eq!(
            buffer[(x, rows.y)].bg,
            selection,
            "selected CJK row cell {x} lost its selection background"
        );
    }
}

// ---- issue 6: background visibility in the text layer --------------------

#[test]
fn background_image_makes_large_surfaces_transparent_and_keeps_panels_opaque() {
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.cfg.ui.background = BackgroundMode::Solid;
    let layout = layout_for(&model, 132, 44);
    let stage = layout.stage.expect("stage column");
    let midnight = theme::builtin("midnight").unwrap();
    let surface = midnight
        .ratatui(TokenId::BgSurface, ColorDepth::Truecolor)
        .unwrap();
    let selection = midnight
        .ratatui(TokenId::BgSelection, ColorDepth::Truecolor)
        .unwrap();
    let elevated = midnight
        .ratatui(TokenId::BgElevated, ColorDepth::Truecolor)
        .unwrap();

    // Without a background image, ui.background = solid paints bg.surface.
    model.background_image_active = false;
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    assert_eq!(buffer[(stage.x, stage.y + 2)].bg, surface);
    // ui.background = terminal never paints the stage background.
    model.cfg.ui.background = BackgroundMode::Terminal;
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    assert_eq!(buffer[(stage.x, stage.y + 2)].bg, Color::Reset);
    model.cfg.ui.background = BackgroundMode::Solid;

    // With the background image active, large surfaces fall back to the
    // terminal default (Color::Reset) so the Kitty image shows through.
    model.background_image_active = true;
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    assert_eq!(
        buffer[(stage.x, stage.y + 2)].bg,
        Color::Reset,
        "stage surface must be transparent over the background image"
    );
    // Selected rows stay opaque for contrast.
    let rows = list_draw::rows_rect(&layout).unwrap();
    assert_eq!(buffer[(rows.x + 2, rows.y)].bg, selection);
    // Overlay panels stay opaque bg.elevated.
    model.open_overlay(Overlay::Help { scroll: 0 }, now);
    let (buffer, _) = render(&mut model, 132, 44, &idle_cover());
    let rect = overlay_draw::placed_rect(
        &model,        model.overlays.top().unwrap(),
        layout.overlay_area(),
        now,
    );
    assert_eq!(buffer[(rect.x + 2, rect.y + 2)].bg, elevated);}

// ---- new layout interactions ----------------------------------------------

fn settings_row_rect(model: &Model, layout: &Layout, action: &SettingsAction) -> Rect {
    let lines = settings::lines(model);
    let idx = lines
        .iter()
        .position(|line| line.action.as_ref() == Some(action))
        .unwrap_or_else(|| panic!("settings action {action:?} not found in {lines:?}"));
    let area = layout.list.expect("settings list");
    let visible = settings::visible_rows(layout);
    assert!(
        idx >= model.settings.scroll && idx < model.settings.scroll + visible,
        "settings line {idx} not visible (scroll={}, visible={visible})",
        model.settings.scroll
    );
    Rect::new(
        area.x,
        area.y + (idx - model.settings.scroll) as u16,        area.width,
        1,
    )
}

fn click_at(model: &mut Model, layout: &Layout, cover: &mut CoverEngine, client: &mut FakeClient, paths: &Paths, now: Instant, x: u16, y: u16) {
    with_ui(model, layout, cover, client, paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    });
}

#[test]
fn mouse_left_divider_drags_widths_and_collapses_both_panes() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    let layout = layout_for(&model, 132, 44);
    let divider = layout.left_divider.expect("divider");
    let y = divider.y + 2;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), divider.x, y));
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 60, y));
    });
    assert_eq!(model.drag_handle, DragHandle::LeftDivider);
    assert_eq!(model.left_pref, Some(60));
    let resized = layout_for(&model, 132, 44);
    assert_eq!(resized.left.unwrap().width, 60);
    assert_eq!(resized.stage.unwrap().width, 132 - 60 - 1);

    // Dragging left of the minimum width collapses the left pane.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 4, y));
    });
    assert!(model.left_collapsed);
    let collapsed = layout_for(&model, 132, 44);
    assert!(collapsed.left.is_none());
    assert_eq!(collapsed.stage.unwrap().x, 1);
    assert_eq!(collapsed.left_divider.unwrap().x, 0);

    // Still holding the drag: dragging right past the minimum restores it with
    // the new width.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 40, y));
    });
    assert!(!model.left_collapsed);
    assert_eq!(model.left_pref, Some(40));
    assert_eq!(layout_for(&model, 132, 44).left.unwrap().width, 40);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 40, y));
    });
    assert_eq!(model.drag_handle, DragHandle::None);

    // Dragging right past the stage minimum collapses the stage pane; the left
    // pane takes the body minus the right-edge handle.
    let layout = layout_for(&model, 132, 44);
    let divider = layout.left_divider.unwrap();
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), divider.x, y));
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 131, y));
    });
    assert!(model.stage_collapsed);
    let stage_gone = layout_for(&model, 132, 44);
    assert!(stage_gone.stage.is_none());
    assert_eq!(stage_gone.left.unwrap().width, 131);
    assert_eq!(stage_gone.left_divider.unwrap().x, 131);

    // Dragging the edge handle back left restores the stage.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 70, y));
    });
    assert!(!model.stage_collapsed);
    assert_eq!(model.left_pref, Some(70));
    let restored = layout_for(&model, 132, 44);
    assert!(restored.stage.is_some());
    assert_eq!(restored.stage.unwrap().width, 132 - 70 - 1);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 70, y));
    });
    assert_eq!(model.drag_handle, DragHandle::None);

    // Keyboard: s restores a collapsed left pane while cycling; t toggles the
    // stage and cannot leave both panes collapsed.
    model.left_collapsed = true;
    let layout = layout_for(&model, 132, 44);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('s')));
    });
    assert!(!model.left_collapsed, "first s restores the collapsed left pane");
    assert_eq!(model.view, BrowseView::All, "restoring keeps the current view");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('s')));
    });
    assert_eq!(model.view, BrowseView::Albums, "next s cycles the view");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('t')));
    });
    assert!(model.stage_collapsed);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('t')));
    });
    assert!(!model.stage_collapsed);
}

#[test]
fn mouse_queue_divider_collapses_expands_and_bar_click_restores() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.queue_expanded = true;
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    let layout = layout_for(&model, 132, 44);
    let divider = layout.queue_divider.expect("queue divider");
    let left = layout.left.unwrap();
    let bottom = left.y + left.height;
    // Drag the divider down to the last row: below the minimum height.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), divider.x + 3, divider.y));
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), divider.x + 3, bottom - 1));
    });
    assert!(!model.queue_expanded, "dragging below QUEUE_MIN_ROWS collapses");
    let collapsed = layout_for(&model, 132, 44);
    assert!(collapsed.queue_bar.is_some());
    assert!(collapsed.queue.is_none());
    assert_eq!(model.drag_handle, DragHandle::QueueDivider);

    // Keep dragging upward: the queue re-expands at the dragged height.
    let target_y = bottom - 7; // want = bottom - (y + 1) = 6
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), divider.x + 3, target_y));
    });
    assert!(model.queue_expanded);
    assert_eq!(model.queue_pref_height, Some(6));
    assert_eq!(layout_for(&model, 132, 44).queue.unwrap().height, 6);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), divider.x + 3, target_y));
    });
    assert_eq!(model.drag_handle, DragHandle::None);

    // Collapse again without remembering a new pref, then click the bar.
    model.queue_expanded = false;
    let collapsed = layout_for(&model, 132, 44);
    let bar = collapsed.queue_bar.unwrap();
    assert_eq!(bar.width, collapsed.left.unwrap().width);
    with_ui(&mut model, &collapsed, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), bar.x + 1, bar.y));
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), bar.x + 1, bar.y));
    });
    assert!(model.queue_expanded, "clicking the collapsed bar expands the queue");
    assert_eq!(layout_for(&model, 132, 44).queue.unwrap().height, 6, "last height restored");

    // Folders / Settings hide the queue bar and panel; state survives and v is
    // ignored (with a toast) while the view hides it.
    model.set_view(BrowseView::Folders);
    let folders = layout_for(&model, 132, 44);
    assert!(folders.queue.is_none() && folders.queue_bar.is_none());
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('v')));
    });
    assert!(model.queue_expanded, "v must not flip hidden queue state");
    model.set_view(BrowseView::All);
    assert!(layout_for(&model, 132, 44).queue.is_some());
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('v')));
    });
    assert!(!model.queue_expanded);
    assert!(layout_for(&model, 132, 44).queue_bar.is_some());
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('v')));
    });
    assert!(model.queue_expanded);
    model.set_view(BrowseView::Settings);
    let st = layout_for(&model, 132, 44);
    assert!(st.queue.is_none() && st.queue_bar.is_none());
}
#[test]
fn mouse_transport_and_badge_buttons_click() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let layout = layout_for(&model, 132, 44);
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    let buttons = footer_draw::transport_buttons(&model, &layout);
    assert_eq!(buttons.len(), 3, "prev / play-pause / next");
    let find = |wanted: footer_draw::TransportAction| {
        *buttons
            .iter()
            .find(|(_, action)| *action == wanted)
            .map(|(rect, _)| rect)
            .expect("transport button")
    };
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now, find(footer_draw::TransportAction::PlayPause).x + 1, layout.transport.y);
    assert!(client.has(|c| matches!(c, RpcCommand::Toggle)));
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(20), find(footer_draw::TransportAction::Prev).x, layout.transport.y);
    assert!(client.has(|c| matches!(c, RpcCommand::Prev)));
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(40), find(footer_draw::TransportAction::Next).x, layout.transport.y);
    assert!(client.has(|c| matches!(c, RpcCommand::Next)));

    // Header mode badge cycles the mode; volume badge toggles mute; lamp toggles play.
    let hits = header_draw::hit_rects(&model, &layout, now);
    let rect_of = |pred: &dyn Fn(&header_draw::HeaderAction) -> bool| -> Rect {
        hits.iter()
            .find(|(_, action)| pred(action))
            .map(|(rect, _)| *rect)
            .expect("header hit")
    };
    let mode = rect_of(&|a| matches!(a, header_draw::HeaderAction::CycleMode));
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(60), mode.x, mode.y);
    assert!(client.has(|c| matches!(c, RpcCommand::Mode { .. })));
    assert!(model.anim.mode_flash.is_some());
    let vol = rect_of(&|a| matches!(a, header_draw::HeaderAction::Mute));
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(80), vol.x, vol.y);
    assert!(client.has(|c| matches!(c, RpcCommand::Mute { .. })));
    client.requests.clear();
    let lamp = rect_of(&|a| matches!(a, header_draw::HeaderAction::TogglePlay));
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(100), lamp.x, lamp.y);
    assert!(client.has(|c| matches!(c, RpcCommand::Toggle)));
}

#[test]
fn compact_sizes_render_every_panel_state() {
    let cover = idle_cover();
    for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 24), (46, 12)] {
        let states = [
            (true, false, false, true, true, true, BrowseView::All),
            (false, true, false, true, true, true, BrowseView::All),
            (false, false, true, true, true, true, BrowseView::All),
            (false, false, false, false, true, true, BrowseView::All),
            (false, false, false, true, false, false, BrowseView::All),
            (false, false, false, false, false, false, BrowseView::All),
            (true, false, false, true, true, true, BrowseView::Folders),
            (true, false, false, true, true, true, BrowseView::Settings),
        ];
        for (queue, left, stage, lyrics, cover_on, spectrum, view) in states {
            let mut model = build_model(Lang::Cn, Config::default());
            model.queue_expanded = queue;
            model.left_collapsed = left;
            model.stage_collapsed = stage;
            model.show_lyrics = lyrics;
            model.show_cover = cover_on;
            model.show_spectrum = spectrum;
            model.set_view(view);
            let (buffer, layout) = render(&mut model, cols, rows, &cover);
            assert_eq!(buffer.area.width, cols);
            assert_eq!(buffer.area.height, rows);
            let text = text_of(&buffer);
            assert!(
                text.chars().any(|c| !c.is_whitespace()),
                "{cols}x{rows} state {view:?} drew nothing"
            );
            if !layout.too_small {
                assert!(layout.stage.is_some() || layout.left.is_some());
            }
            if let Some(stage) = layout.stage {
                let right = stage.x + stage.width;
                let bottom = stage.y + stage.height;
                for (name, rect) in [
                    ("cover", layout.cover),
                    ("spectrum", layout.spectrum),
                    ("info", layout.info),
                    ("lyrics", layout.lyrics),
                ] {
                    if let Some(rect) = rect {
                        assert!(rect.width > 0 && rect.height > 0, "{cols}x{rows} {name} empty");
                        assert!(
                            rect.x >= stage.x
                                && rect.y >= stage.y
                                && rect.x + rect.width <= right
                                && rect.y + rect.height <= bottom,
                            "{cols}x{rows} state {view:?} {name} {rect:?} leaves stage {stage:?}"
                        );
                    }
                }
                if let (Some(cover), Some(info)) = (layout.cover, layout.info) {
                    assert!(cover.y + cover.height <= info.y, "{cols}x{rows} cover/info overlap");
                }
                if let (Some(info), Some(spec)) = (layout.info, layout.spectrum) {
                    assert!(info.y + info.height <= spec.y, "{cols}x{rows} info/spectrum overlap");
                }
                if let (Some(info), Some(lyrics)) = (layout.info, layout.lyrics) {
                    assert!(info.x + info.width <= lyrics.x, "{cols}x{rows} info/lyrics overlap");
                }
                if let (Some(cover), Some(lyrics)) = (layout.cover, layout.lyrics) {
                    assert!(cover.x + cover.width <= lyrics.x, "{cols}x{rows} cover/lyrics overlap");
                }
                if let (Some(spec), Some(lyrics)) = (layout.spectrum, layout.lyrics) {
                    assert!(spec.x + spec.width <= lyrics.x, "{cols}x{rows} spectrum/lyrics overlap");
                }
            }
            if let (Some(left), Some(stage)) = (layout.left, layout.stage) {
                assert!(left.x + left.width < stage.x, "{cols}x{rows} panes overlap");
            }
            if let (Some(left), Some(bar)) = (layout.left, layout.queue_bar) {
                assert_eq!(bar.x, left.x);
                assert_eq!(bar.width, left.width);
            }
            if let (Some(left), Some(queue)) = (layout.left, layout.queue) {
                assert_eq!(queue.x, left.x);
                assert_eq!(queue.width, left.width);
                assert_eq!(queue.y + queue.height, left.y + left.height);
            }
        }
    }
}

#[test]
fn settings_keyboard_navigation_does_not_control_playback() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.set_view(BrowseView::Settings);
    settings::normalize(&mut model);
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let layout = layout_for(&model, 132, 44);
    let lines = settings::lines(&model);
    let first = model.settings.sel;
    let second = (first + 1..lines.len())
        .find(|&i| lines[i].action.is_some())
        .unwrap();

    // Tab (the "next" action) moves to the next settings row, not the next track.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Tab));
    });
    assert_eq!(model.settings.sel, second);
    assert!(client.requests.is_empty(), "settings keys must not control playback: {:?}", client.requests);
    // n also resolves to "next"; it moves down in settings and sends no RPC.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('n')));
    });
    let third = (second + 1..lines.len())
        .find(|&i| lines[i].action.is_some())
        .unwrap();
    assert_eq!(model.settings.sel, third);
    // Shift-Tab / BackTab ("prev") moves back up.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::BackTab));
    });
    assert_eq!(model.settings.sel, second);
    assert!(client.requests.is_empty());
    // Left/right on a text row do not seek; on a slider they adjust it.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Left));
        ui.on_key(key(KeyCode::Right));
    });
    assert!(!client.has(|c| matches!(c, RpcCommand::Seek { .. })), "no seek from settings");
    // Esc returns to the previous view.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Esc));
    });
    assert_eq!(model.view, BrowseView::All);
    assert!(client.requests.is_empty());
}

#[test]
fn ascii_icon_tier_uses_ascii_header_and_settings_marks() {
    let mut cfg = Config::default();
    cfg.ui.icons = IconSet::Ascii;
    let cover = idle_cover();
    let mut model = build_model(Lang::En, cfg);
    model.set_view(BrowseView::Settings);
    settings::normalize(&mut model);
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    let text = text_of(&buffer);
    assert!(text.contains("|ymp"), "ASCII brand bar: {text}");
    assert!(text.contains("[=]"), "ASCII menu mark: {text}");
    for forbidden in ['\u{258c}', '\u{25b8}', '\u{25cf}', '\u{2713}', '\u{2261}', '\u{2039}'] {
        assert!(!text.contains(forbidden), "ASCII tier leaked {forbidden:?}: {text}");
    }
}

// ---- settings page ---------------------------------------------------------

#[test]
fn settings_page_renders_scrolls_and_hides_queue_at_all_sizes() {
    let cover = idle_cover();
    let (_dir, paths) = temp_paths();
    for lang in [Lang::Cn, Lang::En] {
        for (cols, rows) in [(132u16, 44u16), (80, 24), (60, 24), (46, 12)] {
            let mut model = build_model(lang, Config::default());
            model.set_view(BrowseView::Settings);
            model.backgrounds = vec!["sky.png".to_string()];
            settings::normalize(&mut model);
            let (buffer, layout) = render(&mut model, cols, rows, &cover);
            let text = text_of(&buffer);
            let theme_word = if lang == Lang::Cn { "主题" } else { "Theme" };
            assert!(text.contains(theme_word), "{cols}x{rows} {lang:?} missing {theme_word}: {text}");
            assert!(layout.settings, "settings flag");
            assert!(layout.queue.is_none() && layout.queue_bar.is_none(), "settings hide the queue");
            if cols >= 80 && lang == Lang::En {
                assert!(text.contains("kitty_z"), "kitty_z hint must be visible: {text}");
            }
            let mut ui_cover = idle_cover();
            let mut client = FakeClient::new();
            let layout = layout_for(&model, cols, rows);
            with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, Instant::now(), |ui| {
                ui.on_key(key(KeyCode::End));
            });
            let (buffer2, _) = render(&mut model, cols, rows, &cover);
            let text2 = text_of(&buffer2);
            let last_word = if lang == Lang::Cn { "背景层" } else { "Backgrou" };
            assert!(text2.contains(last_word), "{cols}x{rows} End must reveal the last row: {text2}");
            with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, Instant::now(), |ui| {
                ui.on_key(key(KeyCode::Home));
            });
            let (_, _) = render(&mut model, cols, rows, &cover);
            let first_action = settings::lines(&model)
                .iter()
                .position(|line| line.action.is_some())
                .unwrap();
            assert_eq!(model.settings.sel, first_action, "Home goes to the first actionable line");
        }
    }
}

#[test]
fn settings_theme_click_applies_live_and_persists_without_losing_comments() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.config_root()).unwrap();
    std::fs::write(
        paths.config_file(),
        "# my config\ntheme = \"auto\" # keep\n\n[playback]\nvolume = 70 # keep\n",
    )
    .unwrap();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.set_view(BrowseView::Settings);
    model.themes = super::app::theme_names(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let (_, layout) = render(&mut model, 132, 44, &cover);

    let glass_action = SettingsAction::SetTheme("glass".to_string());
    let rect = settings_row_rect(&model, &layout, &glass_action);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, rect.x + 2, rect.y);
    assert_eq!(model.cfg.theme, "glass");
    assert_eq!(model.theme_name, "glass");
    let glass = theme::builtin("glass").unwrap();
    assert_eq!(
        model.palette.color(TokenId::AccentPrimary),
        glass.ratatui(TokenId::AccentPrimary, ColorDepth::Truecolor),
        "palette updates immediately"
    );
    let text = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(text.contains("theme = \"glass\""), "{text}");
    assert!(text.contains("# my config") && text.contains("# keep") && text.contains("volume = 70"), "{text}");

    let (_, layout) = render(&mut model, 132, 44, &cover);
    let auto_rect = settings_row_rect(
        &model,
        &layout,
        &SettingsAction::SetTheme("auto".to_string()),
    );
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(20), auto_rect.x + 2, auto_rect.y);
    assert_eq!(model.cfg.theme, "auto");
    assert_eq!(model.theme_name, "midnight");
    let text = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(text.contains("theme = \"auto\""), "{text}");
    assert!(text.contains("# keep"), "{text}");
}

#[test]
fn settings_language_click_switches_ui_live_and_persists() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.config_root()).unwrap();
    std::fs::write(
        paths.config_file(),
        "# keep me\nlang = \"cn\" # trailing\n\n[playback]\nvolume = 66 # keep\n",
    )
    .unwrap();
    let now = Instant::now();
    let mut model = build_model(Lang::Cn, Config::default());
    model.set_view(BrowseView::Settings);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let rect = settings_row_rect(&model, &layout, &SettingsAction::SetLang(Lang::En));
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, rect.x + 2, rect.y);
    assert_eq!(model.lang, Lang::En);
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    assert!(text_of(&buffer).contains("Theme"), "UI labels switch immediately");
    let text = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(text.contains("lang = \"en\" # trailing"), "{text}");
    assert!(text.contains("# keep me") && text.contains("volume = 66 # keep"), "{text}");
    crate::i18n::set(Lang::Cn);
}

#[test]
fn settings_background_import_sliders_clear_live_preview_and_persist() {
    let (dir, paths) = temp_paths();
    let now = Instant::now();
    let themes = paths.themes_dir();
    std::fs::create_dir_all(&themes).unwrap();
    let theme_file = themes.join("midnight.toml");
    std::fs::write(
        &theme_file,
        "# my theme\n[meta]\nbase = \"dark\"\n\n[accent]\nprimary = \"#22AA88\" # keep override\n",
    )
    .unwrap();
    let src = dir.path().join("wall.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]))
        .save(&src)
        .unwrap();

    let mut cfg = Config::default();
    cfg.theme = "midnight".to_string();
    let mut model = build_model(Lang::En, cfg);
    model.set_view(BrowseView::Settings);
    model.themes = super::app::theme_names(&paths);
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();

    assert_eq!(
        settings::footer_hint(&model).map(|(text, _)| text.contains("kitty_z")),
        Some(true),
        "kitty_z off hint"
    );
    assert!(model.background.is_none());

    // 1. Start importing via click, type the absolute path, press Enter.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let import_rect = settings_row_rect(&model, &layout, &SettingsAction::ImportBackground);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, import_rect.x + 2, import_rect.y);
    assert!(model.settings.edit.is_some(), "click opens the inline path input");
    let path_text = src.to_str().unwrap().to_string();
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        for ch in path_text.chars() {
            ui.on_key(key(KeyCode::Char(ch)));
        }
    });
    assert_eq!(model.settings.edit.as_ref().map(|e| e.text.as_str()), Some(path_text.as_str()));
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(model.settings.edit.is_none(), "{:?}", model.settings.edit);
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("wall.png"),
        "import copies into backgrounds/ and applies immediately"
    );
    assert!(paths.backgrounds_dir().join("wall.png").is_file());
    assert!(settings::list_backgrounds(&paths).contains(&"wall.png".to_string()));
    assert!(model.backgrounds.contains(&"wall.png".to_string()));
    let text = std::fs::read_to_string(&theme_file).unwrap();
    assert!(text.contains("# my theme"), "{text}");
    assert!(text.contains("# keep override") && text.contains("#22AA88"), "{text}");
    assert!(text.contains("background_image = \"wall.png\""), "{text}");
    assert!(text.contains("base = \"dark\""), "{text}");
    let parsed = theme::parse_theme_toml(&text, "midnight.toml").unwrap();
    assert!(parsed.background.is_some());
    // Live preview: the user file override was loaded and the background is set.
    assert_eq!(
        model.palette.color(TokenId::AccentPrimary),
        Some(ratatui::style::Color::Rgb(0x22, 0xAA, 0x88))
    );
    assert_eq!(model.theme_name, "midnight");

    // 2. Fit cycles through cover -> contain -> stretch -> center.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let fit_rect = settings_row_rect(&model, &layout, &SettingsAction::CycleFit);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(10), fit_rect.x + 2, fit_rect.y);
    assert_eq!(model.background.as_ref().unwrap().fit, theme::BackgroundFit::Contain);
    let text = std::fs::read_to_string(&theme_file).unwrap();
    assert!(text.contains("background_fit = \"contain\""), "{text}");

    // 3. Position cycles center -> top.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let pos_rect = settings_row_rect(&model, &layout, &SettingsAction::CyclePosition);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(20), pos_rect.x + 2, pos_rect.y);
    assert_eq!((model.background.as_ref().unwrap().x, model.background.as_ref().unwrap().y), (0.0, -100.0));
    let text = std::fs::read_to_string(&theme_file).unwrap();
    assert!(text.contains("background_position = \"top\""), "{text}");

    // 4. Scale slider: click sets a value and starts a drag; dragging updates
    //    the value live and persists.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let scale_rect = settings_row_rect(&model, &layout, &SettingsAction::Slider(SliderKind::Scale));    let hit = settings::slider_hit(scale_rect);
    let drag = hit.drag;
    assert!(drag.width >= 4, "slider has a draggable bar: {hit:?}");
    let x_hi = drag.x + (drag.width as f32 * 0.6) as u16;
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(30), |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x_hi, scale_rect.y));    });    assert_eq!(model.drag_handle, DragHandle::SettingsSlider(SliderKind::Scale));
    let scale_hi = model.background.as_ref().unwrap().scale;
    assert!(scale_hi > 2.0 && scale_hi <= 10.0, "scale_hi={scale_hi}");
    let x_lo = drag.x + (drag.width as f32 * 0.2) as u16;
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(40), |ui| {
        ui.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x_lo, scale_rect.y));
    });    let scale_lo = model.background.as_ref().unwrap().scale;
    assert!(scale_lo > 1.0 && scale_lo < scale_hi, "scale_lo={scale_lo} hi={scale_hi}");
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(50), |ui| {
        ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x_lo, scale_rect.y));
    });
    assert_eq!(model.drag_handle, DragHandle::None);
    let parsed = theme::parse_theme_toml(&std::fs::read_to_string(&theme_file).unwrap(), "midnight.toml").unwrap();
    let bg = parsed.background.expect("background after slider");
    assert!((bg.scale - scale_lo).abs() < 0.011, "persisted scale {} vs {}", bg.scale, scale_lo);

    // 5. X slider off a preset anchor switches the position to custom.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let x_rect = settings_row_rect(&model, &layout, &SettingsAction::Slider(SliderKind::PosX));
    let x_hit = settings::slider_hit(x_rect);
    let x_target = x_hit.drag.x + (x_hit.drag.width as f32 * 0.7) as u16;
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(60), x_target, x_rect.y);
    let spec = model.background.as_ref().unwrap();
    assert!(spec.x > 20.0 && spec.x < 80.0, "x={}", spec.x);
    assert_eq!(settings::position_label(spec), "custom");
    let text = std::fs::read_to_string(&theme_file).unwrap();
    assert!(text.contains("background_position = \"custom\""), "{text}");
    assert!(text.contains("background_x = "), "{text}");

    // 6. Clear removes every background key but keeps the user token override.
    model.drag_handle = DragHandle::None;
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let clear_rect = settings_row_rect(&model, &layout, &SettingsAction::ClearBackground);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now + Duration::from_millis(70), clear_rect.x + 2, clear_rect.y);
    assert!(model.background.is_none());
    let text = std::fs::read_to_string(&theme_file).unwrap();
    assert!(!text.contains("background_"), "{text}");
    assert!(text.contains("# my theme") && text.contains("# keep override") && text.contains("#22AA88"), "{text}");
    let parsed = theme::parse_theme_toml(&text, "midnight.toml").unwrap();
    assert!(parsed.background.is_none());

    // kitty_z = on silences the hint.
    model.cfg.graphics.kitty_z = KittyZ::On;
    model.settings.message = None;
    assert!(settings::footer_hint(&model).is_none());
}

#[test]
fn settings_common_toggles_persist_to_config_with_comments() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.config_root()).unwrap();
    std::fs::write(
        paths.config_file(),
        "# cfg header\nlang = \"en\"\n\n[ui]\nmouse = true # keep\nanimations = \"auto\"\nbackground = \"terminal\"\n",
    )
    .unwrap();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.set_view(BrowseView::Settings);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let mut at = now;
    let mut click_action = |model: &mut Model, action: SettingsAction, at: Instant| {
        let (_, layout) = render(model, 132, 44, &cover);
        let rect = settings_row_rect(model, &layout, &action);
        click_at(model, &layout, &mut ui_cover, &mut client, &paths, at, rect.x + 2, rect.y);
    };

    click_action(&mut model, SettingsAction::CycleAnimations, at);
    assert_eq!(model.cfg.ui.animations, AnimationMode::On);
    at += Duration::from_millis(10);
    click_action(&mut model, SettingsAction::CycleAnimations, at);
    assert_eq!(model.cfg.ui.animations, AnimationMode::Off);
    at += Duration::from_millis(10);
    click_action(&mut model, SettingsAction::CycleBackgroundMode, at);
    assert_eq!(model.cfg.ui.background, BackgroundMode::Solid);
    at += Duration::from_millis(10);
    click_action(&mut model, SettingsAction::ToggleMouse, at);
    assert!(!model.cfg.ui.mouse, "mouse toggle persisted and applied");

    let text = std::fs::read_to_string(paths.config_file()).unwrap();
    assert!(text.contains("# cfg header"), "{text}");
    assert!(text.contains("animations = \"off\""), "{text}");
    assert!(text.contains("background = \"solid\""), "{text}");
    assert!(text.contains("mouse = false # keep"), "{text}");
    assert!(text.contains("lang = \"en\""), "{text}");
    let parsed = config::parse_str(&text, "config.toml").unwrap();
    assert_eq!(parsed.config.ui.animations, AnimationMode::Off);
    assert_eq!(parsed.config.ui.background, BackgroundMode::Solid);
    assert!(!parsed.config.ui.mouse);
}

// ---- command palette category tabs ----------------------------------------

#[test]
fn palette_category_tabs_support_mouse_click_and_shift_tab() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let mut cover = idle_cover();    let mut client = FakeClient::new();
    let layout = layout_for(&model, 132, 44);
    // Ctrl+K opens the command palette.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
    });
    let overlay = Overlay::Palette {
        query: String::new(),
        sel: 0,
        category: 0,
        scroll: 0,
    };
    let rect = overlay_draw::rect_for(&overlay, layout.overlay_area());
    let tabs = overlay_draw::palette_category_rects(&model, rect);
    assert_eq!(tabs.len(), 5, "all / actions / tracks / playlists / themes");
    for (index, (tab_rect, idx)) in tabs.iter().enumerate() {
        assert_eq!(*idx, index);
        assert!(tab_rect.width >= 3);
        assert!(inside(rect, tab_rect.x, tab_rect.y));
    }
    let category_of = |model: &Model| -> (usize, usize, usize) {
        match model.overlays.top() {
            Some(Overlay::Palette { sel, category, scroll, .. }) => (*category, *sel, *scroll),
            other => panic!("expected palette, got {other:?}"),
        }
    };
    // Click the "themes" tab: category switches and selection/scroll reset.
    let (themes_rect, _) = tabs[4];
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), themes_rect.x + 1, themes_rect.y));
    });
    assert_eq!(category_of(&model), (4, 0, 0));
    let items = palette::build_items(&model, &model.themes, &model.playlists);
    let filtered = palette::filter(&items, "", 4, 200);
    assert!(!filtered.is_empty());
    assert!(filtered.iter().all(|index| items[*index].kind == PaletteKind::Theme));
    // The rendered page shows the filtered tab list with the selected tag.
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    let text = text_of(&buffer);
    assert!(text.contains("themes"), "{text}");
    // Clicking the actions tab twice behaves like a single click (idempotent).
    let (actions_rect, _) = tabs[1];
    for round in 0..2 {
        with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(20 + round * 20), |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), actions_rect.x + 1, actions_rect.y));
            ui.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), actions_rect.x + 1, actions_rect.y));
        });
        assert_eq!(category_of(&model), (1, 0, 0));
    }
    // Mouse click on a second tab mid-list also switches.
    let (tracks_rect, _) = tabs[2];
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(80), tracks_rect.x + 1, tracks_rect.y);
    assert_eq!(category_of(&model), (2, 0, 0));

    // Keyboard: Tab / Shift+Tab (and BackTab) cycle categories.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Tab));
    });
    assert_eq!(category_of(&model).0, 3);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::BackTab));
    });
    assert_eq!(category_of(&model).0, 2);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
    });
    assert_eq!(category_of(&model).0, 1);
    // Clicking an item row after switching category still selects it.
    let (_, layout2) = render(&mut model, 132, 44, &cover);
    let items_area = overlay_draw::palette_items_area(overlay_draw::placed_rect(&model, &Overlay::Palette { query: String::new(), sel: 0, category: 1, scroll: 0 }, layout2.overlay_area(), now));
    let items = palette::build_items(&model, &model.themes, &model.playlists);
    let filtered = palette::filter(&items, "", 1, 200);
    assert!(filtered.len() > 1);
    click_at(&mut model, &layout2, &mut cover, &mut client, &paths, now + Duration::from_millis(120), items_area.x + 2, items_area.y + 1);
    let (category, sel, _) = category_of(&model);
    assert_eq!(category, 1);
    assert_eq!(sel, 1, "row click selects the second filtered action");
}

#[test]
fn menu_overlay_click_and_keyboard_actions() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let layout = layout_for(&model, 132, 44);
    let overlay = Overlay::Menu { sel: 0, scroll: 0 };
    let rect = overlay_draw::rect_for(&overlay, layout.overlay_area());
    let rows = overlay_draw::menu_row_rects(rect, 0, 0, MenuAction::ALL.len());
    assert_eq!(rows.len(), MenuAction::ALL.len(), "all 12 entries fit at 132x44");
    model.open_overlay(overlay, now);
    let help_index = MenuAction::ALL.iter().position(|a| *a == MenuAction::Help).unwrap();
    let (help_rect, _) = rows.iter().find(|(_, i)| *i == help_index).unwrap();
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now, help_rect.x + 1, help_rect.y);
    assert!(matches!(model.overlays.top(), Some(Overlay::Help { .. })));

    model.close_overlay(now);
    model.open_overlay(Overlay::Menu { sel: 0, scroll: 0 }, now);
    let settings_index = MenuAction::ALL.iter().position(|a| *a == MenuAction::Settings).unwrap();
    let (settings_rect, _) = rows.iter().find(|(_, i)| *i == settings_index).unwrap();
    click_at(&mut model, &layout, &mut cover, &mut client, &paths, now + Duration::from_millis(20), settings_rect.x + 1, settings_rect.y);
    assert_eq!(model.view, BrowseView::Settings);
    assert!(model.overlays.is_empty());

    // At 46x12 the menu is scrollable and keyboard Enter executes the last item.
    let mut tiny = build_model(Lang::En, Config::default());
    let tiny_layout = layout_for(&tiny, 46, 12);
    tiny.open_overlay(Overlay::Menu { sel: 0, scroll: 0 }, now);
    for _ in 0..15 {
        with_ui(&mut tiny, &tiny_layout, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_key(key(KeyCode::Down));
        });
    }
    match tiny.overlays.top() {
        Some(Overlay::Menu { sel, scroll }) => {
            assert_eq!(*sel, MenuAction::ALL.len() - 1);
            assert!(*scroll > 0, "the menu scrolled to keep the selection visible");
        }
        other => panic!("expected menu, got {other:?}"),
    }
    with_ui(&mut tiny, &tiny_layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(tiny.overlays.is_empty());
    assert!(!tiny.show_cover, "last menu action (toggle cover) executed");
}

#[test]
fn settings_background_with_auto_theme_updates_resolved_theme_file() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.backgrounds_dir()).unwrap();
    image::RgbImage::from_pixel(4, 4, image::Rgb([1, 2, 3]))
        .save(paths.backgrounds_dir().join("night.png"))
        .unwrap();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    assert_eq!(model.cfg.theme, "auto");
    assert_eq!(model.theme_name, "midnight", "auto resolves to midnight on a dark terminal");
    model.set_view(BrowseView::Settings);
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let action = SettingsAction::SelectBackground("night.png".to_string());
    let rect = settings_row_rect(&model, &layout, &action);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, rect.x + 2, rect.y);
    assert_eq!(model.cfg.theme, "auto", "auto stays auto in config");
    assert_eq!(model.theme_name, "midnight");
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("night.png")
    );
    let theme_file = paths.themes_dir().join("midnight.toml");
    let text = std::fs::read_to_string(&theme_file).expect("resolved theme user file written");
    assert!(text.contains("background_image = \"night.png\""), "{text}");
    assert!(text.contains("base = \"dark\""), "{text}");
    let cfg_text = std::fs::read_to_string(paths.config_file())
        .expect("selecting a background auto-writes kitty_z to config.toml");
    let parsed_cfg = crate::config::parse_str(&cfg_text, "config.toml").unwrap();
    assert_eq!(parsed_cfg.config.theme, "auto", "auto is not rewritten to midnight");
    assert_eq!(parsed_cfg.config.graphics.kitty_z, KittyZ::On);
}

#[test]
fn settings_background_import_auto_enables_kitty_z_live_and_persists() {
    let (dir, paths) = temp_paths();
    let now = Instant::now();
    std::fs::create_dir_all(paths.config_root()).unwrap();
    std::fs::write(
        paths.config_file(),
        "# cfg header\nlang = \"en\"\n\n[graphics]\n# keep graphics\nkitty_z = \"off\" # keep kitty_z\nspectrum_style = \"bars\" # keep bars\n\n[ui]\nmouse = true # keep mouse\n",
    )
    .unwrap();
    let src = dir.path().join("wall.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]))
        .save(&src)
        .unwrap();

    let mut cfg = Config::default();
    cfg.graphics.kitty_z = KittyZ::Off;
    let mut model = build_model(Lang::En, cfg);
    model.caps.kitty = true;
    model.set_view(BrowseView::Settings);
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = kitty_engine(&Config::default(), KittyZ::Off);
    assert_eq!(ui_cover.z.state, KittyZState::Off);
    let mut client = FakeClient::new();
    assert_eq!(
        settings::footer_hint(&model).map(|(text, _)| text.contains("kitty_z")),
        Some(true),
        "kitty_z off hint before import"
    );

    // 1. A failing import must not touch config.toml or the runtime state.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let import_rect = settings_row_rect(&model, &layout, &SettingsAction::ImportBackground);
    click_at(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now,
        import_rect.x + 2,
        import_rect.y,
    );
    assert!(model.settings.edit.is_some(), "click opens the inline path input");
    let missing = dir.path().join("missing.png").to_string_lossy().into_owned();
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        for ch in missing.chars() {
            ui.on_key(key(KeyCode::Char(ch)));
        }
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(model
        .settings
        .edit
        .as_ref()
        .and_then(|edit| edit.error.as_ref())
        .is_some());
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::Off);
    assert_eq!(ui_cover.z.state, KittyZState::Off);
    assert!(
        std::fs::read_to_string(paths.config_file())
            .unwrap()
            .contains("kitty_z = \"off\""),
        "failed import must not enable kitty_z"
    );

    // 2. Replace the bad path with a valid image and confirm the import.
    let path_text = src.to_str().unwrap().to_string();
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for ch in path_text.chars() {
            ui.on_key(key(KeyCode::Char(ch)));
        }
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(model.settings.edit.is_none(), "{:?}", model.settings.edit);
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("wall.png")
    );
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On, "runtime config updated");
    assert_eq!(
        ui_cover.z.state,
        KittyZState::On,
        "z decision re-resolved from off to on"
    );
    assert!(ui_cover.z_enabled());
    assert_eq!(ui_cover.z.z(), Some(model.cfg.graphics.kitty_z_index));
    assert!(
        settings::footer_hint(&model).is_none(),
        "kitty_z hint clears after auto-enable: {:?}",
        settings::footer_hint(&model)
    );

    // config.toml gained kitty_z = "on" and kept every other key/comment.
    let text = std::fs::read_to_string(paths.config_file()).unwrap();
    for needle in [
        "# cfg header",
        "lang = \"en\"",
        "# keep graphics",
        "kitty_z = \"on\" # keep kitty_z",
        "spectrum_style = \"bars\" # keep bars",
        "mouse = true # keep mouse",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    assert_eq!(text.matches("kitty_z = ").count(), 1, "{text}");
    let parsed = crate::config::parse_str(&text, "config.toml").unwrap();
    assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On);
    assert!(parsed.config.ui.mouse);

    let toast = model
        .active_toast(now + Duration::from_millis(1))
        .expect("auto-enable info toast");
    assert_eq!(toast.kind, NoticeKind::Info);
    assert!(
        toast.message.contains("negative-z") && toast.message.contains("kitty_z"),
        "{}",
        toast.message
    );

    // Background layer becomes active without a restart and uploads below the cover.
    let spec = model.background.as_ref().unwrap();
    let mut engine = BackgroundEngine::new(
        Protocol::Kitty,
        paths.background_cache_dir(),
        paths.backgrounds_dir(),
        ui_cover.graphics.id_range().0,
        None,
    );
    let want = BackgroundWant {
        spec: Some(spec),
        cols: 80,
        rows: 24,
        cell_w: ui_cover.graphics.cell_w,
        cell_h: ui_cover.graphics.cell_h,
        z_cover: ui_cover.z.z(),
    };
    assert!(
        engine.will_show(Some(&want)),
        "imported background is active immediately"
    );
    let mut sink: Vec<u8> = Vec::new();
    let sync = engine.sync(&mut sink, Some(&want), now).unwrap();
    assert_eq!(sync.outcome, BackgroundOutcome::Placed);
    assert!(sync.bytes > 0);
    let bg_z = BackgroundEngine::background_z(ui_cover.z.z().unwrap()).unwrap();
    let output = String::from_utf8_lossy(&sink).into_owned();
    assert!(output.contains(&format!("z={bg_z}")), "background z below cover");
    assert!(!output.contains("d=A"), "never a global delete");
}

#[test]
fn settings_background_select_auto_enables_kitty_z_and_creates_config() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.backgrounds_dir()).unwrap();
    image::RgbImage::from_pixel(4, 4, image::Rgb([1, 2, 3]))
        .save(paths.backgrounds_dir().join("night.png"))
        .unwrap();
    assert!(!paths.config_file().exists());
    let now = Instant::now();
    let mut cfg = Config::default();
    cfg.graphics.kitty_z = KittyZ::Off;
    let mut model = build_model(Lang::Cn, cfg);
    model.caps.kitty = true;
    model.set_view(BrowseView::Settings);
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = kitty_engine(&Config::default(), KittyZ::Off);
    assert_eq!(ui_cover.z.state, KittyZState::Off);
    let mut client = FakeClient::new();
    assert_eq!(
        settings::footer_hint(&model).map(|(text, _)| text.contains("kitty_z")),
        Some(true)
    );

    let (_, layout) = render(&mut model, 132, 44, &cover);
    let action = SettingsAction::SelectBackground("night.png".to_string());
    let rect = settings_row_rect(&model, &layout, &action);
    click_at(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now,
        rect.x + 2,
        rect.y,
    );

    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On);
    assert_eq!(ui_cover.z.state, KittyZState::On);
    assert!(ui_cover.z_enabled());
    assert!(settings::footer_hint(&model).is_none());
    assert_eq!(model.cfg.theme, "auto", "theme stays auto");
    let text = std::fs::read_to_string(paths.config_file()).expect("minimal config created");
    assert!(text.contains("[graphics]"), "{text}");
    assert!(text.contains("kitty_z = \"on\""), "{text}");
    assert_eq!(text.matches("kitty_z = ").count(), 1, "{text}");
    let parsed = crate::config::parse_str(&text, "config.toml").unwrap();
    assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On);
    assert_eq!(parsed.config.theme, "auto");
    let theme_file = paths.themes_dir().join("midnight.toml");
    let theme_text = std::fs::read_to_string(&theme_file).unwrap();
    assert!(
        theme_text.contains("background_image = \"night.png\""),
        "{theme_text}"
    );
    let toast = model
        .active_toast(now + Duration::from_millis(1))
        .expect("Chinese auto-enable toast");
    assert_eq!(toast.kind, NoticeKind::Info);
    assert!(
        toast.message.contains("负 z") && toast.message.contains("kitty_z"),
        "{}",
        toast.message
    );
}

#[test]
fn settings_background_select_keeps_manual_kitty_z_on_untouched() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.backgrounds_dir()).unwrap();
    image::RgbImage::from_pixel(4, 4, image::Rgb([9, 8, 7]))
        .save(paths.backgrounds_dir().join("night.png"))
        .unwrap();
    std::fs::create_dir_all(paths.config_root()).unwrap();
    let manual = "# manual config\n[graphics]\nkitty_z = \"on\"  # formatted by hand\nspectrum_style = \"bars\" # keep\n\n[ui]\nmouse = true # keep mouse\n";
    std::fs::write(paths.config_file(), manual).unwrap();
    let now = Instant::now();
    let mut cfg = Config::default();
    cfg.graphics.kitty_z = KittyZ::On;
    let mut model = build_model(Lang::En, cfg);
    model.caps.kitty = true;
    model.set_view(BrowseView::Settings);
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = kitty_engine(&Config::default(), KittyZ::On);
    let mut client = FakeClient::new();
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let action = SettingsAction::SelectBackground("night.png".to_string());
    let rect = settings_row_rect(&model, &layout, &action);
    click_at(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now,
        rect.x + 2,
        rect.y,
    );
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On);
    assert!(ui_cover.z_enabled());
    assert_eq!(
        std::fs::read_to_string(paths.config_file()).unwrap(),
        manual,
        "manual kitty_z = on keeps the file byte-for-byte"
    );
    assert!(
        model.toasts.is_empty(),
        "no auto-enable toast when already on: {:?}",
        model.toasts
    );
}

#[test]
fn settings_background_select_applies_live_when_config_write_fails() {
    let (_dir, paths) = temp_paths();
    std::fs::create_dir_all(paths.backgrounds_dir()).unwrap();
    image::RgbImage::from_pixel(4, 4, image::Rgb([4, 5, 6]))
        .save(paths.backgrounds_dir().join("night.png"))
        .unwrap();
    // Make config.toml unreadable/unwritable by placing a directory there.
    std::fs::create_dir_all(paths.config_file()).unwrap();
    let now = Instant::now();
    let mut cfg = Config::default();
    cfg.graphics.kitty_z = KittyZ::Off;
    let mut model = build_model(Lang::En, cfg);
    model.caps.kitty = true;
    model.set_view(BrowseView::Settings);
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = kitty_engine(&Config::default(), KittyZ::Off);
    let mut client = FakeClient::new();
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let action = SettingsAction::SelectBackground("night.png".to_string());
    let rect = settings_row_rect(&model, &layout, &action);
    click_at(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now,
        rect.x + 2,
        rect.y,
    );

    // The config write failed, but this run still enables and activates it.
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On);
    assert_eq!(ui_cover.z.state, KittyZState::On);
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("night.png")
    );
    assert!(settings::footer_hint(&model).is_none());
    let toast = model
        .active_toast(now + Duration::from_millis(1))
        .expect("config write failure warns");
    assert_eq!(toast.kind, NoticeKind::Warning);
    assert!(
        toast.message.contains("cannot write config"),
        "{}",
        toast.message
    );
}

#[test]
fn lyrics_empty_state_is_vertically_and_horizontally_centered() {
    let mut model = build_model(Lang::En, Config::default());
    model.lyrics = crate::core::lyrics::Lyrics::empty(0);
    let (buffer, layout) = render(&mut model, 132, 44, &idle_cover());
    let lyrics = layout.lyrics.expect("lyrics column");
    let text = text_of(&buffer);
    let found_y = text
        .lines()
        .position(|line| line.contains("no local lyrics"))
        .expect("empty lyrics hint is drawn");
    let body_top = lyrics.y + 1;
    let body_bottom = lyrics.y + lyrics.height;
    assert!(found_y as u16 >= body_top && (found_y as u16) < body_bottom);
    let body_center = (body_top + body_bottom) as i32 / 2;
    assert!(
        (found_y as i32 - body_center).abs() <= 2,
        "empty lyrics must be vertically centred: y={found_y} centre={body_center} lyrics={lyrics:?}"
    );
    // Horizontally: leading and trailing empty cells inside the lyrics column
    // differ by at most one cell.
    let row: String = (lyrics.x..lyrics.x + lyrics.width)
        .map(|x| buffer[(x, found_y as u16)].symbol().to_string())
        .collect::<Vec<_>>()
        .join("");
    let needle = "- no local lyrics -";
    assert!(row.trim() == needle, "unexpected empty lyrics text: {row:?}");
    let leading = row.chars().take_while(|c| *c == ' ').count();
    let trailing = lyrics.width as usize - leading - needle.len();
    assert!(
        (leading as i32 - trailing as i32).abs() <= 1,
        "empty lyrics must be horizontally centred: leading={leading} trailing={trailing} row={row:?}"
    );
}
// ---- settings background import, paste & stage toggles --------------------

fn settings_background_model(paths: &Paths) -> Model {
    std::fs::create_dir_all(paths.themes_dir()).unwrap();
    std::fs::write(
        paths.themes_dir().join("midnight.toml"),
        "# test theme\n[meta]\nbase = \"dark\"\n",
    )
    .unwrap();
    let mut cfg = Config::default();
    cfg.theme = "midnight".to_string();
    let mut model = build_model(Lang::En, cfg);
    model.set_view(BrowseView::Settings);
    model.themes = super::app::theme_names(paths);
    model.backgrounds = settings::list_backgrounds(paths);
    settings::normalize(&mut model);
    model
}

fn open_import_input(
    model: &mut Model,
    cover: &mut CoverEngine,
    client: &mut FakeClient,
    paths: &Paths,
    now: Instant,
) -> Layout {
    let (_, layout) = render(model, 132, 44, cover);
    let rect = settings_row_rect(model, &layout, &SettingsAction::ImportBackground);
    click_at(model, &layout, cover, client, paths, now, rect.x + 2, rect.y);
    assert!(
        model.settings.edit.is_some(),
        "clicking the import row must open the path input"
    );
    layout
}

fn file_url_for(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::from("file://");
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[test]
fn background_path_normalisation_strips_wrappers_and_decodes_file_urls() {
    use super::app::{file_url_to_path, normalize_background_input};

    assert_eq!(
        normalize_background_input("  \"/Users/me/My Wallpapers/a b.png\"\n"),
        "/Users/me/My Wallpapers/a b.png"
    );
    assert_eq!(
        normalize_background_input("'~/Pictures/my bg.PNG'"),
        "~/Pictures/my bg.PNG"
    );
    assert_eq!(
        normalize_background_input("\u{60}/tmp/唯 美.png\u{60}"),
        "/tmp/唯 美.png"
    );
    assert_eq!(
        normalize_background_input("\u{201c}/tmp/curly path.png\u{201d}"),
        "/tmp/curly path.png"
    );
    assert_eq!(
        normalize_background_input("  /plain/path with spaces.png\r\n"),
        "/plain/path with spaces.png"
    );
    assert_eq!(
        normalize_background_input("file:///Users/me/My%20Wallpapers/a%20b.png"),
        "/Users/me/My Wallpapers/a b.png"
    );
    assert_eq!(
        normalize_background_input("file:///tmp/%E5%94%AF%E7%BE%8E%20bg.PNG"),
        "/tmp/唯美 bg.PNG"
    );
    assert_eq!(
        normalize_background_input("file://localhost/tmp/a%20b.png"),
        "/tmp/a b.png"
    );
    assert_eq!(
        normalize_background_input("FILE:///tmp/a%20b.png"),
        "/tmp/a b.png"
    );
    assert_eq!(
        normalize_background_input("\"file:///tmp/a%20b.png\""),
        "/tmp/a b.png"
    );
    // Mismatched wrappers are left for the filesystem lookup (and reported).
    assert_eq!(
        normalize_background_input("\"/tmp/a b.png"),
        "\"/tmp/a b.png"
    );
    assert_eq!(
        normalize_background_input("\"\" "),
        ""
    );
    assert_eq!(file_url_to_path("https://example.com/a.png"), None);
    assert_eq!(file_url_to_path("file://remote-host/tmp/a.png"), None);
}

#[test]
fn background_source_resolution_tries_cwd_backgrounds_then_home() {
    use super::app::locate_background_source;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cwd = root.join("cwd");
    let backgrounds = root.join("backgrounds");
    let home = root.join("home");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&backgrounds).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let touched = |path: &std::path::Path| std::fs::write(path, b"x").unwrap();

    // Without a cwd match, backgrounds/ is tried before home/.
    touched(&backgrounds.join("rel.png"));
    touched(&home.join("rel.png"));
    assert_eq!(
        locate_background_source("rel.png", &backgrounds, Some(&home), Some(&cwd)).unwrap(),
        backgrounds.join("rel.png")
    );
    // A cwd-relative match wins over backgrounds/.
    touched(&cwd.join("rel.png"));
    assert_eq!(
        locate_background_source("rel.png", &backgrounds, Some(&home), Some(&cwd)).unwrap(),
        cwd.join("rel.png")
    );
    // Home-relative fallback.
    touched(&home.join("only home.png"));
    assert_eq!(
        locate_background_source("only home.png", &backgrounds, Some(&home), Some(&cwd)).unwrap(),
        home.join("only home.png")
    );
    // Tilde expands against the injected home, not the process environment.
    touched(&home.join("tilde bg.png"));
    assert_eq!(
        locate_background_source("~/tilde bg.png", &backgrounds, Some(&home), Some(&cwd)).unwrap(),
        home.join("tilde bg.png")
    );
    // Missing relative path reports every candidate in order.
    let tried =
        locate_background_source("nope.png", &backgrounds, Some(&home), Some(&cwd)).unwrap_err();
    assert_eq!(
        tried,
        vec![
            cwd.join("nope.png"),
            backgrounds.join("nope.png"),
            home.join("nope.png")
        ]
    );
    // Missing absolute path reports the resolved absolute path.
    let missing = root.join("missing dir/with space.png");
    let tried = locate_background_source(
        missing.to_str().unwrap(),
        &backgrounds,
        Some(&home),
        Some(&cwd),
    )
    .unwrap_err();
    assert_eq!(tried, vec![missing]);
}

#[test]
fn settings_background_paste_preserves_spaces_and_imports_unicode_mixed_case_path() {
    let (dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = settings_background_model(&paths);
    let mut render_cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();

    let src_dir = dir.path().join("My Wallpapers 壁纸");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src = src_dir.join("WallHaven 唯美 01.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]))
        .save(&src)
        .unwrap();
    let path_text = src.to_str().unwrap().to_string();
    assert!(path_text.contains(' ') && path_text.contains('唯'));

    let layout = open_import_input(&mut model, &mut render_cover, &mut client, &paths, now);
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_paste(&format!("\"{path_text}\"\r\n"));
    });
    let expected = format!("\"{path_text}\" ");
    assert_eq!(
        model.settings.edit.as_ref().map(|e| e.text.as_str()),
        Some(expected.as_str()),
        "pasted path stays intact including spaces and quoting"
    );
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(
        model.settings.edit.is_none(),
        "import must succeed: {:?}",
        model.settings.edit
    );
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("WallHaven 唯美 01.png")
    );
    assert!(paths
        .backgrounds_dir()
        .join("WallHaven 唯美 01.png")
        .is_file());
    assert!(model.backgrounds.contains(&"WallHaven 唯美 01.png".to_string()));
    let theme_text = std::fs::read_to_string(paths.themes_dir().join("midnight.toml")).unwrap();
    assert!(
        theme_text.contains("background_image = \"WallHaven 唯美 01.png\""),
        "{theme_text}"
    );
}

#[test]
fn settings_background_import_accepts_quotes_backticks_and_file_urls() {
    let (dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = settings_background_model(&paths);
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let src_dir = dir.path().join("Quoted Wallpapers 壁纸");
    std::fs::create_dir_all(&src_dir).unwrap();

    let variants: Vec<(&str, String)> = vec![
        (
            "Quote One.png",
            format!("\"{}\"", src_dir.join("Quote One.png").display()),
        ),
        (
            "Single Two.png",
            format!("'{}'", src_dir.join("Single Two.png").display()),
        ),
        (
            "Backtick Three.png",
            format!(
                "\u{60}{}\u{60}",
                src_dir.join("Backtick Three.png").display()
            ),
        ),
        ("URL Four.png", file_url_for(&src_dir.join("URL Four.png"))),
    ];
    for (name, input) in variants {
        let src = src_dir.join(name);
        image::RgbImage::from_pixel(8, 8, image::Rgb([40, 50, 60]))
            .save(&src)
            .unwrap();
        settings::activate(&mut model, SettingsAction::ImportBackground);
        let layout = layout_for(&model, 132, 44);
        with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
            ui.on_paste(&input);
        });
        with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
            ui.on_key(key(KeyCode::Enter));
        });
        assert!(
            model.settings.edit.is_none(),
            "import {name} via {input:?} failed: {:?}",
            model.settings.edit
        );
        assert_eq!(
            model.background.as_ref().map(|b| b.image.as_str()),
            Some(name),
            "input {input:?}"
        );
        assert!(paths.backgrounds_dir().join(name).is_file(), "{name} must be copied");
        assert!(model.backgrounds.contains(&name.to_string()));
    }
}

#[test]
fn settings_background_import_relative_name_and_missing_error_shows_resolved_path() {
    let (dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = settings_background_model(&paths);
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    std::fs::create_dir_all(paths.backgrounds_dir()).unwrap();
    let existing = paths.backgrounds_dir().join("night sky 夜.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
        .save(&existing)
        .unwrap();
    let layout = layout_for(&model, 132, 44);

    // A bare file name resolves inside backgrounds/.
    settings::activate(&mut model, SettingsAction::ImportBackground);
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_paste("night sky 夜.png");
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(model.settings.edit.is_none(), "{:?}", model.settings.edit);
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("night sky 夜.png")
    );

    // Missing input reports the resolved candidate path in the error.
    settings::activate(&mut model, SettingsAction::ImportBackground);
    let missing = dir.path().join("No Such 壁纸/缺失 图.png");
    let missing_text = missing.to_string_lossy().into_owned();
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_paste(&format!("\"{missing_text}\""));
        ui.on_key(key(KeyCode::Enter));
    });
    let error = model
        .settings
        .edit
        .as_ref()
        .and_then(|edit| edit.error.clone())
        .expect("missing image error");
    assert!(error.contains("image not found"), "{error}");
    assert!(
        error.contains(&missing_text),
        "error must include the resolved path: {error}"
    );
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("night sky 夜.png"),
        "failed import keeps the previous background"
    );
}

#[test]
fn settings_background_import_real_example_path_when_present() {
    let example = std::path::Path::new(
        "/Users/fumimutsumi/Library/Application Support/WaifuX/Wallpapers/wallhaven-x8q5zz.png",
    );
    if !example.is_file() {
        eprintln!("skip real example import: {} not present", example.display());
        return;
    }
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = settings_background_model(&paths);
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let layout = layout_for(&model, 132, 44);
    let path_text = example.to_string_lossy().into_owned();
    let pasted = format!("\u{60}{path_text}\u{60}\r\n");
    let expected = format!("\u{60}{path_text}\u{60} ");

    settings::activate(&mut model, SettingsAction::ImportBackground);
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_paste(&pasted);
    });
    assert_eq!(
        model.settings.edit.as_ref().map(|e| e.text.as_str()),
        Some(expected.as_str()),
        "pasted example path keeps spaces and case"
    );
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(
        model.settings.edit.is_none(),
        "real example import failed: {:?}",
        model.settings.edit
    );
    assert_eq!(
        model.background.as_ref().map(|b| b.image.as_str()),
        Some("wallhaven-x8q5zz.png")
    );
    assert!(paths.backgrounds_dir().join("wallhaven-x8q5zz.png").is_file());
    assert!(model.backgrounds.contains(&"wallhaven-x8q5zz.png".to_string()));
}

#[test]
fn paste_routes_to_search_and_text_overlays_and_ignores_non_input_states() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let mut cover = idle_cover();
    let mut client = FakeClient::new();

    // Search box: spaces kept, newlines/tabs folded to spaces, controls dropped.
    model.start_search();
    let layout = layout_for(&model, 132, 44);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_paste("night\tdrive\r\nmix\x07");
    });
    assert_eq!(model.query, "night drive mix");
    assert!(model.searching);
    model.clear_filter();

    // Palette query.
    model.open_overlay(
        Overlay::Palette {
            query: String::new(),
            sel: 3,
            category: 1,
            scroll: 2,
        },
        now,
    );
    let layout = layout_for(&model, 132, 44);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_paste("warm\nlight");
    });
    match model.overlays.top() {
        Some(Overlay::Palette {
            query,
            sel,
            category,
            scroll,
        }) => {
            assert_eq!(query, "warm light");
            assert_eq!((*sel, *category, *scroll), (0, 1, 0));
        }
        other => panic!("palette overlay expected, got {other:?}"),
    }
    model.close_overlay(now);

    // Playlist save name.
    model.open_overlay(
        Overlay::PlaylistSave {
            name: "best ".to_string(),
            from_library: false,
            error: Some("old".to_string()),
            exists: true,
        },
        now,
    );
    let layout = layout_for(&model, 132, 44);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_paste("of 2026");
    });
    match model.overlays.top() {
        Some(Overlay::PlaylistSave {
            name,
            error,
            exists,
            ..
        }) => {
            assert_eq!(name, "best of 2026");
            assert!(error.is_none() && !*exists);
        }
        other => panic!("playlist save overlay expected, got {other:?}"),
    }
    model.close_overlay(now);

    // Open-dir input.
    model.open_overlay(
        Overlay::OpenDir {
            input: String::new(),
            error: None,
            candidates: Vec::new(),
            sel: 0,
            scroll: 0,
        },
        now,
    );
    let layout = layout_for(&model, 132, 44);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_paste("/Music/Library A");
    });
    match model.overlays.top() {
        Some(Overlay::OpenDir { input, .. }) => assert_eq!(input, "/Music/Library A"),
        other => panic!("open dir overlay expected, got {other:?}"),
    }
    model.close_overlay(now);

    // Non-input state: paste is ignored without crashing or mutating state.
    let layout = layout_for(&model, 132, 44);
    let dirty_before = model.dirty;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_paste("c z y \x1bc\x1b[200~garbage");
    });
    assert_eq!(model.query, "");
    assert_eq!(model.view, BrowseView::All);
    assert_eq!(model.dirty, dirty_before);
    assert!(model.overlays.is_empty());
    assert!(client.requests.is_empty());
}

#[test]
fn settings_view_czy_toggle_stage_visibility_and_typing_stays_in_input() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let mut cfg = Config::default();
    cfg.graphics.cover = true;
    cfg.graphics.cover_min_width = 8;
    cfg.graphics.cover_min_height = 4;
    cfg.graphics.spectrum = true;
    cfg.lyrics.enabled = true;
    let mut model = build_model(Lang::En, cfg);
    model.set_view(BrowseView::Settings);
    model.background = Some(theme::BackgroundSpec::new("kept.png".to_string()));
    settings::normalize(&mut model);
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    assert!(model.show_cover && model.show_spectrum && model.show_lyrics);

    // c / z / y toggle cover, spectrum and lyrics while Settings is open.
    let layout = layout_for(&model, 132, 44);
    assert!(layout.cover.is_some(), "cover reserved before toggle");
    assert!(layout.spectrum.is_some(), "spectrum reserved before toggle");
    assert!(layout.lyrics.is_some(), "lyrics reserved before toggle");
    assert!(layout.queue.is_none() && layout.queue_bar.is_none(), "settings hides queue");

    model.dirty = false;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('c')));
    });
    assert!(!model.show_cover, "c hides the cover from Settings");
    assert!(model.dirty, "toggle marks the model dirty");
    assert!(client.requests.is_empty(), "toggles must not send RPCs");
    let layout = layout_for(&model, 132, 44);
    assert!(layout.cover.is_none(), "cover geometry removed");
    assert!(layout.stage.is_some());
    assert!(layout.queue.is_none() && layout.queue_bar.is_none());
    assert_eq!(model.background.as_ref().map(|b| b.image.as_str()), Some("kept.png"));

    model.dirty = false;
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('z')));
    });
    assert!(!model.show_spectrum, "z hides the spectrum from Settings");
    assert!(model.dirty);
    let layout = layout_for(&model, 132, 44);
    assert!(layout.spectrum.is_none(), "spectrum geometry removed");

    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('y')));
    });
    assert!(!model.show_lyrics, "y hides the lyrics column from Settings");
    let layout = layout_for(&model, 132, 44);
    assert!(layout.lyrics.is_none(), "lyrics geometry removed");
    // With cover/spectrum/lyrics hidden, the info block is re-centred.
    let stage = layout.stage.expect("stage");
    let info = layout.info.expect("info block");
    let left = info.x.saturating_sub(stage.x);
    let right = (stage.x + stage.width).saturating_sub(info.x + info.width);
    assert!(
        left.abs_diff(right) <= 1,
        "info block must re-centre: left={left} right={right} info={info:?} stage={stage:?}"
    );

    // Pressing each key again restores the stage.
    for ch in ['c', 'z', 'y'] {
        with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_key(key(KeyCode::Char(ch)));
        });
    }
    assert!(model.show_cover && model.show_spectrum && model.show_lyrics);
    let layout = layout_for(&model, 132, 44);
    assert!(layout.cover.is_some(), "cover geometry restored");
    assert!(layout.spectrum.is_some(), "spectrum geometry restored");
    assert!(layout.lyrics.is_some(), "lyrics geometry restored");
    assert_eq!(model.background.as_ref().map(|b| b.image.as_str()), Some("kept.png"));
    assert!(client.requests.is_empty());

    // While the import path input is active, c / z / y belong to the text field.
    settings::activate(&mut model, SettingsAction::ImportBackground);
    let layout = layout_for(&model, 132, 44);
    let before = (model.show_cover, model.show_spectrum, model.show_lyrics);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        for ch in "c z y".chars() {
            ui.on_key(key(KeyCode::Char(ch)));
        }
    });
    assert_eq!(
        model.settings.edit.as_ref().map(|e| e.text.as_str()),
        Some("c z y"),
        "characters must be typed into the path input"
    );
    assert_eq!(
        (model.show_cover, model.show_spectrum, model.show_lyrics),
        before,
        "text entry must not toggle stage visibility"
    );
    assert!(client.requests.is_empty());
    model.settings.edit = None;

    // The quick menu entries still reach the same actions from Settings.
    for action in [MenuAction::ToggleCover, MenuAction::ToggleLyrics] {
        let sel = MenuAction::ALL
            .iter()
            .position(|entry| *entry == action)
            .unwrap();
        let before = (model.show_cover, model.show_lyrics);
        model.open_overlay(Overlay::Menu { sel, scroll: 0 }, now);
        let layout = layout_for(&model, 132, 44);
        with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_key(key(KeyCode::Enter));
        });
        assert_eq!(model.view, BrowseView::Settings, "menu action keeps Settings open");
        assert!(model.overlays.is_empty(), "menu closes after activation");
        match action {
            MenuAction::ToggleCover => assert_ne!(model.show_cover, before.0),
            MenuAction::ToggleLyrics => assert_ne!(model.show_lyrics, before.1),
            _ => unreachable!(),
        }
        // Restore via the same menu entry.
        model.open_overlay(Overlay::Menu { sel, scroll: 0 }, now);
        let layout = layout_for(&model, 132, 44);
        with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
            ui.on_key(key(KeyCode::Enter));
        });
        assert_eq!((model.show_cover, model.show_lyrics), before);
    }
}

// ---- file picker ----------------------------------------------------------

fn picker_png_file(path: &std::path::Path, width: u32, height: u32) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    image::RgbImage::from_pixel(width, height, image::Rgb([180, 90, 40]))
        .save(path)
        .unwrap();
}

fn picker_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("alpha music")).unwrap();
    std::fs::create_dir_all(root.join("Beta Music/inner")).unwrap();
    std::fs::create_dir_all(root.join(".hidden dir")).unwrap();
    picker_png_file(&root.join("Zeta.PNG"), 16, 8);
    picker_png_file(&root.join("beta 图片 01.jpg"), 8, 8);
    picker_png_file(&root.join(".secret.webp"), 4, 4);
    std::fs::write(root.join("song.mp3"), b"mp3").unwrap();
    std::fs::write(root.join("notes.txt"), b"hello").unwrap();
    std::fs::write(
        root.join("a very long image file name that should truncate nicely on narrow terminals.png"),
        b"not really a png",
    )
    .unwrap();
    (dir, root)
}

fn picker_rect_for(model: &Model, layout: &Layout, now: Instant) -> Rect {
    let area = layout.overlay_area();
    let overlay = model.overlays.top().expect("overlay");
    overlay_draw::placed_rect(model, overlay, area, now)
}

fn picker_geom(model: &Model, layout: &Layout, now: Instant) -> file_picker::PickerGeometry {
    let rect = picker_rect_for(model, layout, now);
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => file_picker::geometry(rect, state, model.lang),
        other => panic!("picker overlay expected, got {other:?}"),
    }
}

fn picker_row_pos(
    model: &Model,
    layout: &Layout,
    now: Instant,
    index: usize,
) -> Option<(u16, u16)> {
    let geom = picker_geom(model, layout, now);
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            let visible = geom.list.height as usize;
            let start = file_picker::selection_window(
                state.scroll,
                state.sel,
                visible,
                state.entries.len(),
            );
            if visible == 0 || index < start || index >= start + visible {
                return None;
            }
            Some((geom.list.x + 2, geom.list.y + (index - start) as u16))
        }
        _ => None,
    }
}

fn picker_double_click(
    model: &mut Model,
    layout: &Layout,
    cover: &mut CoverEngine,
    client: &mut FakeClient,
    paths: &Paths,
    at: Instant,
    x: u16,
    y: u16,
) {
    with_ui(model, layout, cover, client, paths, at, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    });
    with_ui(
        model,
        layout,
        cover,
        client,
        paths,
        at + Duration::from_millis(120),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        },
    );
}

#[test]
fn file_picker_sorts_dirs_first_hides_dotfiles_and_filters_linearly() {
    let (_dir, root) = picker_fixture();
    let mut picker = FilePicker::new(PickerMode::Image, &root, Lang::En);
    assert_eq!(picker.cwd, root);
    let names: Vec<&str> = picker.entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "..",
            "alpha music",
            "Beta Music",
            "a very long image file name that should truncate nicely on narrow terminals.png",
            "beta 图片 01.jpg",
            "notes.txt",
            "song.mp3",
            "Zeta.PNG",
        ],
        "parent row, directories first, case-insensitive name order, hidden skipped"
    );
    assert_eq!(picker.entries[0].kind, file_picker::EntryKind::Parent);
    assert_eq!(picker.entries[1].kind, file_picker::EntryKind::Dir);
    assert_eq!(picker.entries[4].kind, file_picker::EntryKind::Image);
    assert_eq!(picker.entries[5].kind, file_picker::EntryKind::File);
    assert_eq!(picker.entries[6].kind, file_picker::EntryKind::Audio);
    assert_eq!(picker.sel, 1, "first real child is selected by default");

    picker.toggle_hidden(Lang::En);
    let names: Vec<&str> = picker.entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names[1], ".hidden dir", "hidden dir sorts first among dirs");
    assert!(names.contains(&".secret.webp"));
    picker.toggle_hidden(Lang::En);
    assert!(!picker
        .entries
        .iter()
        .any(|entry| entry.kind != file_picker::EntryKind::Parent && entry.name.starts_with('.')));

    picker.begin_filter_input();
    picker.filter.insert_str("PNG");
    picker.apply_filter(Lang::En);
    let names: Vec<&str> = picker.entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "..",
            "a very long image file name that should truncate nicely on narrow terminals.png",
            "Zeta.PNG",
        ],
        "case-insensitive filter keeps the parent row"
    );
    assert_eq!(picker.sel, 1);

    picker.filter.clear();
    picker.filter.insert_str("图片");
    picker.apply_filter(Lang::En);
    let names: Vec<&str> = picker.entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["..", "beta 图片 01.jpg"]);

    picker.filter.clear();
    picker.filter.insert_str("no-such-entry");
    picker.apply_filter(Lang::En);
    assert_eq!(picker.entries.len(), 1);
    assert_eq!(picker.entries[0].kind, file_picker::EntryKind::Parent);
    assert_eq!(picker.sel, 0);

    picker.clear_filter(Lang::En);
    assert_eq!(picker.entries.len(), 8);
}

#[test]
fn file_picker_path_resolution_accepts_tilde_quotes_urls_and_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let cwd = home.join("cwd");
    let backgrounds = home.join("backgrounds");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&backgrounds).unwrap();
    let target_dir = home.join("My Pics 壁纸");
    std::fs::create_dir_all(&target_dir).unwrap();
    let target = target_dir.join("photo one.png");
    std::fs::write(&target, b"x").unwrap();

    // ~/ expansion uses the injected home (never the process environment).
    assert_eq!(
        file_picker::resolve_path_input("~/My Pics 壁纸/photo one.png", Some(&home), &cwd, &backgrounds),
        Some(target.clone())
    );
    // Paired quotes + spaces.
    let quoted = format!("\"{}\"", target.display());
    assert_eq!(
        file_picker::resolve_path_input(&quoted, Some(&home), &cwd, &backgrounds),
        Some(target.clone())
    );
    // file:// URL with percent-encoded spaces.
    let url = format!("file://{}", target.display().to_string().replace(' ', "%20"));
    assert_eq!(
        file_picker::resolve_path_input(&url, Some(&home), &cwd, &backgrounds),
        Some(target.clone())
    );
    // Relative to the current picker folder.
    let rel = cwd.join("rel image.png");
    std::fs::write(&rel, b"x").unwrap();
    assert_eq!(
        file_picker::resolve_path_input("rel image.png", None, &cwd, &backgrounds),
        Some(rel)
    );
    // Relative fallback to backgrounds/.
    let bg_file = backgrounds.join("bg name.jpg");
    std::fs::write(&bg_file, b"x").unwrap();
    assert_eq!(
        file_picker::resolve_path_input("bg name.jpg", None, &cwd, &backgrounds),
        Some(bg_file)
    );
    assert_eq!(
        file_picker::resolve_path_input("   ", None, &cwd, &backgrounds),
        None
    );
}

#[test]
fn file_picker_overlay_is_modal_and_takes_text_only_while_editing() {
    let (_dir, root) = picker_fixture();
    let mut picker = FilePicker::new(PickerMode::Folder, &root, Lang::En);
    let overlay = Overlay::FilePicker(picker.clone());
    assert_eq!(overlay.kind(), OverlayKind::Modal);
    assert!(overlay.wants_scrim());
    assert!(!overlay.takes_text(), "list focus leaves keys to the picker");
    picker.begin_filter_input();
    assert!(Overlay::FilePicker(picker.clone()).takes_text());
    picker.begin_path_input();
    assert!(Overlay::FilePicker(picker).takes_text());
}

#[test]
fn file_picker_initial_dir_prefers_backgrounds_root_and_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let backgrounds = home.join("backgrounds");
    let root = home.join("music");
    let last = home.join("last");
    std::fs::create_dir_all(&root).unwrap();
    let roots = vec![root.to_string_lossy().into_owned()];

    assert_eq!(
        file_picker::initial_dir(
            PickerMode::Image,
            &backgrounds,
            &roots,
            Some(&last),
            Some(&home)
        ),
        home,
        "missing backgrounds and last falls back to home"
    );
    std::fs::create_dir_all(&backgrounds).unwrap();
    assert_eq!(
        file_picker::initial_dir(
            PickerMode::Image,
            &backgrounds,
            &roots,
            Some(&last),
            Some(&home)
        ),
        backgrounds,
        "backgrounds/ wins for image mode"
    );
    std::fs::create_dir_all(&last).unwrap();
    let missing_bg = home.join("missing-bg");
    assert_eq!(
        file_picker::initial_dir(
            PickerMode::Image,
            &missing_bg,
            &roots,
            Some(&last),
            Some(&home)
        ),
        last,
        "last folder is used when backgrounds is unavailable"
    );
    assert_eq!(
        file_picker::initial_dir(
            PickerMode::Folder,
            &backgrounds,
            &roots,
            Some(&last),
            Some(&home)
        ),
        root,
        "folder mode prefers the current library root"
    );
    assert_eq!(
        file_picker::initial_dir(
            PickerMode::Folder,
            &backgrounds,
            &[],
            Some(&last),
            Some(&home)
        ),
        home
    );

    let quick = file_picker::quick_locations(
        Lang::En,
        PickerMode::Image,
        &backgrounds,
        &roots,
        Some(&home),
    );
    let labels: Vec<&str> = quick.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.iter().any(|label| label.contains("Home")));
    assert!(labels.contains(&"backgrounds/"));
    assert!(labels.iter().any(|label| label.contains("Library")));
    assert!(labels.iter().any(|label| label.contains("Root")));
}

#[test]
fn folder_picker_keys_enter_parent_filter_hidden_and_escape_layers() {
    let (_dir, root) = picker_fixture();
    let (_tdir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.library.roots = vec![root.to_string_lossy().into_owned()];
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let layout = layout_for(&model, 132, 44);

    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.mode, PickerMode::Folder, "Ctrl+O opens folder mode");
            assert_eq!(state.cwd, root);
            assert_eq!(state.entries[state.sel].name, "alpha music");
        }
        other => panic!("folder picker expected: {other:?}"),
    }

    // Movement keys: Down/j, Up/k, Home/g, End/G, PageDown/d, PageUp/u.
    let visible = picker_geom(&model, &layout, now).list.height as usize;
    assert!(visible >= 3);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Char('j')));
        ui.on_key(key(KeyCode::Up));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert_eq!(state.entries[state.sel].name, "Beta Music"),
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::End));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert_eq!(state.sel, state.entries.len() - 1),
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('g')));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert_eq!(state.sel, 0, "g jumps to the .. row"),
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('G')));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert_eq!(state.sel, state.entries.len() - 1),
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::PageUp));
    });
    let after_pageup = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => state.sel,
        _ => unreachable!(),
    };
    assert!(after_pageup < 7, "PageUp moved up from the last row: {after_pageup}");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::PageDown));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert_eq!(state.sel, 7, "PageDown clamps to the last row"),
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('g')));
        ui.on_key(key(KeyCode::Down));
    });

    // Enter / l / Right on a directory enters it; h / Backspace / Left goes up
    // and re-selects the folder we came from.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root.join("alpha music"));
            assert_eq!(state.entries.len(), 1, "empty folder only shows ..");
            assert_eq!(state.sel, 0);
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('h')));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root);
            assert_eq!(state.entries[state.sel].name, "alpha music");
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Char('l')));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root.join("Beta Music"));
            assert_eq!(state.entries[state.sel].name, "inner");
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Right));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root.join("Beta Music").join("inner"));
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Backspace));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root.join("Beta Music"));
            assert_eq!(state.entries[state.sel].name, "inner");
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Left));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root);
            assert_eq!(state.entries[state.sel].name, "Beta Music");
        }
        _ => unreachable!(),
    }

    // "." toggles hidden files and keeps the selected row when it survives.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('.')));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert!(state.show_hidden);
            assert!(state.entries.iter().any(|entry| entry.name == ".hidden dir"));
            assert_eq!(state.entries[state.sel].name, "Beta Music");
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('.')));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert!(!state.show_hidden);
            assert!(!state
                .entries
                .iter()
                .any(|entry| entry.kind != file_picker::EntryKind::Parent && entry.name.starts_with('.')));
        }
        _ => unreachable!(),
    }

    // "/" opens the filter input; typing filters live; Esc clears and exits.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('/')));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(state)) if state.input == PickerInput::Filter));
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        for ch in "beta".chars() {
            ui.on_key(key(KeyCode::Char(ch)));
        }
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            let names: Vec<&str> = state.entries.iter().map(|entry| entry.name.as_str()).collect();
            assert_eq!(names, vec!["..", "Beta Music", "beta 图片 01.jpg"]);
            assert_eq!(state.entries[state.sel].name, "Beta Music");
        }
        _ => unreachable!(),
    }
    // Esc inside the filter input clears the filter and exits the input.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Esc));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.input, PickerInput::None);
            assert!(state.filter.text.is_empty(), "Esc inside filter clears it");
            assert_eq!(state.entries.len(), 8);
        }
        other => panic!("first Esc must not close the picker: {other:?}"),
    }
    // Committing a filter and entering a folder clears it for the new folder.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('/')));
        for ch in "beta".chars() {
            ui.on_key(key(KeyCode::Char(ch)));
        }
        ui.on_key(key(KeyCode::Enter));
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, root.join("Beta Music"));
            assert!(state.filter.text.is_empty(), "filter does not leak into the next folder");
            assert_eq!(state.entries.len(), 2, ".. + inner");
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('h')));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(state)) if state.cwd == root && state.entries.len() == 8));
    // Filter paste + Enter commits the filter, then Esc clears, Esc closes.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char('/')));
        ui.on_paste("zzz");
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.input, PickerInput::None);
            assert_eq!(state.filter.text, "zzz");
            assert_eq!(state.entries.len(), 1, "no match leaves only ..");
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Esc));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(state)) if state.filter.text.is_empty() && state.entries.len() == 8));
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Esc));
    });
    assert!(model.overlays.is_empty(), "second Esc closes the picker");
    assert!(client.requests.is_empty(), "browsing sends no RPCs");
    assert!(model.show_cover && model.show_spectrum && model.show_lyrics, "stage toggles stay untouched");

    // The header quick-menu entry routes to the same folder picker.
    let sel = MenuAction::ALL
        .iter()
        .position(|action| *action == MenuAction::OpenDir)
        .unwrap();
    model.open_overlay(Overlay::Menu { sel, scroll: 0 }, now);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.mode, PickerMode::Folder);
            assert_eq!(state.cwd, root);
        }
        other => panic!("menu OpenDir must open the folder picker: {other:?}"),
    }
}

#[test]
fn file_picker_symlink_cycles_and_unreadable_folders_do_not_crash() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let loop_dir = root.join("loop");
    std::fs::create_dir_all(&loop_dir).unwrap();
    picker_png_file(&root.join("keep.png"), 4, 4);
    std::os::unix::fs::symlink(&loop_dir, loop_dir.join("self_link")).unwrap();
    std::os::unix::fs::symlink(root.join("missing-target"), root.join("dangling.png")).unwrap();
    // Dangling symlink: listed as a plain file by extension, metadata ignored.
    let listing = FilePicker::new(PickerMode::Folder, &root, Lang::En);
    let dangling = listing
        .entries
        .iter()
        .find(|entry| entry.name == "dangling.png")
        .expect("dangling link listed");
    assert_eq!(dangling.kind, file_picker::EntryKind::Image);
    assert!(dangling.is_symlink);
    assert_eq!(dangling.size, 0);

    // Entering the self-referencing directory link canonicalises to loop_dir:
    // the path never grows and the picker cannot loop.
    let mut picker = FilePicker::new(PickerMode::Folder, &loop_dir, Lang::En);
    let self_index = picker
        .entries
        .iter()
        .position(|entry| entry.name == "self_link")
        .expect("symlinked dir listed");
    let link = &picker.entries[self_index];
    assert_eq!(link.kind, file_picker::EntryKind::Dir);
    assert!(link.is_symlink);
    picker.set_sel(self_index, 10, Lang::En);
    let _ = picker.enter_or_confirm(Lang::En);
    assert_eq!(picker.cwd, loop_dir);
    assert!(picker.error.is_none());
    assert!(picker.entries.iter().any(|entry| entry.name == "self_link"));
    // Going up from a symlink target stays on canonical paths.
    picker.go_parent(Lang::En);
    assert_eq!(picker.cwd, root);

    // Missing folder: error recorded, previous folder/rows retained.
    let before = picker.entries.clone();
    let missing = root.join("no-such-folder");
    assert!(!picker.load_dir(&missing, Lang::En, None));
    assert!(picker
        .error
        .as_deref()
        .unwrap_or("")
        .contains("cannot open folder"));
    assert!(picker.error.as_deref().unwrap_or("").contains("no-such-folder"));
    assert_eq!(picker.cwd, root);
    assert_eq!(picker.entries, before);

    // Unreadable folder (permission error captured). When the test user can
    // bypass permissions (e.g. root), only the error path is exercised.
    let locked = root.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("inside.txt"), b"x").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = std::fs::read_dir(&locked).is_err();
    let ok = picker.load_dir(&locked, Lang::En, None);
    if denied {
        assert!(!ok, "unreadable folder must fail cleanly");
        assert!(
            picker.error.as_deref().unwrap_or("").contains("cannot read folder"),
            "{:?}",
            picker.error
        );
        assert_eq!(picker.cwd, root, "failed read keeps the current folder");
        assert_eq!(picker.entries, before, "previous listing stays usable");
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn folder_picker_ctrl_l_path_paste_errors_and_confirm_updates_library() {
    let (_dir, root) = picker_fixture();
    let (_tdir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.library.roots = vec![root.to_string_lossy().into_owned()];
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let layout = layout_for(&model, 132, 44);
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.run_action("open_dir");
    });

    let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
    let inner = root.join("Beta Music").join("inner");
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(ctrl_l);
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(state)) if state.input == PickerInput::Path));
    // Bracketed paste keeps spaces/quotes and folds the newlines into one line.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_paste(&format!("\"{}\"\r\n", inner.display()));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.path.text, format!("\"{}\" ", inner.display()));
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, inner);
            assert_eq!(state.input, PickerInput::None);
        }
        other => panic!("path jump must keep the picker open: {other:?}"),
    }

    // Missing target: error shown, current folder stays usable, input stays open.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(ctrl_l);
        ui.on_paste(&root.join("missing folder 不存在").display().to_string());
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            let error = state.error.clone().expect("missing path error");
            assert!(error.contains("path not found"), "{error}");
            assert!(error.contains("missing folder 不存在"), "{error}");
            assert_eq!(state.cwd, inner);
            assert_eq!(state.entries.len(), 1, "previous listing remains browsable");
            assert_eq!(state.input, PickerInput::Path);
        }
        _ => unreachable!(),
    }
    // Esc cancels the input (clears the error) but keeps the overlay open.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Esc));
    });
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(state)) if state.input == PickerInput::None && state.error.is_none()));

    // A file path is rejected in folder mode.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(ctrl_l);
        ui.on_paste(&root.join("notes.txt").display().to_string());
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert!(
                state.error.as_deref().unwrap_or("").contains("not a folder"),
                "{:?}",
                state.error
            );
            assert_eq!(state.cwd, inner);
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Esc));
    });

    // Space confirms the current folder -> SetLibraryRoots, close, refresh flag.
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Char(' ')));
    });
    assert!(model.overlays.is_empty(), "confirming closes the picker");
    assert!(
        client.has(|command| matches!(
            command,
            RpcCommand::SetLibraryRoots { paths } if *paths == vec![inner.to_string_lossy().into_owned()]
        )),
        "{:?}",
        client.requests
    );
    assert!(model.pending_library_refresh, "library list refresh requested");
    assert_eq!(model.file_picker_last_dir.as_deref(), Some(inner.as_path()));
    assert!(
        model.toasts.iter().any(|toast| toast.message.contains("library folders updated")),
        "{:?}",
        model.toasts
    );
}

#[test]
fn image_picker_from_settings_imports_png_via_double_click_and_enables_kitty_z() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let bg = paths.backgrounds_dir();
    let pics = bg.join("pics");
    let image_path = pics.join("My Wall 壁纸.png");
    picker_png_file(&image_path, 12, 8);
    std::fs::write(bg.join("readme.txt"), b"read me").unwrap();
    std::fs::create_dir_all(paths.config_root()).unwrap();
    std::fs::write(
        paths.config_file(),
        "lang = \"en\"\n\n[graphics]\nkitty_z = \"off\" # keep\n",
    )
    .unwrap();
    let mut model = settings_background_model(&paths);
    model.cfg.graphics.kitty_z = KittyZ::Off;
    model.caps.kitty = true;
    model.backgrounds = settings::list_backgrounds(&paths);
    settings::normalize(&mut model);
    let cover = idle_cover();
    let mut ui_cover = kitty_engine(&Config::default(), KittyZ::Off);
    let mut client = FakeClient::new();

    // Both entry rows exist: picker primary + manual path fallback.
    let lines = settings::lines(&model);
    assert!(lines
        .iter()
        .any(|line| line.action == Some(SettingsAction::PickBackground)));
    assert!(lines
        .iter()
        .any(|line| line.action == Some(SettingsAction::ImportBackground)));

    // Clicking "import image…" opens the image picker rooted at backgrounds/.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let row = settings_row_rect(&model, &layout, &SettingsAction::PickBackground);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, row.x + 2, row.y);
    let rect = picker_rect_for(&model, &layout, now);
    let lang = model.lang;
    let names = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.mode, PickerMode::Image);
            assert_eq!(state.cwd, bg.canonicalize().unwrap());
            let geom = file_picker::geometry(rect, state, lang);
            assert!(geom.sidebar.is_some() && geom.preview.is_some());
            state.entries.iter().map(|entry| entry.name.clone()).collect::<Vec<_>>()
        }
        other => panic!("picker expected: {other:?}"),
    };
    assert_eq!(names, vec!["..", "pics", "readme.txt"]);

    // Render check: title, preview of the selected folder, folder stats.
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    let text = text_of(&buffer);
    assert!(text.contains("Choose background image"), "{text}");
    assert!(text.contains("Preview") && text.contains("pics"), "{text}");
    assert!(text.contains("folders"), "folder stats in preview: {text}");

    // Selecting readme.txt and pressing Enter refuses the import; preview warns.
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Down));
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.entries[state.sel].name, "readme.txt");
            let error = state.error.clone().expect("non-image must be rejected");
            assert!(error.contains("supported formats"), "{error}");
        }
        other => panic!("picker must stay open: {other:?}"),
    }
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    assert!(text_of(&buffer).contains("only png"), "non-image preview warning: {}", text_of(&buffer));
    // The primary button is disabled while a non-image is highlighted.
    let rect = picker_rect_for(&model, &layout, now);
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            let geom = file_picker::geometry(rect, state, lang);
            let buttons = file_picker::hint_buttons(&geom, state, lang);
            let primary = buttons
                .iter()
                .find(|button| button.action == file_picker::PickerButton::Primary)
                .expect("primary button");
            assert!(!primary.enabled, "non-image disables the import button");
        }
        _ => unreachable!(),
    }

    // Double-clicking readme.txt also refuses; double-clicking the folder enters.
    let (rx, ry) = picker_row_pos(&model, &layout, now, 2).expect("readme row");
    picker_double_click(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_millis(500),
        rx,
        ry,
    );
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(_))), "non-image double-click must not close");
    let (px, py) = picker_row_pos(&model, &layout, now, 1).expect("pics row");
    picker_double_click(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(2),
        px,
        py,
    );
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, pics.canonicalize().unwrap());
            assert_eq!(state.entries[state.sel].name, "My Wall 壁纸.png");
            let preview = state.preview.clone().expect("image preview");
            assert_eq!(preview.image_dims, Some((12, 8)));
            let pixels = preview.pixels.as_ref().expect("decoded preview pixels");
            assert!(pixels.width <= 18 && pixels.height % 2 == 0 && !pixels.data.is_empty());
            assert_eq!(file_picker::hit(rect, state, lang, 0, 0), PickerHit::Outside);
            let geom = file_picker::geometry(rect, state, lang);
            let buttons = file_picker::hint_buttons(&geom, state, lang);
            let primary = buttons
                .iter()
                .find(|button| button.action == file_picker::PickerButton::Primary)
                .expect("primary button");
            assert!(primary.enabled, "image enables the import button");
        }
        other => panic!("folder should be entered: {other:?}"),
    }
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    let text = text_of(&buffer);
    assert!(text.contains("12×8"), "image dims in preview: {text}");
    let geom = picker_geom(&model, &layout, now + Duration::from_secs(2));
    let preview_rect = geom.preview.expect("preview pane");
    let mut saw_half_block = false;
    for y in preview_rect.y..preview_rect.y + preview_rect.height {
        for x in preview_rect.x..preview_rect.x + preview_rect.width {
            let cell = &buffer[(x, y)];
            if cell.symbol() == "\u{2580}" && cell.bg != Color::Reset {
                saw_half_block = true;
            }
        }
    }
    assert!(saw_half_block, "half-block pixel preview should be painted:\n{text}");

    // Double-click the PNG: copies into backgrounds/, applies live, writes the
    // theme + kitty_z, closes the picker and refreshes the settings list.
    let (ix, iy) = picker_row_pos(&model, &layout, now + Duration::from_secs(2), 1).expect("image row");
    picker_double_click(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(4),
        ix,
        iy,
    );
    assert!(model.overlays.is_empty(), "import closes the picker");
    assert_eq!(
        model.background.as_ref().map(|spec| spec.image.as_str()),
        Some("My Wall 壁纸.png")
    );
    assert!(paths.backgrounds_dir().join("My Wall 壁纸.png").is_file());
    assert!(model.backgrounds.contains(&"My Wall 壁纸.png".to_string()));
    assert_eq!(model.theme_name, "midnight");
    let theme_text = std::fs::read_to_string(paths.themes_dir().join("midnight.toml")).unwrap();
    assert!(theme_text.contains("background_image = \"My Wall 壁纸.png\""), "{theme_text}");
    assert_eq!(model.cfg.graphics.kitty_z, KittyZ::On, "kitty_z auto-enabled");
    assert_eq!(ui_cover.z.state, KittyZState::On);
    assert!(ui_cover.z_enabled());
    let cfg_text = std::fs::read_to_string(paths.config_file()).unwrap();
    let parsed = crate::config::parse_str(&cfg_text, "config.toml").unwrap();
    assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On, "{cfg_text}");
    assert!(cfg_text.contains("# keep"), "unrelated comments kept: {cfg_text}");
    assert!(model.settings.edit.is_none());

    // Manual path row still opens the inline input (kept as fallback).
    let (_, layout2) = render(&mut model, 132, 44, &cover);
    let manual = settings_row_rect(&model, &layout2, &SettingsAction::ImportBackground);
    click_at(
        &mut model,
        &layout2,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(6),
        manual.x + 2,
        manual.y,
    );
    assert!(model.settings.edit.is_some(), "manual path fallback still opens its input");
}

#[test]
fn file_picker_preview_handles_corrupt_images_without_crashing() {
    let (_dir, root) = picker_fixture();
    let cover = idle_cover();
    let mut model = build_model(Lang::En, Config::default());
    let mut picker = FilePicker::new(PickerMode::Image, &root, Lang::En);
    let corrupt = root.join("a very long image file name that should truncate nicely on narrow terminals.png");
    let index = picker.entries.iter().position(|entry| entry.path == corrupt).unwrap();
    picker.set_sel(index, 20, Lang::En);
    let preview = picker.preview.clone().expect("corrupt preview");
    assert_eq!(preview.kind, file_picker::EntryKind::Image);
    assert!(preview.pixels.is_none());
    assert!(
        preview.note.as_deref().unwrap_or("").contains("preview unavailable"),
        "{:?}",
        preview.note
    );
    model.open_overlay(Overlay::FilePicker(picker), Instant::now());
    let (buffer, _) = render(&mut model, 132, 44, &cover);
    let text = text_of(&buffer);
    assert!(text.contains("preview unavailable"), "{text}");
    assert!(text.contains("a very long image"), "preview title shown: {text}");
    assert!(text.contains("Image"), "image kind line shown: {text}");
}

#[test]
fn image_picker_ctrl_l_accepts_quoted_paths_and_file_urls() {
    let (_dir, paths) = temp_paths();
    let now = Instant::now();
    let bg = paths.backgrounds_dir();
    std::fs::create_dir_all(&bg).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let source_dir = outside.path().join("My Wallpapers 壁纸");
    let quoted_img = source_dir.join("Quoted One.png");
    let url_img = source_dir.join("URL Two.png");
    picker_png_file(&quoted_img, 6, 4);
    picker_png_file(&url_img, 8, 4);
    let mut model = settings_background_model(&paths);
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();

    // First import: Ctrl+L + paste a quoted absolute path with spaces + Enter.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let row = settings_row_rect(&model, &layout, &SettingsAction::PickBackground);
    click_at(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, row.x + 2, row.y);
    let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(ctrl_l);
        ui.on_paste(&format!("\"{}\"\r\n", quoted_img.display()));
        ui.on_key(key(KeyCode::Enter));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, source_dir.canonicalize().unwrap());
            assert_eq!(state.entries[state.sel].name, "Quoted One.png");
            assert_eq!(state.input, PickerInput::None, "path jump selects the file");
        }
        other => panic!("picker must stay open after jumping to a file: {other:?}"),
    }
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::Enter));
    });
    assert!(model.overlays.is_empty(), "Enter on the selected image imports and closes");
    assert_eq!(
        model.background.as_ref().map(|spec| spec.image.as_str()),
        Some("Quoted One.png")
    );
    assert!(bg.join("Quoted One.png").is_file());
    assert!(model.backgrounds.contains(&"Quoted One.png".to_string()));

    // Second import: file:// URL with percent-encoded spaces.
    let (_, layout) = render(&mut model, 132, 44, &cover);
    let row = settings_row_rect(&model, &layout, &SettingsAction::PickBackground);
    click_at(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(1),
        row.x + 2,
        row.y,
    );
    let url = format!("file://{}", url_img.display().to_string().replace(' ', "%20"));
    with_ui(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(1),
        |ui| {
            ui.on_key(ctrl_l);
            ui.on_paste(&format!("{url}\n"));
            ui.on_key(key(KeyCode::Enter));
        },
    );
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, source_dir.canonicalize().unwrap());
            assert_eq!(state.entries[state.sel].name, "URL Two.png");
        }
        other => panic!("file:// jump must select the image: {other:?}"),
    }
    with_ui(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(1),
        |ui| {
            ui.on_key(key(KeyCode::Char(' ')));
        },
    );
    assert!(model.overlays.is_empty());
    assert_eq!(
        model.background.as_ref().map(|spec| spec.image.as_str()),
        Some("URL Two.png")
    );
    assert!(bg.join("URL Two.png").is_file());
    assert!(model.backgrounds.contains(&"URL Two.png".to_string()));
}

#[test]
fn file_picker_mouse_wheel_click_respects_scroll_window_and_closes() {
    let (_dir, root) = picker_fixture();
    for index in 0..24 {
        std::fs::write(root.join(format!("extra-{index:02}.txt")), b"x").unwrap();
    }
    let (_tdir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let cover = idle_cover();
    let mut ui_cover = idle_cover();
    let mut client = FakeClient::new();
    let picker = FilePicker::new(PickerMode::Folder, &root, Lang::En);
    model.open_overlay(Overlay::FilePicker(picker.clone()), now);
    let layout = layout_for(&model, 60, 24);
    let rect = picker_rect_for(&model, &layout, now);
    let geom = picker_geom(&model, &layout, now);
    assert!(geom.sidebar.is_none() && geom.preview.is_none(), "60x24 hides secondary panes");
    let visible = geom.list.height as usize;
    assert!(visible >= 3);
    let total = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => state.entries.len(),
        _ => unreachable!(),
    };
    assert!(total > visible + 4, "fixture must overflow the list: total={total} visible={visible}");

    // End scrolls the selection to the last row; the window follows.
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::End));
    });
    let start = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.sel, total - 1);
            let start = file_picker::selection_window(state.scroll, state.sel, visible, total);
            assert_eq!(start, total - visible, "window tail follows the selection");
            start
        }
        _ => unreachable!(),
    };
    let last_name = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => state.entries[state.sel].name.clone(),
        _ => unreachable!(),
    };
    let (buffer, _) = render(&mut model, 60, 24, &cover);
    assert!(text_of(&buffer).contains(&last_name), "last entry must be rendered: {last_name}");

    // Single click maps through the scroll offset and does not move the window.
    let click_index = start + 2;
    let click_x = geom.list.x + 2;
    let click_y = geom.list.y + 2;
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(
                file_picker::hit(rect, state, Lang::En, click_x, click_y),
                PickerHit::Row(click_index),
                "hit-test uses the same scroll window as drawing"
            );
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), click_x, click_y));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.sel, click_index);
            let new_start = file_picker::selection_window(state.scroll, state.sel, visible, total);
            assert_eq!(new_start, start, "clicking a visible row must not shift the window");
        }
        _ => unreachable!(),
    }

    // Wheel down / up moves the selection and keeps the window synced.
    let before = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => state.sel,
        _ => unreachable!(),
    };
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollDown, geom.list.x + 1, geom.list.y));
    });
    let after = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert!(state.sel > before, "wheel down moved the selection");
            state.sel
        }
        _ => unreachable!(),
    };
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::ScrollUp, geom.list.x + 1, geom.list.y));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert!(state.sel < after, "wheel up moved back"),
        _ => unreachable!(),
    }

    // Cancel button hit-testing matches drawing and closes the overlay.
    let buttons = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => file_picker::hint_buttons(&geom, state, Lang::En),
        _ => unreachable!(),
    };
    let cancel = buttons
        .iter()
        .find(|button| button.action == file_picker::PickerButton::Cancel)
        .expect("cancel button");
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(
                file_picker::hit(rect, state, Lang::En, cancel.rect.x + 1, cancel.rect.y),
                PickerHit::CancelButton
            );
        }
        _ => unreachable!(),
    }
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), cancel.rect.x + 1, cancel.rect.y));
    });
    assert!(model.overlays.is_empty(), "cancel button closes the picker");

    // Clicking outside the modal closes it too.
    model.open_overlay(Overlay::FilePicker(picker), now + Duration::from_secs(1));
    with_ui(
        &mut model,
        &layout,
        &mut ui_cover,
        &mut client,
        &paths,
        now + Duration::from_secs(1),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, rect.y));
        },
    );
    assert!(model.overlays.is_empty(), "outside click closes the picker");
}

#[test]
fn file_picker_mouse_sidebar_quick_locations_double_click_and_buttons() {
    let (_dir, root) = picker_fixture();
    let (_tdir, paths) = temp_paths();
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    let mut cover = idle_cover();
    let mut client = FakeClient::new();
    let beta = root.join("Beta Music");
    let inner = beta.join("inner");
    let quick = vec![
        QuickLocation {
            label: "Library".to_string(),
            path: root.clone(),
        },
        QuickLocation {
            label: "Beta".to_string(),
            path: beta.clone(),
        },
        QuickLocation {
            label: "Inner".to_string(),
            path: inner.clone(),
        },
    ];
    let picker = FilePicker::new(PickerMode::Folder, &root, Lang::En).with_places(None, quick);
    model.open_overlay(Overlay::FilePicker(picker), now);
    let layout = layout_for(&model, 132, 44);
    let geom = picker_geom(&model, &layout, now);
    assert!(geom.sidebar.is_some() && geom.preview.is_some());

    // Single click a sidebar quick location navigates there.
    let items = file_picker::sidebar_item_rects(&geom, 3);
    let (beta_rect, _) = items[1];
    with_ui(&mut model, &layout, &mut cover, &mut client, &paths, now, |ui| {
        ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), beta_rect.x + 1, beta_rect.y));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, beta);
            assert_eq!(state.entries[state.sel].name, "inner");
        }
        _ => unreachable!(),
    }

    // Double-clicking a directory row enters it.
    let (x, y) = picker_row_pos(&model, &layout, now, 1).expect("inner row visible");
    picker_double_click(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_millis(500),
        x,
        y,
    );
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(state.cwd, inner);
            assert_eq!(state.entries.len(), 1);
        }
        _ => unreachable!(),
    }

    // Click the "Library" sidebar item to return to root, then click the
    // breadcrumb Ctrl+L button to open the path input.
    let geom = picker_geom(&model, &layout, now + Duration::from_millis(500));
    let items = file_picker::sidebar_item_rects(&geom, 3);
    let (library_rect, _) = items[0];
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_secs(1),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), library_rect.x + 1, library_rect.y));
        },
    );
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => assert_eq!(state.cwd, root),
        _ => unreachable!(),
    }
    let geom = picker_geom(&model, &layout, now + Duration::from_secs(1));
    let path_button = geom.path_button.expect("Ctrl+L button visible at 132x44");
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert_eq!(
                file_picker::hit(
                    picker_rect_for(&model, &layout, now + Duration::from_secs(1)),
                    state,
                    Lang::En,
                    path_button.x + 1,
                    path_button.y
                ),
                PickerHit::PathButton
            );
        }
        _ => unreachable!(),
    }
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_secs(2),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), path_button.x + 1, path_button.y));
        },
    );
    assert!(matches!(model.overlays.top(), Some(Overlay::FilePicker(state)) if state.input == PickerInput::Path));
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_secs(2),
        |ui| {
            ui.on_key(key(KeyCode::Esc));
        },
    );

    // Clicking the primary button confirms the current folder (SetLibraryRoots).
    let geom = picker_geom(&model, &layout, now + Duration::from_secs(2));
    let buttons = match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => file_picker::hint_buttons(&geom, state, Lang::En),
        _ => unreachable!(),
    };
    let primary = buttons
        .iter()
        .find(|button| button.action == file_picker::PickerButton::Primary)
        .expect("primary button");
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            let rect = picker_rect_for(&model, &layout, now + Duration::from_secs(2));
            assert_eq!(
                file_picker::hit(rect, state, Lang::En, primary.rect.x + 1, primary.rect.y),
                PickerHit::PrimaryButton
            );
        }
        _ => unreachable!(),
    }
    with_ui(
        &mut model,
        &layout,
        &mut cover,
        &mut client,
        &paths,
        now + Duration::from_secs(3),
        |ui| {
            ui.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), primary.rect.x + 1, primary.rect.y));
        },
    );
    assert!(model.overlays.is_empty(), "primary button closes the picker");
    assert!(
        client.has(|command| matches!(
            command,
            RpcCommand::SetLibraryRoots { paths } if *paths == vec![root.to_string_lossy().into_owned()]
        )),
        "{:?}",
        client.requests
    );
    assert!(model.pending_library_refresh);
}

#[test]
fn file_picker_renders_all_sizes_both_languages_and_modes() {
    let (_dir, root) = picker_fixture();
    let cover = idle_cover();
    let sizes = [(132u16, 44u16), (110, 30), (80, 24), (60, 24), (46, 12)];
    for lang in [Lang::Cn, Lang::En] {
        for mode in [PickerMode::Image, PickerMode::Folder] {
            for (cols, rows) in sizes {
                let now = Instant::now();
                let mut model = build_model(lang, Config::default());
                let picker = FilePicker::new(mode, &root, lang);
                model.open_overlay(Overlay::FilePicker(picker), now);
                let (buffer, layout) = render(&mut model, cols, rows, &cover);
                let text = text_of(&buffer);
                let title = match (lang, mode) {
                    (Lang::Cn, PickerMode::Image) => "选择背景图片",
                    (Lang::Cn, PickerMode::Folder) => "选择曲库文件夹",
                    (Lang::En, PickerMode::Image) => "Choose background image",
                    (Lang::En, PickerMode::Folder) => "Choose library folder",
                };
                assert!(
                    text.contains(title),
                    "{cols}x{rows} {lang:?} {mode:?} title missing:\n{text}"
                );
                let primary = match (lang, mode) {
                    (Lang::Cn, PickerMode::Image) => "导入",
                    (Lang::Cn, PickerMode::Folder) => "选择当前文件夹",
                    (Lang::En, PickerMode::Image) => "import",
                    (Lang::En, PickerMode::Folder) => "choose folder",
                };
                assert!(
                    text.contains(primary),
                    "{cols}x{rows} {lang:?} {mode:?} primary button missing:\n{text}"
                );
                let cancel = if lang == Lang::Cn { "取消" } else { "cancel" };
                assert!(
                    text.contains(cancel),
                    "{cols}x{rows} {lang:?} {mode:?} cancel button missing:\n{text}"
                );
                let geom = picker_geom(&model, &layout, now);
                assert!(geom.list.height >= 1, "{cols}x{rows} needs a list row");
                let wide = cols >= 80 && rows >= 24;
                assert_eq!(geom.sidebar.is_some(), wide, "{cols}x{rows} sidebar visibility");
                assert_eq!(geom.preview.is_some(), wide, "{cols}x{rows} preview visibility");
                let places = if lang == Lang::Cn { "位置" } else { "Places" };
                let preview_title = if lang == Lang::Cn { "预览" } else { "Preview" };
                if wide {
                    assert!(text.contains(places), "{cols}x{rows} places missing:\n{text}");
                    assert!(
                        text.contains(preview_title),
                        "{cols}x{rows} preview missing:\n{text}"
                    );
                } else {
                    assert!(
                        !text.contains(preview_title),
                        "{cols}x{rows} preview must be hidden:\n{text}"
                    );
                }
                if cols >= 80 {
                    assert!(text.contains("↑↓/jk"), "{cols}x{rows} key hints missing:\n{text}");
                }
                assert!(!text.contains(".secret.webp"), "{cols}x{rows} hidden file leaked");
                if cols >= 110 {
                    assert!(text.contains("[Ctrl+L]"), "{cols}x{rows} path button missing");
                }
                // Every rect stays inside the overlay rect.
                let area = layout.overlay_area();
                let rect = picker_rect_for(&model, &layout, now);
                assert!(rect.x >= area.x && rect.y >= area.y && rect.x + rect.width <= area.x + area.width && rect.y + rect.height <= area.y + area.height);
                assert!(geom.list.x >= rect.x && geom.list.x + geom.list.width <= rect.x + rect.width);
                if let Some(preview) = geom.preview {
                    assert_eq!(preview.x + preview.width + 1, rect.x + rect.width);
                    assert_eq!(preview.y + preview.height + 2, rect.y + rect.height);
                }
            }
        }
    }
}

#[test]
fn file_picker_icons_follow_glyph_tiers() {
    let (_dir, root) = picker_fixture();
    let cover = idle_cover();
    let cases = [
        (IconSet::Ascii, "/ alpha music", "I Zeta.PNG"),
        (IconSet::Unicode, "▸ alpha music", "▣ Zeta.PNG"),
        (IconSet::Nerd, "\u{f07b} alpha music", "\u{f03e} Zeta.PNG"),
    ];
    for (icons, expect_dir, expect_img) in cases {
        let mut cfg = Config::default();
        cfg.ui.icons = icons;
        let mut model = build_model(Lang::En, cfg);
        let picker = FilePicker::new(PickerMode::Image, &root, Lang::En);
        model.open_overlay(Overlay::FilePicker(picker), Instant::now());
        let (buffer, _) = render(&mut model, 80, 24, &cover);
        let text = text_of(&buffer);
        assert!(text.contains(expect_dir), "{icons:?} missing {expect_dir:?}:\n{text}");
        assert!(text.contains(expect_img), "{icons:?} missing {expect_img:?}:\n{text}");
    }
}

#[test]
fn file_picker_large_directory_scrolls_and_filters_without_recursion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    for index in 0..1200 {
        std::fs::File::create(root.join(format!("track-{index:04}.mp3"))).unwrap();
    }
    let mut picker = FilePicker::new(PickerMode::Folder, &root, Lang::En);
    assert_eq!(picker.entries.len(), 1202, "parent + 1200 files + 1 dir");
    assert_eq!(picker.entries[1].name, "sub", "dirs sort before files");

    picker.begin_filter_input();
    picker.filter.insert_str("track-1199");
    picker.apply_filter(Lang::En);
    assert_eq!(picker.entries.len(), 2);
    assert_eq!(picker.entries[1].name, "track-1199.mp3");
    picker.cancel_filter_input(Lang::En);

    picker.set_sel(picker.entries.len() - 1, 10, Lang::En);
    let now = Instant::now();
    let mut model = build_model(Lang::En, Config::default());
    model.open_overlay(Overlay::FilePicker(picker), now);
    let cover = idle_cover();
    let (buffer, layout) = render(&mut model, 80, 24, &cover);
    let text = text_of(&buffer);
    assert!(text.contains("track-1199.mp3"), "selection tail rendered:\n{text}");
    let visible = picker_geom(&model, &layout, now).list.height as usize;
    let (mut ui_cover, mut client) = (idle_cover(), FakeClient::new());
    let (_tdir, paths) = temp_paths();
    with_ui(&mut model, &layout, &mut ui_cover, &mut client, &paths, now, |ui| {
        ui.on_key(key(KeyCode::PageUp));
    });
    match model.overlays.top() {
        Some(Overlay::FilePicker(state)) => {
            assert!(
                state.sel <= 1201usize.saturating_sub(visible),
                "PageUp must move a full window: sel={} visible={} entries={}",
                state.sel,
                visible,
                state.entries.len()
            );
            let start = file_picker::selection_window(state.scroll, state.sel, visible, state.entries.len());
            assert!(state.sel >= start && state.sel < start + visible, "selection stays in window");
        }
        _ => unreachable!(),
    }
}

