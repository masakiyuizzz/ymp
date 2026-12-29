//! Cloud II TUI (docs/ymp-v0.0.3-ui-design.md).
//!
//! Module tree:
//! - `model`     pure UI state and transitions
//! - `layout`    responsive geometry for every terminal size
//! - `draw`      frame rendering (top bar / home / transport / stage / sheets /
//!               modals / pages)
//! - `actions`   configurable actions mapped onto daemon RPCs
//! - `cover`     artwork state machine and per-frame graphics sync
//! - `overlay`   layer stack (full page / modal / sheet) and rectangles
//! - `input`     key map resolution from `Config::effective_keymap()`
//! - `anim`      animation clocks and frame budgets
//! - `spectrum`  band smoothing + 8 renderers fed by daemon spectrum events
//! - `settings`  seven-section settings model and persistence
//! - `background` / `bg_presets`  Kitty negative-z backdrop presets
//! - `style`     palette / glyph tiers
//! - `strings`   bilingual labels (CN / EN)
//! - `text`      display-width helpers
//! - `app`       terminal setup, daemon session, event loop

pub mod actions;
pub mod anim;
pub mod app;
pub mod backdrop;
pub mod background;
pub mod bg_presets;
pub mod clef_icon;
pub mod cover;
pub mod draw;
pub mod file_picker;
pub mod help;
pub mod home_art;
pub mod input;
pub mod layout;
pub mod mini_cover;
pub mod model;
pub mod online;
pub mod overlay;
pub mod palette;
pub mod picker_preview;
pub mod settings;
pub mod spectrum;
pub mod strings;
pub mod style;
pub mod text;
pub mod worker;

#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::Terminal;

use crate::cli::{Cli, GraphicsArg};
use crate::config::{Config, GraphicsBackend, Paths};
use crate::core::{CoverRef, PlaybackOrder, Repeat};
use crate::daemon::{
    LibraryTrack, LibraryView, OnlineAccountInfo, OnlineAuthState, OnlineSearchKind, PlaybackState,
    QueueEntry, QueueSnapshot, StatusSnapshot, TrackInfo,
};
use crate::graphics::Protocol;
use crate::i18n::Lang;
use crate::term::{self, Caps};
use crate::theme::{self, ColorDepth};

use app::Launch;
use cover::CoverEngine;
use input::KeyMap;
use layout::{Layout, LayoutOpts};
use model::{ConnState, Model, ModelInit, Source};
use overlay::{ConfirmAction, ConfirmState, Overlay};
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
    const ALBUMS: [&str; 8] = ["ON AIR", "晚风来信", "沿海公路", "夜航", "潮骚", "小满", "雨停以前", "Harbor Lights"];
    TrackInfo {
        path: format!("/music/demo/track-{index:02}.flac"),
        title: format!("Demo track {index}"),
        artist: if index % 2 == 0 {
            "Midnight FM".to_string()
        } else {
            "夜航电台".to_string()
        },
        album: ALBUMS[(index / 2) % ALBUMS.len()].to_string(),
        duration_ms: 180_000 + index as u64 * 7_000,
    }
}

