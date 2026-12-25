//! Midnight Broadcast TUI (docs/ymp-ui-design.md §0-§10).
//!
//! Module tree:
//! - \`model\`     pure UI state and transitions
//! - \`layout\`    responsive geometry for every terminal size
//! - \`draw\`      frame rendering (header / list / stage / queue / footer /
//!                overlays / pages)
//! - \`actions\`   the 57 configurable actions mapped onto daemon RPCs
//! - \`cover\`     artwork state machine and per-frame graphics sync
//! - \`overlay\`   overlay stack, classification and rectangles
//! - \`input\`     key map resolution from \`Config::effective_keymap()\`
//! - \`anim\`      animation clocks and frame budgets
//! - \`spectrum\`  band smoothing fed by daemon spectrum events
//! - \`style\`     palette / glyph tiers
//! - \`strings\`   bilingual labels
//! - \`text\`      display-width helpers
//! - \`app\`       terminal setup, daemon session, event loop

pub mod actions;
pub mod anim;
pub mod app;
pub mod background;
pub mod cover;
pub mod draw;
pub mod file_picker;
pub mod help;
pub mod input;
pub mod layout;
pub mod model;
pub mod overlay;
pub mod palette;
pub mod settings;
pub mod spectrum;
pub mod strings;
pub mod style;
pub mod text;

#[cfg(test)]
mod tests;

use std::time::Instant;

use ratatui::backend::TestBackend;
use ratatui::Terminal;

use crate::cli::{Cli, GraphicsArg};
use crate::config::{Config, GraphicsBackend, Paths};
use crate::core::{CoverRef, PlaybackOrder, Repeat};
use crate::daemon::{
    LibraryTrack, LibraryView, PlaybackState, QueueEntry, QueueSnapshot, StatusSnapshot, TrackInfo,
};
use crate::graphics::Protocol;
use crate::i18n::Lang;
use crate::term::{self, Caps};
use crate::theme::{self, ColorDepth};

use app::Launch;
use cover::CoverEngine;
use input::KeyMap;
use layout::{Layout, LayoutOpts};
use model::{ConnState, Model, ModelInit};
use overlay::Overlay;
use style::{Glyphs, Palette};

/// Build the launch description for the interactive UI from the parsed CLI.
pub fn launch(cli: &Cli, paths: &Paths, cfg: Config) -> Launch {
    let caps = term::probe();
    let lang = cli.lang.unwrap_or(cfg.lang);
    crate::i18n::set(lang);
    let (proto, kitty_forced) = resolve_proto(cli, &cfg, &caps);

    let mut daemon_args: Vec<String> = Vec::new();
    if cli.no_restore {
        daemon_args.push("--no-restore".to_string());
    }
    if let Some(preset) = cli.mode_preset {
        daemon_args.push("--mode".to_string());
        daemon_args.push(preset.as_str().to_string());
    }
    if let Some(volume) = cli.volume {
        daemon_args.push("--volume".to_string());
        daemon_args.push(volume.to_string());
    }
    if cli.play {
        daemon_args.push("--play".to_string());
    }
    for path in &cli.paths {
        daemon_args.push(path.to_string_lossy().into_owned());
    }

    Launch {
        paths: paths.clone(),
        session: cli.session.clone(),
        cfg,
        lang,
        caps,
        proto,
        daemon_args,
        kitty_forced,
        no_guide: cli.no_guide,
        terminal_guide: cli.terminal_guide,
    }
}

fn resolve_proto(cli: &Cli, cfg: &Config, caps: &Caps) -> (Protocol, bool) {
    match cli.graphics {
        Some(GraphicsArg::Kitty) => (Protocol::Kitty, true),
        Some(GraphicsArg::Iterm) => (Protocol::Iterm2, false),
        Some(GraphicsArg::Blocks) => (Protocol::Blocks, false),
        Some(GraphicsArg::Off) => (Protocol::Off, false),
        Some(GraphicsArg::Auto) | None => {
            let proto = Protocol::from_config(&cfg.graphics, caps.kitty, caps.iterm);
            let forced = matches!(cfg.graphics.backend, GraphicsBackend::Kitty);
            (proto, forced)
        }
    }
}

fn demo_track(index: usize) -> TrackInfo {
    TrackInfo {
        path: format!("/music/demo/track-{index:02}.flac"),
        title: format!("Demo track {index}"),
        artist: if index % 2 == 0 {
            "Midnight FM".to_string()
        } else {
            "夜航电台".to_string()
        },
        album: "ON AIR".to_string(),
        duration_ms: 180_000 + index as u64 * 7_000,
    }
}

fn demo_library() -> LibraryView {
    let tracks: Vec<LibraryTrack> = (0..8)
        .map(|index| LibraryTrack {
            path: format!("/music/demo/track-{index:02}.flac"),
            title: format!("Demo track {index}"),
            artist: if index % 2 == 0 {
                "Midnight FM".to_string()
            } else {
                "夜航电台".to_string()
            },
            album_artist: "Midnight FM".to_string(),
            album: "ON AIR".to_string(),
            disc_no: Some(1),
            track_no: Some(index as u32 + 1),
            year: Some(2024),
            duration_ms: 180_000 + index as u64 * 7_000,
            cover_ref: CoverRef::None,
            error: None,
        })
        .collect();
    LibraryView {
        session: "render".to_string(),
        roots: vec!["/music/demo".to_string()],
        tracks,
        scanning: false,
        errors: 0,
    }
}

fn demo_queue() -> QueueSnapshot {
    let items: Vec<QueueEntry> = (0..3)
        .map(|index| QueueEntry {
            index,
            current: index == 0,
            track: demo_track(index),
        })
        .collect();
    QueueSnapshot {
        session: "render".to_string(),
        queue_len: items.len(),
        queue_pos: Some(0),
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
        shuffle: false,
        items,
    }
}