fn demo_library() -> LibraryView {
    const ALBUMS: [&str; 8] = ["ON AIR", "晚风来信", "沿海公路", "夜航", "潮骚", "小满", "雨停以前", "Harbor Lights"];
    let tracks: Vec<LibraryTrack> = (0..16)
        .map(|index| LibraryTrack {
            path: format!("/music/demo/track-{index:02}.flac"),
            title: format!("Demo track {index}"),
            artist: if index % 2 == 0 {
                "Midnight FM".to_string()
            } else {
                "夜航电台".to_string()
            },
            album_artist: "Midnight FM".to_string(),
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

fn demo_lyrics() -> crate::core::lyrics::Lyrics {
    use crate::core::lyrics::{LyricLine, LyricWord, Lyrics, LyricsSource};
    let mut lyrics = Lyrics::empty(0);
    lyrics.source = LyricsSource::Sidecar(std::path::PathBuf::from("/music/demo/track-00.lrc"));
    lyrics.lines = vec![
        LyricLine {
            time_ms: 60_000,
            text: "晚风把街灯轻轻吹亮".to_string(),
            end_ms: Some(64_000),
            words: vec![],
            translation: Some("The evening breeze lights up the street lamps".to_string()),
        },
        LyricLine {
            time_ms: 64_000,
            text: "我们沿着海岸慢慢走".to_string(),
            end_ms: Some(72_000),
            words: vec![],
            translation: Some("We walk slowly along the shore".to_string()),
        },
        LyricLine {
            time_ms: 72_000,
            text: "把没说完的话写进歌里".to_string(),
            end_ms: Some(82_000),
            words: vec![
                LyricWord { text: "把".into(), start_ms: 72_000, end_ms: 72_400 },
                LyricWord { text: "没说".into(), start_ms: 72_400, end_ms: 73_000 },
                LyricWord { text: "完的".into(), start_ms: 73_000, end_ms: 74_000 },
                LyricWord { text: "话".into(), start_ms: 74_000, end_ms: 75_000 },
                LyricWord { text: "写进".into(), start_ms: 75_000, end_ms: 77_000 },
                LyricWord { text: "歌里".into(), start_ms: 77_000, end_ms: 82_000 },
            ],
            translation: Some("Write the unsaid words into this song".to_string()),
        },
        LyricLine {
            time_ms: 82_000,
            text: "等潮水把回声带回来".to_string(),
            end_ms: Some(90_000),
            words: vec![],
            translation: Some("Until the tide brings the echo back".to_string()),
        },
        LyricLine {
            time_ms: 90_000,
            text: "夜深了，灯还亮着".to_string(),
            end_ms: Some(98_000),
            words: vec![],
            translation: Some("Late at night, the lights stay on".to_string()),
        },
    ];
    lyrics.plain = lyrics.lines.iter().map(|l| l.text.clone()).collect();
    lyrics
}

/// Offscreen frame of the Cloud II TUI for `--render`: no terminal, no daemon,
/// no graphics escapes. Prints the buffer plus the resolved geometry line.
///
/// `YMP_RENDER_SCENE` (or legacy `YMP_RENDER_OVERLAY` / `YMP_RENDER_HELP` /
/// `YMP_RENDER_VIEW`) picks which layer is opened.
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
    let animations = cfg.ui.effective_animations() != crate::config::AnimationMode::Off;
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
        background: None,
    });

    let now = Instant::now();
    model.conn = ConnState::Connected;
    model.set_library(demo_library(), now);
    model.apply_queue(demo_queue());
    model.apply_status(demo_status(), now);
    model.spectrum.push(&demo_bands(), now);
    model.lyrics = demo_lyrics();
    model.lyrics_path = Some("/music/demo/track-00.lrc".to_string());
    model.set_view(crate::core::view::BrowseView::Albums);

    let scene = std::env::var("YMP_RENDER_SCENE").ok().unwrap_or_default();
    let legacy_overlay = std::env::var("YMP_RENDER_OVERLAY").ok().unwrap_or_default();
    let legacy_help = std::env::var_os("YMP_RENDER_HELP").is_some();
    let legacy_settings = std::env::var("YMP_RENDER_VIEW").ok().as_deref() == Some("settings");
    let scene: &str = if !scene.is_empty() {
        scene.as_str()
    } else if legacy_help {
        "help"
    } else if legacy_settings {
        "settings"
    } else if !legacy_overlay.is_empty() {
        legacy_overlay.as_str()
    } else {
        "home"
    };
    let mut stage_lyrics = true;
    match scene {
        "stage" | "no_lyrics" | "lyrics_off" | "cover_off" | "paused" => {
            if scene == "no_lyrics" {
                model.lyrics = crate::core::lyrics::Lyrics::empty(0);
            }
            if scene == "lyrics_off" {
                model.lyric_mode = model::LyricMode::Off;
            }
            if scene == "cover_off" {
                model.stage_cover = false;
            }
            if scene == "paused" {
                if let Some(status) = model.status.as_mut() {
                    status.state = PlaybackState::Paused;
                }
            }
            let _ = stage_lyrics;
            stage_lyrics = false;
            model.open_overlay(Overlay::Stage, now);
        }
        "settings" => {
            if let Ok(section) = std::env::var("YMP_RENDER_SECTION") {
                if let Ok(n) = section.parse::<usize>() {
                    model.settings.section = n.saturating_sub(1).min(settings::SECTION_COUNT - 1);
                }
            }
            model.open_overlay(Overlay::Settings, now);
        }
        "settings_bg_library" | "settings_bg_upload" | "settings_bg_name_upload" | "settings_bg_rename" | "settings_bg_delete" => {
            model.settings.section = 0;
            model.open_overlay(Overlay::Settings, now);
            let backgrounds = paths.backgrounds_dir();
            let slot = if std::env::var("YMP_RENDER_BG_SLOT").ok().as_deref() == Some("stage") {
                settings::BG_SLOT_STAGE
            } else {
                settings::BG_SLOT_NORMAL
            };
            let _ = settings::open_bg_library(&mut model, paths, slot);
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            match scene {
                "settings_bg_upload" => {
                    let start = file_picker::initial_dir(
                        file_picker::PickerMode::Image,
                        &backgrounds,
                        &model.library.roots,
                        model.file_picker_last_dir.as_deref(),
                        home.as_deref(),
                    );
                    let quick = file_picker::quick_locations(
                        lang,
                        file_picker::PickerMode::Image,
                        &backgrounds,
                        &model.library.roots,
                        home.as_deref(),
                    );
                    let state = file_picker::FilePicker::new(file_picker::PickerMode::Image, &start, lang)
                        .with_places(home, quick);
                    model.settings.bg_upload = Some(state);
                }
                "settings_bg_name_upload" => {
                    let source = settings::list_background_library(paths)
                        .into_iter()
                        .next()
                        .map(|name| backgrounds.join(name))
                        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/upload-sample.png"));
                    let _ = settings::begin_bg_upload_name(&mut model, &source);
                    let state = file_picker::FilePicker::new(file_picker::PickerMode::Image, &backgrounds, lang)
                        .with_places(home, Vec::new());
                    model.settings.bg_upload = Some(state);
                }
                "settings_bg_rename" => {
                    let _ = settings::begin_bg_rename(&mut model);
                }
                "settings_bg_delete" => {
                    let name = settings::list_background_library(paths)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "sample.png".to_string());
                    model.settings.bg_delete = Some(name);
                }
                _ => {}
            }
        }
        "bg_preview" | "bg_preview_stage" => {
            model.open_overlay(Overlay::Settings, now);
            model.settings.section = 0;
            model.settings.row = 15;
            let slot = if scene == "bg_preview_stage" {
                settings::BG_SLOT_STAGE
            } else {
                settings::BG_SLOT_NORMAL
            };
            settings::preview_enter(&mut model, slot, false, now);
        }
        "queue" => model.open_overlay(Overlay::Queue, now),
        "queue_empty" => {
            model.apply_queue(QueueSnapshot {
                session: "render".into(),
                queue_len: 0,
                queue_pos: None,
                order: PlaybackOrder::Seq,
                repeat: Repeat::Off,
                shuffle: false,
                items: vec![],
            });
            model.open_overlay(Overlay::Queue, now);
        }
        "downloads" => model.open_overlay(Overlay::Downloads { sel: 0, scroll: 0 }, now),
        "menu" => model.open_overlay(Overlay::Menu { sel: 0, scroll: 0 }, now),
        "lyrics_options" => model.open_overlay(Overlay::LyricsOptions { sel: 0 }, now),
        "spectrum_options" => model.open_overlay(Overlay::SpectrumOptions { sel: 0 }, now),
        "search" => {
            model.query = "Demo".to_string();
            model.searching = true;
            model.rebuild_rows();
            model.open_overlay(Overlay::Search { scope: 0, list: false }, now);
        }
        "search_empty" => {
            model.query = "zzzz-no-match".to_string();
            model.searching = true;
            model.rebuild_rows();
            model.open_overlay(Overlay::Search { scope: 0, list: false }, now);
        }
        "help" => model.open_overlay(Overlay::Help { scroll: 0 }, now),
        "guide" => model.open_overlay(Overlay::Guide, now),
        "palette" => model.open_overlay(
            Overlay::Palette { query: String::new(), sel: 0, category: 0, scroll: 0 },
            now,
        ),
        "login" | "login_qr_wait" | "login_email" | "login_sms" | "login_cookie" => {
            let mut login = online::LoginState::new();
            match scene {
                "login_email" => {
                    login.tab = 1;
                    login.email = "you@example.com".into();
                    login.password = "secret".into();
                    login.focus = 1;
                }
                "login_sms" => {
                    login.tab = 2;
                    login.phone = "13800001234".into();
                    login.captcha = "123456".into();
                    login.focus = 2;
                    login.sms_cooldown_until = Some(now + Duration::from_secs(42));
                }
                "login_cookie" => {
                    login.tab = 3;
                    login.cookie = "MUSIC_U=example-cookie-value".into();
                    login.focus = 0;
                }
                "login_qr_wait" => {
                    login.tab = 0;
                    login.qr_grid = Some(online::demo_qr_grid());
                    login.qr_phase = online::QrPhase::WaitingScan;
                }
                _ => {}
            }
            model.open_overlay(Overlay::Login(login), now);
        }
        "confirm" => model.push_overlay(
            Overlay::Confirm(ConfirmState {
                title: "清空队列".to_string(),
                body: vec!["清空后当前播放会停止，此操作不可撤销。".to_string()],
                action: ConfirmAction::ClearQueue,
            }),
            now,
        ),
        "error" => model.open_overlay(
            Overlay::Error {
                title: "版权限制 · 无法播放".to_string(),
                message: "《晚风来信》— 陈默与潮汐 · 在你的地区暂无版权。远程错误不会自动跳歌：队列项保留，可重试或手动切到下一首。".to_string(),
            },
            now,
        ),
        "save" => model.open_overlay(
            Overlay::PlaylistSave { name: "mix-20261227-2210".to_string(), from_library: false, error: None, exists: false },
            now,
        ),
        "file_picker_image" | "file_picker_folder" => {
            let mode = if scene == "file_picker_folder" {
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
            let quick = file_picker::quick_locations(lang, mode, &backgrounds, &model.library.roots, home.as_deref());
            let state = file_picker::FilePicker::new(mode, &start, lang).with_places(home, quick);
            model.open_overlay(Overlay::FilePicker(state), now);
        }
        "online" | "online_logged_in" | "online_recommended" | "online_daily" | "online_radio"
        | "online_expired" | "online_disabled" | "online_error" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            match scene {
                "online_logged_in" => {
                    model.online.auth = OnlineAuthState::LoggedIn {
                        account: OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None },
                    };
                    model.online.home = online::HomeState {
                        tab: online::ONLINE_TAB_MINE,
                        playlists: vec![
                            online::demo_playlist(101, "深夜驾驶", 14, Some("夜航船")),
                            online::demo_playlist(102, "通勤钢琴", 8, Some("夜航船")),
                            online::demo_playlist(103, "晚风来信", 12, Some("夜航船")),
                        ],
                        total: Some(24),
                        has_more: true,
                        loading: false,
                        loaded_once: true,
                        error: None,
                        generation: 1,
                        sel: 0,
                        offset: 0,
                        ..online::HomeState::default()
                    };
                }
                "online_recommended" => {
                    let mut picks = vec![
                        online::demo_playlist(201, "每日雷达", 20, Some("网易云")),
                        online::demo_playlist(202, "私人雷达", 18, Some("网易云")),
                        online::demo_playlist(203, "清晨低空", 12, Some("网易云")),
                    ];
                    for (i, p) in picks.iter_mut().enumerate() {
                        p.cover_url = Some(format!("https://p1.music.126.net/demo-{i}.jpg"));
                    }
                    model.online.home = online::HomeState {
                        tab: online::ONLINE_TAB_RECOMMENDED,
                        recommended: picks,
                        rec_loaded: true,
                        rec_generation: 1,
                        ..Default::default()
                    };
                }
                "online_daily" | "online_radio" => {
                    model.online.auth = OnlineAuthState::LoggedIn {
                        account: OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None },
                    };
                    model.online.home = online::HomeState {
                        tab: if scene == "online_daily" {
                            online::ONLINE_TAB_DAILY
                        } else {
                            online::ONLINE_TAB_RADIO
                        },
                        ..Default::default()
                    };
                }
                "online_expired" => {
                    model.online.auth = OnlineAuthState::Expired {
                        account: OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None },
                    };
                }
                "online_disabled" => {
                    model.online.enabled = false;
                }
                "online_error" => {
                    model.online.home.error = Some(online::OnlineFailure {
                        code: "online_offline".into(),
                        message: "网络不可用 · 请检查网络后重试".into(),
                        needs_login: false,
                        not_enabled: false,
                        retryable: true,
                    });
                }
                _ => {}
            }
        }
        "online_search" | "online_search_guest" | "online_search_empty" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            model.online.auth = OnlineAuthState::LoggedIn {
                account: OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None },
            };
            model.online.search.query = if scene == "online_search_empty" { "zzzz".into() } else { "晚风".into() };
            model.online.search.submitted = model.online.search.query.clone();
            model.online.search.submitted_once = true;
            model.online.search.kind = OnlineSearchKind::Song;
            match scene {
                "online_search" => {
                    model.online.search.songs = online::demo_tracks();
                    model.online.search.total = Some(48);
                    model.online.search.has_more = true;
                    model.online.search.offset = 4;
                }
                "online_search_guest" => {
                    model.online.search.error = Some(online::OnlineFailure {
                        code: "online_auth".into(),
                        message: "需要登录网易云音乐".into(),
                        needs_login: true,
                        not_enabled: false,
                        retryable: false,
                    });
                }
                _ => {}
            }
            model.open_overlay(Overlay::Search { scope: 0, list: true }, now);
        }
        "online_playlist" | "online_album" | "online_artist" | "online_detail_confirm" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            model.online.auth = OnlineAuthState::LoggedIn {
                account: OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None },
            };
            let kind = match scene {
                "online_album" => online::DetailKind::Album { id: 3001 },
                "online_artist" => online::DetailKind::Artist { id: 5001 },
                _ => online::DetailKind::Playlist { id: 101 },
            };
            let gen = model.online.new_generation();
            let mut detail = online::DetailState::new(kind, gen);
            detail.loading = false;
            detail.title = match scene { "online_album" => "晚风来信", "online_artist" => "陈默与潮汐", _ => "深夜驾驶" }.into();
            detail.subtitle = match scene { "online_album" => "陈默与潮汐", "online_artist" => "Chen Mo & Tide", _ => "夜航船" }.into();
            detail.meta = match scene { "online_album" => "陈默与潮汐 · 2024 · 10 首", "online_artist" => "3 张专辑 · 48 首", _ => "14 首" }.into();
            detail.description = Some("夜晚开车时听的歌，从霓虹到海岸线。".into());
            detail.tracks = online::demo_tracks();
            detail.track_ids = detail.tracks.iter().map(|t| t.id).collect();
            detail.total = Some(14);
            detail.has_more = scene == "online_playlist";
            detail.next_offset = detail.tracks.len() as u32;
            detail.albums = vec![online::demo_album(3001, "晚风来信", "陈默与潮汐", 10)];
            detail.albums_loaded = true;
            detail.sub_page = if scene == "online_artist" { 1 } else { 0 };
            detail.sel = 1;
            model.online.detail = Some(detail);
            model.push_overlay(Overlay::OnlineDetail, now);
            if scene == "online_detail_confirm" {
                if let Some(action) = model.online_detail_download_all_action() {
                    let body = online::download_confirm_body(&model, "深夜驾驶", 4);
                    model.push_overlay(
                        Overlay::Confirm(ConfirmState { title: "下载全部".into(), body, action }),
                        now,
                    );
                }
            }
        }
        "online_downloads" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            model.online.cache_usage_bytes = 684 * 1024 * 1024;
            model.online.downloads = online::demo_downloads();
            model.open_overlay(Overlay::Downloads { sel: 0, scroll: 0 }, now);
        }
        "online_error_modal" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            let modal = online::OnlineErrorModal {
                title: "版权限制 · 无法播放".into(),
                track_line: Some("《晚风来信》— 陈默与潮汐（网易云 id 1972004）".into()),
                reason: "在你的地区暂无版权（code 404 · 版权受限）。".into(),
                reminder: "远程错误不会自动跳歌：队列项保留，可重试或手动切到下一首。".into(),
                needs_login: false,
                retryable: false,
                track_id: Some(1972004),
                code: "copyright_restricted".into(),
            };
            model.push_overlay(Overlay::OnlineError(modal), now);
        }
        "online_queue" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            model.apply_queue(online::demo_remote_queue());
            if let Some(status) = model.status.as_mut() {
                if let Some(track) = status.track.as_mut() {
                    track.path = "online://netease/song/1972004".into();
                    track.title = "晚风来信".into();
                    track.artist = "陈默与潮汐".into();
                }
            }
            model.online.current_remote = Some(1972004);
            online::demo_seed_track_online(&mut model);
            model.open_overlay(Overlay::Queue, now);
        }
        "online_stage" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            if let Some(status) = model.status.as_mut() {
                if let Some(track) = status.track.as_mut() {
                    track.path = "online://netease/song/1972004".into();
                    track.title = "晚风来信".into();
                    track.artist = "陈默与潮汐".into();
                }
            }
            model.online.current_remote = Some(1972004);
            online::demo_seed_track_online(&mut model);
            model.open_overlay(Overlay::Stage, now);
        }
        "online_settings" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            model.online.auth = OnlineAuthState::LoggedIn {
                account: OnlineAccountInfo { uid: Some(42), nickname: Some("夜航船".into()), avatar_url: None, vip: None },
            };
            model.online.observe_quality(Some(crate::daemon::OnlineQuality::Sky));
            model.settings.section = 3;
            model.open_overlay(Overlay::Settings, now);
        }
        "online_cache_settings" => {
            model.source = Source::Online;
            model.online.loaded = true;
            model.online.enabled = true;
            model.online.cache_usage_bytes = 684 * 1024 * 1024;
            model.online.downloads = online::demo_downloads();
            model.settings.section = 5;
            model.open_overlay(Overlay::Settings, now);
        }
        "empty" => {
            let mut library = demo_library();
            library.tracks.clear();
            model.set_library(library, now);
        }
        "scanning" => {
            let mut library = demo_library();
            library.tracks.clear();
            library.scanning = true;
            model.set_library(library, now);
        }
        _ => {}
    }
    let _ = stage_lyrics;

    // Non-Kitty / Blocks terminals get the one-shot backdrop-skip hint on the
    // home room and the stage page (M-7). Other scenes keep their own chrome.
    if scene == "home" {
        model.maybe_notify_bg_skip(false, now);
    } else if matches!(scene, "stage" | "no_lyrics" | "lyrics_off" | "cover_off" | "paused" | "online_stage") {
        model.maybe_notify_bg_skip(true, now);
    }

    let opts = LayoutOpts {
        stage_base: model.stage_is_base(),
        stage_show_cover: model.stage_cover && model.cfg.graphics.cover,
        stage_show_spectrum: model.show_spectrum,
    };
    let layout = Layout::compute(width, height, model.cfg.graphics.spectrum_rows, opts);
    let cover = CoverEngine::new(Protocol::Off, caps.cell_w, caps.cell_h, &model.cfg.graphics, &caps);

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
        "layout: {} {}x{} transport_rows={} cover={:?} proto={}",
        layout.size.label(),
        width,
        height,
        layout.transport_rows,
        layout.cover,
        cover.graphics.proto.label()
    );
    0
}