fn demo_status() -> StatusSnapshot {
    StatusSnapshot {
        session: "render".to_string(),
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
        pid: std::process::id(),
        buffering: false,
    }
}

fn demo_bands() -> Vec<f32> {
    vec![
        0.92, 0.78, 0.61, 0.55, 0.72, 0.88, 0.66, 0.44, 0.58, 0.35, 0.47, 0.29, 0.33, 0.21, 0.14,
        0.08,
    ]
}

/// Offscreen frame of the new TUI for \`--render\`: no terminal, no daemon,
/// no graphics escapes. Prints the buffer plus the resolved geometry.
pub fn render_offscreen(paths: &Paths, cfg: Config, lang: Lang, width: u16, height: u16) -> i32 {
    let mut caps = Caps::default();
    caps.kitty = false;
    caps.iterm = false;
    caps.light = false;
    caps.cell_w = 8;
    caps.cell_h = 17;

    let dir = paths.themes_dir();
    let resolved = theme::resolve(
        &cfg.theme,
        &cfg.theme_auto_dark,
        &cfg.theme_auto_light,
        caps.light,
        Some(dir.as_path()),
    );
    let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
    let glyphs = Glyphs::resolve(cfg.ui.icons, true);
    let keymap = KeyMap::from_config(&cfg);
    let spectrum_bands = cfg.graphics.spectrum_bands as usize;
    let animations = !cfg.ui.reduce_motion
        && !matches!(cfg.ui.animations, crate::config::AnimationMode::Off);
    let mut model = Model::new(ModelInit {
        cfg,
        lang,
        session: "render".to_string(),
        palette,
        glyphs,
        keymap,
        theme_name: resolved.name,
        theme_source: resolved.source,
        theme_warnings: resolved.warnings,
        animations,
        spectrum_bands,
        themes: app::theme_names(paths),
        caps: caps.clone(),
        background: resolved.background.clone(),
    });

    model.backgrounds = settings::list_backgrounds(paths);
    let now = Instant::now();
    model.conn = ConnState::Connected;
    model.set_library(demo_library(), now);
    model.apply_queue(demo_queue());
    model.apply_status(demo_status(), now);
    model.spectrum.push(&demo_bands(), now);
    model.mark_dirty();

    if std::env::var_os("YMP_RENDER_HELP").is_some() {
        model.open_overlay(Overlay::Help { scroll: 0 }, now);
    }
    match std::env::var("YMP_RENDER_OVERLAY").ok().as_deref() {
        Some("guide") => model.open_overlay(Overlay::Guide, now),
        Some("palette") => model.open_overlay(
            Overlay::Palette {
                query: String::new(),
                sel: 0,
                category: 0,
                scroll: 0,
            },
            now,
        ),
        Some("error") => model.open_overlay(
            Overlay::Error {
                title: "ERROR".to_string(),
                message: "demo error message".to_string(),
            },
            now,
        ),
        Some("menu") => model.open_overlay(Overlay::Menu { sel: 0, scroll: 0 }, now),
        Some("file_picker_image") | Some("file_picker_folder") => {
            let mode = if std::env::var("YMP_RENDER_OVERLAY").ok().as_deref()
                == Some("file_picker_folder")
            {
                file_picker::PickerMode::Folder
            } else {
                file_picker::PickerMode::Image
            };
            let backgrounds = paths.backgrounds_dir();
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let start = file_picker::initial_dir(
                mode,
                &backgrounds,
                &model.library.roots,
                model.file_picker_last_dir.as_deref(),
                home.as_deref(),
            );
            let quick = file_picker::quick_locations(
                lang,
                mode,
                &backgrounds,
                &model.library.roots,
                home.as_deref(),
            );
            let state = file_picker::FilePicker::new(mode, &start, lang)
                .with_places(home, quick);
            model.open_overlay(Overlay::FilePicker(state), now);
        }
        _ => {}
    }

    if std::env::var("YMP_RENDER_VIEW").ok().as_deref() == Some("settings") {
        model.set_view(crate::core::view::BrowseView::Settings);
        model.backgrounds = settings::list_backgrounds(paths);
        settings::normalize(&mut model);
    }
    let cover = CoverEngine::new(Protocol::Off, caps.cell_w, caps.cell_h, &model.cfg.graphics, &caps);
    let layout = Layout::compute(
        width,
        height,
        &model.cfg,
        LayoutOpts {
            cover: model.show_cover,
            spectrum: model.show_spectrum,
            lyrics: model.show_lyrics,
            hide_queue: model.view_hides_queue(),
            settings: model.view == crate::core::view::BrowseView::Settings,
            ..LayoutOpts::default()
        },
    );

    let backend = TestBackend::new(width, height);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => {
            eprintln!("ymp render: {error}");
            return 1;
        }
    };
    if let Err(error) = terminal.draw(|frame| draw::draw(frame, &mut model, &layout, &cover, now)) {
        eprintln!("ymp render: {error}");
        return 1;
    }

    let buffer = terminal.backend().buffer();
    println!("+{}+", "-".repeat(width as usize));
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            line.push_str(buffer[(x, y)].symbol());
        }
        println!("|{}|", line.trim_end());
    }
    println!("+{}+", "-".repeat(width as usize));
    println!(
        "layout: {:?} x {:?}  columns={}  cover={:?}  proto={}",
        layout.width_tier,
        layout.height_tier,
        layout.columns,
        layout.cover,
        cover.graphics.proto.label()
    );
    0
}
