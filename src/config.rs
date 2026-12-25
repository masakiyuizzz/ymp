//! Configuration: paths, typed defaults, TOML validation, migration and
//! comment-preserving `lang` write-back.
//!
//! Spec: docs/ymp.md §8 and docs/config.md.
//! - Path priority: `YM_CONFIG_DIR` (absolute) > `$XDG_CONFIG_HOME/ym` >
//!   `$HOME/.config/ym`, then tool directory `ymp` and file `config.toml`.
//! - Unknown keys warn (with line numbers) and never fail.
//! - Type/range/enum errors fail with `file:line: key: allowed values`.
//! - Legacy `~/.config/ymp/config` is read and migrated once; the old file is
//!   never deleted.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::Write;
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, ImDocument, Item, TableLike, Value};

use crate::core::Preset;
use crate::guide::GuideMode;
use crate::i18n::Lang;

// ---------------------------------------------------------------------------
// Generated string enums
// ---------------------------------------------------------------------------

macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $(#[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            pub fn parse(s: &str) -> Option<Self> {
                match s.trim() {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub fn allowed() -> String {
                Self::ALL
                    .iter()
                    .map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ")
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

string_enum!(
    /// Volume mapping from the 0–100 scale to linear gain (§6.5).
    VolumeCurve {
        Linear => "linear",
        Perceptual => "perceptual",
    }
);

string_enum!(
    /// ReplayGain mode (§6.5).
    ReplayGain {
        Off => "off",
        Track => "track",
        Album => "album",
    }
);

string_enum!(
    /// Resampler quality, only relevant when resampling is needed.
    ResamplerQuality {
        High => "high",
        Medium => "medium",
    }
);

string_enum!(
    /// Default library sort order (§7).
    LibrarySort {
        Album => "album",
        Artist => "artist",
        Title => "title",
        Year => "year",
        Path => "path",
        Track => "track",
    }
);

string_enum!(
    /// Cover backend. `Auto` probes Kitty → iTerm2 → blocks.
    GraphicsBackend {
        Auto => "auto",
        Kitty => "kitty",
        Iterm => "iterm",
        Blocks => "blocks",
        Off => "off",
    }
);

string_enum!(
    /// Kitty image transfer: auto (direct fallback), direct, or shared memory.
    KittyTransport {
        Auto => "auto",
        Direct => "direct",
        Shm => "shm",
    }
);

string_enum!(
    /// Progress bar time format.
    TimeFormat {
        Auto => "auto",
        MmSs => "mm:ss",
        HhMmSs => "h:mm:ss",
    }
);

string_enum!(
    /// `[ui] icons`: symbol tier (design §3.2).
    IconSet {
        Auto => "auto",
        Unicode => "unicode",
        Nerd => "nerd",
        Ascii => "ascii",
    }
);

string_enum!(
    /// `[ui] animations`: master switch for motion (design §5.3).
    AnimationMode {
        Auto => "auto",
        On => "on",
        Off => "off",
    }
);

string_enum!(
    /// `[ui] background`: background layer strategy (design §3.3).
    BackgroundMode {
        Terminal => "terminal",
        Solid => "solid",
        Tint => "tint",
    }
);

string_enum!(
    /// `[ui] progress_style`: tuning scale, plain bar or time only.
    ProgressStyle {
        Scale => "scale",
        Bar => "bar",
        Minimal => "minimal",
    }
);

string_enum!(
    /// `[ui] toast_position`.
    ToastPosition {
        Bottom => "bottom",
        Top => "top",
    }
);

string_enum!(
    /// `[ui] density`: secondary columns / ticks / hint count / row padding.
    Density {
        Compact => "compact",
        Cozy => "cozy",
        Roomy => "roomy",
    }
);

string_enum!(
    /// `[ui] layout`: automatic breakpoints, forced columns or single column.
    LayoutMode {
        Auto => "auto",
        Columns => "columns",
        Single => "single",
    }
);

string_enum!(
    /// `[ui] stage`: default STAGE tab.
    StageTab {
        Cover => "cover",
        Lyrics => "lyrics",
        Queue => "queue",
    }
);

string_enum!(
    /// `[graphics] kitty_z`: negative-z cover layering (design §6.5).
    KittyZ {
        Auto => "auto",
        On => "on",
        Off => "off",
    }
);

string_enum!(
    /// `[graphics] spectrum_style`.
    SpectrumStyle {
        Bars => "bars",
        Peaks => "peaks",
        Dots => "dots",
    }
);

fn allowed_guide_modes() -> String {
    GuideMode::ALL
        .iter()
        .map(|m| m.as_str())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn allowed_presets() -> String {
    Preset::ALL
        .iter()
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// `[graphics] cell_aspect`: automatic detection or a numeric ratio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CellAspect {
    Auto,
    Ratio(f32),
}

impl CellAspect {
    pub const RATIO_MIN: f32 = 0.1;
    pub const RATIO_MAX: f32 = 20.0;

    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Auto => None,
            Self::Ratio(v) => Some(v),
        }
    }
}

impl fmt::Display for CellAspect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Ratio(v) => write!(f, "{v}"),
        }
    }
}

/// `[audio] sample_rate`: automatic or one of the supported fixed rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleRate {
    Auto,
    Hz(u32),
}

impl SampleRate {
    pub const ALLOWED_HZ: [u32; 3] = [44100, 48000, 96000];

    pub fn hz(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Hz(hz) => Some(hz),
        }
    }
}

impl fmt::Display for SampleRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Hz(hz) => write!(f, "{hz}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Config sections
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackConfig {
    pub default_mode: Preset,
    pub volume: u8,
    pub volume_curve: VolumeCurve,
    pub volume_step: u8,
    pub seek_step_secs: u32,
    pub seek_long_step_secs: u32,
    pub resume: bool,
    pub restore_playback: bool,
    pub follow_playing: bool,
    pub history_limit: usize,
    pub gapless: bool,
    pub preload: bool,
    pub crossfade_ms: u32,
    pub replaygain: ReplayGain,
    pub replaygain_preamp_db: f32,
    pub replaygain_prevent_clipping: bool,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            default_mode: Preset::Seq,
            volume: 80,
            volume_curve: VolumeCurve::Perceptual,
            volume_step: 5,
            seek_step_secs: 5,
            seek_long_step_secs: 30,
            resume: true,
            restore_playback: false,
            follow_playing: true,
            history_limit: 100,
            gapless: true,
            preload: true,
            crossfade_ms: 0,
            replaygain: ReplayGain::Off,
            replaygain_preamp_db: 0.0,
            replaygain_prevent_clipping: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    pub device: String,
    pub sample_rate: SampleRate,
    pub resampler_quality: ResamplerQuality,
    pub output_buffer_ms: u32,
    pub decode_ahead_ms: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device: "default".to_string(),
            sample_rate: SampleRate::Auto,
            resampler_quality: ResamplerQuality::High,
            output_buffer_ms: 150,
            decode_ahead_ms: 3000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryConfig {
    pub default_dir: String,
    pub recursive: bool,
    pub max_depth: u32,
    pub follow_symlinks: bool,
    pub ignore_hidden: bool,
    pub ignore_dirs: Vec<String>,
    pub extensions: Vec<String>,
    pub cover_names: Vec<String>,
    pub cover_extensions: Vec<String>,
    pub sort: LibrarySort,
    pub sort_reverse: bool,
    pub watch: bool,
    pub index_cache: bool,
    pub metadata_threads: u32,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            default_dir: String::new(),
            recursive: true,
            max_depth: 16,
            follow_symlinks: false,
            ignore_hidden: true,
            ignore_dirs: vec![".git".into(), "node_modules".into(), ".Trash".into()],
            extensions: vec![
                "mp3".into(),
                "flac".into(),
                "m4a".into(),
                "aac".into(),
                "alac".into(),
                "wav".into(),
                "aiff".into(),
                "ogg".into(),
                "oga".into(),
                "opus".into(),
            ],
            cover_names: vec![
                "cover".into(),
                "folder".into(),
                "front".into(),
                "album".into(),
                "albumart".into(),
                "artwork".into(),
                "folderart".into(),
            ],
            cover_extensions: vec!["jpg".into(), "jpeg".into(), "png".into(), "webp".into()],
            sort: LibrarySort::Album,
            sort_reverse: false,
            watch: false,
            index_cache: true,
            metadata_threads: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphicsConfig {
    pub backend: GraphicsBackend,
    pub guide: GuideMode,
    pub cover: bool,
    pub cover_min_width: u16,
    pub cover_min_height: u16,
    pub cover_max_cols: u16,
    pub cell_aspect: CellAspect,
    pub cover_cache_items: u16,
    pub cover_cache_mb: u16,
    pub kitty_transport: KittyTransport,
    pub spectrum: bool,
    pub spectrum_bands: u8,
    pub spectrum_fps: u8,
    pub spectrum_smoothing: f32,
    /// Negative-z cover layering (design §6.5): auto | on | off.
    pub kitty_z: KittyZ,
    /// z value sent with the Kitty upload when negative z is enabled.
    pub kitty_z_index: i32,
    /// Spectrum height in rows (1..=12).
    pub spectrum_rows: u8,
    /// Spectrum shape.
    pub spectrum_style: SpectrumStyle,
}

impl GraphicsConfig {
    /// Default negative z value (design §6.4 / §6.7 L1).
    pub const DEFAULT_KITTY_Z_INDEX: i32 = -1_100_000_000;
    /// Inclusive range accepted for `kitty_z_index`.
    pub const KITTY_Z_INDEX_MIN: i32 = i32::MIN;
    pub const KITTY_Z_INDEX_MAX: i32 = 0;
}

impl Default for GraphicsConfig {
    fn default() -> Self {
        Self {
            backend: GraphicsBackend::Auto,
            guide: GuideMode::Once,
            cover: true,
            cover_min_width: 58,
            cover_min_height: 12,
            cover_max_cols: 36,
            cell_aspect: CellAspect::Auto,
            cover_cache_items: 64,
            cover_cache_mb: 96,
            kitty_transport: KittyTransport::Auto,
            spectrum: true,
            spectrum_bands: 16,
            spectrum_fps: 30,
            spectrum_smoothing: 0.6,
            kitty_z: KittyZ::Auto,
            kitty_z_index: Self::DEFAULT_KITTY_Z_INDEX,
            spectrum_rows: 6,
            spectrum_style: SpectrumStyle::Bars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsConfig {
    pub enabled: bool,
    pub search_sidecar: bool,
    pub offset_ms: i32,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            search_sidecar: true,
            offset_ms: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    pub background: bool,
    pub idle_exit_secs: u32,
    pub autosave_secs: u32,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            background: true,
            idle_exit_secs: 1800,
            autosave_secs: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationConfig {
    pub now_playing: bool,
    pub media_keys: bool,
    pub notifications: bool,
}

impl Default for IntegrationConfig {
    fn default() -> Self {
        Self {
            now_playing: true,
            media_keys: true,
            notifications: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfig {
    pub time_format: TimeFormat,
    pub show_help_hints: bool,
    pub toast_ms: u32,
    pub mouse: bool,
    pub progress_click_seek: bool,
    pub scroll_lines: u8,
    /// Symbol tier (design §3.2).
    pub icons: IconSet,
    /// Master motion switch (design §5.3).
    pub animations: AnimationMode,
    /// Alias for `animations = "off"`; never stacks with it.
    pub reduce_motion: bool,
    /// Upper bound for animation / spectrum frames per second (5..=60).
    pub max_fps: u8,
    /// ON AIR lamp breathing (continuous redraw, off by default).
    pub led_breathing: bool,
    /// Background layer strategy (design §3.3).
    pub background: BackgroundMode,
    /// Progress bar shape.
    pub progress_style: ProgressStyle,
    /// Second header line (roots + stats) on wide terminals.
    pub header_stats: bool,
    /// Toast position.
    pub toast_position: ToastPosition,
    /// Density tier.
    pub density: Density,
    /// Layout mode.
    pub layout: LayoutMode,
    /// Default STAGE tab.
    pub stage: StageTab,
    /// Thin frame around the cover rect.
    pub show_cover_frame: bool,
    /// Lyrics auto-follow the current line.
    pub lyrics_follow: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            time_format: TimeFormat::Auto,
            show_help_hints: true,
            toast_ms: 3000,
            mouse: true,
            progress_click_seek: true,
            scroll_lines: 3,
            icons: IconSet::Auto,
            animations: AnimationMode::Auto,
            reduce_motion: false,
            max_fps: 30,
            led_breathing: false,
            background: BackgroundMode::Terminal,
            progress_style: ProgressStyle::Scale,
            header_stats: true,
            toast_position: ToastPosition::Bottom,
            density: Density::Cozy,
            layout: LayoutMode::Auto,
            stage: StageTab::Cover,
            show_cover_frame: false,
            lyrics_follow: true,
        }
    }
}

/// Complete ymp configuration (§8.2).
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub lang: Lang,
    pub theme: String,
    /// Theme used when `theme = "auto"` and the terminal is dark.
    pub theme_auto_dark: String,
    /// Theme used when `theme = "auto"` and the terminal is light.
    pub theme_auto_light: String,
    pub playback: PlaybackConfig,
    pub audio: AudioConfig,
    pub library: LibraryConfig,
    pub graphics: GraphicsConfig,
    pub lyrics: LyricsConfig,
    pub session: SessionConfig,
    pub integration: IntegrationConfig,
    pub ui: UiConfig,
    /// Overrides from `[keys]`; only actions present in the file are stored.
    /// Use [`Config::effective_keymap`] for defaults merged with overrides.
    pub keys: BTreeMap<String, Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            lang: Lang::Cn,
            theme: "auto".to_string(),
            theme_auto_dark: "midnight".to_string(),
            theme_auto_light: "paper".to_string(),
            playback: PlaybackConfig::default(),
            audio: AudioConfig::default(),
            library: LibraryConfig::default(),
            graphics: GraphicsConfig::default(),
            lyrics: LyricsConfig::default(),
            session: SessionConfig::default(),
            integration: IntegrationConfig::default(),
            ui: UiConfig::default(),
            keys: BTreeMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Default key bindings (§4.7)
// ---------------------------------------------------------------------------

/// All configurable actions, in the order documented in docs/ymp.md §4.7.
pub const KEY_ACTIONS: &[&str] = &[
    "detach",
    "quit",
    "back",
    "help",
    "play_pause",
    "play_selected",
    "next",
    "prev",
    "seek_backward",
    "seek_forward",
    "seek_backward_long",
    "seek_forward_long",
    "volume_down",
    "volume_up",
    "mute",
    "move_down",
    "move_up",
    "page_down",
    "page_up",
    "home",
    "end",
    "mode_seq",
    "mode_rev",
    "mode_shuffle",
    "mode_one",
    "mode_all",
    "cycle_mode",
    "cycle_repeat",
    "cycle_view",
    "cycle_sort",
    "search",
    "queue_view",
    "play_next",
    "add_to_queue",
    "remove_from_queue",
    "queue_move_up",
    "queue_move_down",
    "clear_queue",
    "goto_now",
    "toggle_follow",
    "toggle_cover",
    "toggle_spectrum",
    "toggle_lyrics",
    "playlist_open",
    "playlist_save",
    "rescan",
    "refresh_covers",
    "terminal_guide",
    // New UI actions (design §8.3); appended so the documented order of the
    // original 47 actions is preserved.
    "focus_cycle",
    "focus_prev",
    "stage_cycle",
    "command_palette",
    "open_dir",
    "view_all",
    "view_albums",
    "view_artists",
    "view_folders",
];

/// Default key bindings (docs/ymp.md §4.7, draft but stable for M0).
pub const DEFAULT_KEYS: &[(&str, &[&str])] = &[
    ("detach", &["q", "ctrl+c"]),
    ("quit", &["ctrl+q"]),
    ("back", &["esc"]),
    ("help", &["?", "h"]),
    ("play_pause", &["space"]),
    ("play_selected", &["enter", "l"]),
    ("next", &["n", "tab"]),
    ("prev", &["p", "shift+tab"]),
    ("seek_backward", &["left", ","]),
    ("seek_forward", &["right", "."]),
    ("seek_backward_long", &["shift+left"]),
    ("seek_forward_long", &["shift+right"]),
    ("volume_down", &["-", "_"]),
    ("volume_up", &["+", "="]),
    ("mute", &["0"]),
    ("move_down", &["j", "down"]),
    ("move_up", &["k", "up"]),
    ("page_down", &["d", "pgdn"]),
    ("page_up", &["u", "pgup"]),
    ("home", &["g", "home"]),
    ("end", &["G", "end"]),
    ("mode_seq", &["1"]),
    ("mode_rev", &["2"]),
    ("mode_shuffle", &["3"]),
    ("mode_one", &["4"]),
    ("mode_all", &["5"]),
    ("cycle_mode", &["m"]),
    ("cycle_repeat", &["r"]),
    ("cycle_view", &["s"]),
    ("cycle_sort", &["o"]),
    ("search", &["/"]),
    ("queue_view", &["v"]),
    ("play_next", &["e"]),
    ("add_to_queue", &["a"]),
    ("remove_from_queue", &["x", "delete"]),
    ("queue_move_up", &["K"]),
    ("queue_move_down", &["J"]),
    ("clear_queue", &["ctrl+u"]),
    ("goto_now", &["ctrl+g"]),
    ("toggle_follow", &["f"]),
    ("toggle_cover", &["c"]),
    ("toggle_spectrum", &["z"]),
    ("toggle_lyrics", &["y"]),
    ("playlist_open", &["ctrl+p"]),
    ("playlist_save", &["ctrl+s"]),
    ("rescan", &["f5"]),
    ("refresh_covers", &["ctrl+r"]),
    ("terminal_guide", &["ctrl+t"]),
    ("focus_cycle", &["w"]),
    ("focus_prev", &["ctrl+left"]),
    ("stage_cycle", &["t"]),
    ("command_palette", &["ctrl+k"]),
    ("open_dir", &["ctrl+o"]),
    ("view_all", &["alt+1"]),
    ("view_albums", &["alt+2"]),
    ("view_artists", &["alt+3"]),
    ("view_folders", &["alt+4"]),
];

fn default_keys_for(action: &str) -> &'static [&'static str] {
    DEFAULT_KEYS
        .iter()
        .find(|entry| entry.0 == action)
        .map(|entry| entry.1)
        .unwrap_or(&[])
}

/// Default key map (action → keys), cloned into owned strings for callers.
pub fn default_keymap() -> BTreeMap<String, Vec<String>> {
    DEFAULT_KEYS
        .iter()
        .map(|(action, keys)| {
            (
                (*action).to_string(),
                keys.iter().map(|k| (*k).to_string()).collect(),
            )
        })
        .collect()
}

impl Config {
    /// Defaults merged with `[keys]` overrides. `[]` keeps the action with
    /// an empty list (unbound).
    pub fn effective_keymap(&self) -> BTreeMap<String, Vec<String>> {
        let mut map = default_keymap();
        for (action, keys) in &self.keys {
            map.insert(action.clone(), keys.clone());
        }
        map
    }

    /// Keys bound to `action` (empty when unbound).
    pub fn keys_for_action(&self, action: &str) -> Vec<String> {
        match self.keys.get(action) {
            Some(keys) => keys.clone(),
            None => default_keys_for(action)
                .iter()
                .map(|k| (*k).to_string())
                .collect(),
        }
    }
}

const NAMED_KEYS: &[&str] = &[
    "space", "enter", "esc", "tab", "backtab", "up", "down", "left", "right", "pgup", "pgdn",
    "home", "end", "delete", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11",
    "f12",
];

const KEY_HELP: &str = "allowed keys: one character (case-sensitive), named keys (space enter esc tab backtab up down left right pgup pgdn home end delete f1..f12), or combinations ctrl+alt+shift+<key>";

/// Validate a key string and return its canonical form for conflict checks.
/// `backtab` is treated as `shift+tab`; character keys keep their case.
fn normalize_key(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("empty key; {KEY_HELP}"));
    }
    if raw.chars().count() == 1 {
        return Ok(raw.to_string());
    }
    if raw == "backtab" {
        return Ok("shift+tab".to_string());
    }
    if NAMED_KEYS.contains(&raw) {
        return Ok(raw.to_string());
    }
    let mut pieces: Vec<&str> = raw.split('+').collect();
    if pieces.len() < 2 {
        return Err(format!("invalid key {raw:?}; {KEY_HELP}"));
    }
    let last = pieces.pop().unwrap_or("");
    let (base, implied_shift) = if last.chars().count() == 1 {
        (last.to_string(), false)
    } else if last == "backtab" {
        ("tab".to_string(), true)
    } else if NAMED_KEYS.contains(&last) {
        (last.to_string(), false)
    } else {
        return Err(format!("invalid key {raw:?}; {KEY_HELP}"));
    };

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = implied_shift;
    let mut last_rank: Option<usize> = None;
    for modifier in pieces {
        let (rank, flag) = match modifier {
            "ctrl" => (0usize, &mut ctrl),
            "alt" => (1usize, &mut alt),
            "shift" => (2usize, &mut shift),
            _ => {
                return Err(format!(
                    "unknown modifier {modifier:?} in key {raw:?}; {KEY_HELP}"
                ))
            }
        };
        if *flag {
            return Err(format!(
                "repeated modifier {modifier:?} in key {raw:?}; {KEY_HELP}"
            ));
        }
        if let Some(previous) = last_rank {
            if rank < previous {
                return Err(format!(
                    "modifiers must be written in the order ctrl+alt+shift (got {raw:?})"
                ));
            }
        }
        *flag = true;
        last_rank = Some(rank);
    }

    let mut canonical = String::new();
    if ctrl {
        canonical.push_str("ctrl+");
    }
    if alt {
        canonical.push_str("alt+");
    }
    if shift {
        canonical.push_str("shift+");
    }
    canonical.push_str(&base);
    Ok(canonical)
}

// ---------------------------------------------------------------------------
// Errors and warnings
// ---------------------------------------------------------------------------

/// Configuration error with the location needed for exit code 2 reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub file: String,
    /// 1-based line number; 0 when the error has no file location.
    pub line: usize,
    pub key: Option<String>,
    pub message: String,
}

impl ConfigError {
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            file: String::new(),
            line: 0,
            key: None,
            message: message.into(),
        }
    }

    fn io(file: &str, err: std::io::Error) -> Self {
        Self {
            file: file.to_string(),
            line: 0,
            key: None,
            message: format!("cannot read config: {err}"),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.file.is_empty() {
            return f.write_str(&self.message);
        }
        match &self.key {
            Some(key) => write!(f, "{}:{}: {}: {}", self.file, self.line, key, self.message),
            None => write!(f, "{}:{}: {}", self.file, self.line, self.message),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Non-fatal configuration warning (unknown keys, failed legacy migration).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWarning {
    pub file: String,
    pub line: usize,
    pub key: String,
    pub message: String,
}

impl fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: warning: {}: {}",
            self.file, self.line, self.key, self.message
        )
    }
}

/// Result of parsing TOML text.
#[derive(Debug, Clone)]
pub struct ParsedConfig {
    pub config: Config,
    pub warnings: Vec<ConfigWarning>,
}

/// Result of loading the config file from disk (defaults when missing).
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub warnings: Vec<ConfigWarning>,
    pub path: PathBuf,
    /// True when the loaded config file exists on disk after loading.
    pub exists: bool,
    /// Legacy file that was migrated into `path` during this load.
    pub migrated_from: Option<PathBuf>,
}

impl LoadedConfig {
    /// Print warnings to stderr (unknown keys, migration problems).
    pub fn print_warnings(&self) {
        for warning in &self.warnings {
            eprintln!("{warning}");
        }
    }
}

// ---------------------------------------------------------------------------
// TOML reader with line-aware validation
// ---------------------------------------------------------------------------

fn line_of_span(text: &str, span: Option<&Range<usize>>) -> usize {
    match span {
        Some(range) => {
            let upto = range.start.min(text.len());
            text.as_bytes()[..upto].iter().filter(|b| **b == b'\n').count() + 1
        }
        None => 1,
    }
}

fn span_of(table: &dyn TableLike, name: &str, item: &Item) -> Option<Range<usize>> {
    table.key(name).and_then(|k| k.span()).or_else(|| item.span())
}

struct Reader<'a> {
    file: &'a str,
    text: &'a str,
    warnings: Vec<ConfigWarning>,
}

impl<'a> Reader<'a> {
    fn line_of(&self, span: Option<Range<usize>>) -> usize {
        line_of_span(self.text, span.as_ref())
    }

    fn err(&self, key: &str, span: Option<Range<usize>>, message: impl Into<String>) -> ConfigError {
        ConfigError {
            file: self.file.to_string(),
            line: self.line_of(span),
            key: Some(key.to_string()),
            message: message.into(),
        }
    }

    fn warn(&mut self, key: &str, span: Option<Range<usize>>, message: impl Into<String>) {
        self.warnings.push(ConfigWarning {
            file: self.file.to_string(),
            line: self.line_of(span),
            key: key.to_string(),
            message: message.into(),
        });
    }

    fn as_bool(
        &self,
        key: &str,
        span: Option<Range<usize>>,
        item: &Item,
    ) -> Result<bool, ConfigError> {
        item.as_bool().ok_or_else(|| {
            self.err(
                key,
                span,
                format!("expected boolean, found {}", item.type_name()),
            )
        })
    }

    fn as_str(
        &self,
        key: &str,
        span: Option<Range<usize>>,
        item: &Item,
    ) -> Result<String, ConfigError> {
        item.as_str().map(str::to_string).ok_or_else(|| {
            self.err(
                key,
                span,
                format!("expected string, found {}", item.type_name()),
            )
        })
    }

    fn as_i64_range(
        &self,
        key: &str,
        span: Option<Range<usize>>,
        item: &Item,
        range: RangeInclusive<i64>,
    ) -> Result<i64, ConfigError> {
        let Some(value) = item.as_integer() else {
            return Err(self.err(
                key,
                span,
                format!("expected integer, found {}", item.type_name()),
            ));
        };
        if !range.contains(&value) {
            return Err(self.err(
                key,
                span,
                format!(
                    "value {value} is out of range (allowed {}..={})",
                    range.start(),
                    range.end()
                ),
            ));
        }
        Ok(value)
    }

    fn as_f64_range(
        &self,
        key: &str,
        span: Option<Range<usize>>,
        item: &Item,
        range: RangeInclusive<f64>,
    ) -> Result<f64, ConfigError> {
        let value = match (item.as_float(), item.as_integer()) {
            (Some(v), _) => v,
            (None, Some(i)) => i as f64,
            (None, None) => {
                return Err(self.err(
                    key,
                    span,
                    format!("expected a number, found {}", item.type_name()),
                ))
            }
        };
        if !value.is_finite() || !range.contains(&value) {
            return Err(self.err(
                key,
                span,
                format!(
                    "value {value} is out of range (allowed {}..={})",
                    range.start(),
                    range.end()
                ),
            ));
        }
        Ok(value)
    }

    fn as_enum<T: Copy>(
        &self,
        key: &str,
        span: Option<Range<usize>>,
        item: &Item,
        allowed: &str,
        parse: impl Fn(&str) -> Option<T>,
    ) -> Result<T, ConfigError> {
        let Some(raw) = item.as_str() else {
            return Err(self.err(
                key,
                span,
                format!("expected a string ({allowed}), found {}", item.type_name()),
            ));
        };
        parse(raw).ok_or_else(|| {
            self.err(
                key,
                span,
                format!("invalid value {raw:?}; allowed: {allowed}"),
            )
        })
    }

    fn as_str_array(
        &self,
        key: &str,
        span: Option<Range<usize>>,
        item: &Item,
    ) -> Result<Vec<String>, ConfigError> {
        let Some(array) = item.as_array() else {
            return Err(self.err(
                key,
                span,
                format!("expected array of strings, found {}", item.type_name()),
            ));
        };
        let mut out = Vec::with_capacity(array.len());
        for (index, value) in array.iter().enumerate() {
            let elem_key = format!("{key}[{index}]");
            let elem_span = value.span().or_else(|| span.clone());
            let Some(text) = value.as_str() else {
                return Err(self.err(
                    &elem_key,
                    elem_span,
                    format!("expected string, found {}", value.type_name()),
                ));
            };
            if text.is_empty() {
                return Err(self.err(&elem_key, elem_span, "must not be empty"));
            }
            out.push(text.to_string());
        }
        Ok(out)
    }
}

fn expect_table<'a>(
    reader: &Reader<'_>,
    key: &str,
    span: Option<Range<usize>>,
    item: &'a Item,
) -> Result<&'a dyn TableLike, ConfigError> {
    item.as_table_like().ok_or_else(|| {
        reader.err(
            key,
            span,
            format!("expected table, found {}", item.type_name()),
        )
    })
}

fn parse_lang_strict(raw: &str) -> Option<Lang> {
    match raw.trim() {
        "cn" => Some(Lang::Cn),
        "en" => Some(Lang::En),
        _ => None,
    }
}

fn parse_cell_aspect(
    r: &Reader<'_>,
    key: &str,
    span: Option<Range<usize>>,
    item: &Item,
) -> Result<CellAspect, ConfigError> {
    let allowed = format!(
        "auto or a number in {}..={}",
        CellAspect::RATIO_MIN,
        CellAspect::RATIO_MAX
    );
    let value = if let Some(raw) = item.as_str() {
        if raw == "auto" {
            return Ok(CellAspect::Auto);
        }
        match raw.trim().parse::<f32>() {
            Ok(v) => v,
            Err(_) => {
                return Err(r.err(
                    key,
                    span,
                    format!("invalid value {raw:?}; allowed: {allowed}"),
                ))
            }
        }
    } else if let Some(v) = item.as_float() {
        v as f32
    } else if let Some(v) = item.as_integer() {
        v as f32
    } else {
        return Err(r.err(
            key,
            span,
            format!(
                "expected \"auto\" or a number in {}..={}, found {}",
                CellAspect::RATIO_MIN,
                CellAspect::RATIO_MAX,
                item.type_name()
            ),
        ));
    };
    if value.is_finite() && (CellAspect::RATIO_MIN..=CellAspect::RATIO_MAX).contains(&value) {
        Ok(CellAspect::Ratio(value))
    } else {
        Err(r.err(
            key,
            span,
            format!("value {value} is out of range (allowed: {allowed})"),
        ))
    }
}

fn parse_sample_rate(
    r: &Reader<'_>,
    key: &str,
    span: Option<Range<usize>>,
    item: &Item,
) -> Result<SampleRate, ConfigError> {
    let allowed = "auto | 44100 | 48000 | 96000";
    if let Some(raw) = item.as_str() {
        if raw == "auto" {
            return Ok(SampleRate::Auto);
        }
        return Err(r.err(
            key,
            span,
            format!("invalid value {raw:?}; allowed: {allowed}"),
        ));
    }
    if let Some(value) = item.as_integer() {
        return match u32::try_from(value)
            .ok()
            .filter(|hz| SampleRate::ALLOWED_HZ.contains(hz))
        {
            Some(hz) => Ok(SampleRate::Hz(hz)),
            None => Err(r.err(
                key,
                span,
                format!("value {value} is not supported (allowed: {allowed})"),
            )),
        };
    }
    Err(r.err(
        key,
        span,
        format!("expected \"auto\" or 44100 | 48000 | 96000, found {}", item.type_name()),
    ))
}

fn parse_playback(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut PlaybackConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("playback.{name}");
        match name {
            "default_mode" => {
                out.default_mode =
                    r.as_enum(&key, span, item, &allowed_presets(), Preset::parse)?;
            }
            "volume" => out.volume = r.as_i64_range(&key, span, item, 0..=100)? as u8,
            "volume_curve" => {
                out.volume_curve =
                    r.as_enum(&key, span, item, &VolumeCurve::allowed(), VolumeCurve::parse)?;
            }
            "volume_step" => out.volume_step = r.as_i64_range(&key, span, item, 1..=25)? as u8,
            "seek_step_secs" => {
                out.seek_step_secs = r.as_i64_range(&key, span, item, 1..=60)? as u32;
            }
            "seek_long_step_secs" => {
                out.seek_long_step_secs = r.as_i64_range(&key, span, item, 5..=600)? as u32;
            }
            "resume" => out.resume = r.as_bool(&key, span, item)?,
            "restore_playback" => out.restore_playback = r.as_bool(&key, span, item)?,
            "follow_playing" => out.follow_playing = r.as_bool(&key, span, item)?,
            "history_limit" => {
                out.history_limit = r.as_i64_range(&key, span, item, 0..=1000)? as usize;
            }
            "gapless" => out.gapless = r.as_bool(&key, span, item)?,
            "preload" => out.preload = r.as_bool(&key, span, item)?,
            "crossfade_ms" => {
                out.crossfade_ms = r.as_i64_range(&key, span, item, 0..=15000)? as u32;
            }
            "replaygain" => {
                out.replaygain =
                    r.as_enum(&key, span, item, &ReplayGain::allowed(), ReplayGain::parse)?;
            }
            "replaygain_preamp_db" => {
                out.replaygain_preamp_db =
                    r.as_f64_range(&key, span, item, -15.0..=15.0)? as f32;
            }
            "replaygain_prevent_clipping" => {
                out.replaygain_prevent_clipping = r.as_bool(&key, span, item)?;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_audio(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut AudioConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("audio.{name}");
        match name {
            "device" => out.device = r.as_str(&key, span, item)?,
            "sample_rate" => out.sample_rate = parse_sample_rate(r, &key, span, item)?,
            "resampler_quality" => {
                out.resampler_quality = r.as_enum(
                    &key,
                    span,
                    item,
                    &ResamplerQuality::allowed(),
                    ResamplerQuality::parse,
                )?;
            }
            "output_buffer_ms" => {
                out.output_buffer_ms = r.as_i64_range(&key, span, item, 50..=500)? as u32;
            }
            "decode_ahead_ms" => {
                out.decode_ahead_ms = r.as_i64_range(&key, span, item, 1000..=10000)? as u32;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_library(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut LibraryConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("library.{name}");
        match name {
            "default_dir" => out.default_dir = r.as_str(&key, span, item)?,
            "recursive" => out.recursive = r.as_bool(&key, span, item)?,
            "max_depth" => out.max_depth = r.as_i64_range(&key, span, item, 1..=64)? as u32,
            "follow_symlinks" => out.follow_symlinks = r.as_bool(&key, span, item)?,
            "ignore_hidden" => out.ignore_hidden = r.as_bool(&key, span, item)?,
            "ignore_dirs" => out.ignore_dirs = r.as_str_array(&key, span, item)?,
            "extensions" => out.extensions = r.as_str_array(&key, span, item)?,
            "cover_names" => out.cover_names = r.as_str_array(&key, span, item)?,
            "cover_extensions" => out.cover_extensions = r.as_str_array(&key, span, item)?,
            "sort" => {
                out.sort = r.as_enum(&key, span, item, &LibrarySort::allowed(), LibrarySort::parse)?;
            }
            "sort_reverse" => out.sort_reverse = r.as_bool(&key, span, item)?,
            "watch" => out.watch = r.as_bool(&key, span, item)?,
            "index_cache" => out.index_cache = r.as_bool(&key, span, item)?,
            "metadata_threads" => {
                out.metadata_threads = r.as_i64_range(&key, span, item, 0..=64)? as u32;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_graphics(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut GraphicsConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("graphics.{name}");
        match name {
            "backend" => {
                out.backend = r.as_enum(
                    &key,
                    span,
                    item,
                    &GraphicsBackend::allowed(),
                    GraphicsBackend::parse,
                )?;
            }
            "guide" => {
                out.guide = r.as_enum(
                    &key,
                    span,
                    item,
                    &allowed_guide_modes(),
                    GuideMode::parse,
                )?;
            }
            "cover" => out.cover = r.as_bool(&key, span, item)?,
            "cover_min_width" => {
                out.cover_min_width = r.as_i64_range(&key, span, item, 0..=1000)? as u16;
            }
            "cover_min_height" => {
                out.cover_min_height = r.as_i64_range(&key, span, item, 0..=1000)? as u16;
            }
            "cover_max_cols" => {
                out.cover_max_cols = r.as_i64_range(&key, span, item, 0..=1000)? as u16;
            }
            "cell_aspect" => out.cell_aspect = parse_cell_aspect(r, &key, span, item)?,
            "cover_cache_items" => {
                out.cover_cache_items = r.as_i64_range(&key, span, item, 1..=512)? as u16;
            }
            "cover_cache_mb" => {
                out.cover_cache_mb = r.as_i64_range(&key, span, item, 8..=1024)? as u16;
            }
            "kitty_transport" => {
                out.kitty_transport = r.as_enum(
                    &key,
                    span,
                    item,
                    &KittyTransport::allowed(),
                    KittyTransport::parse,
                )?;
            }
            "spectrum" => out.spectrum = r.as_bool(&key, span, item)?,
            "spectrum_bands" => {
                out.spectrum_bands = r.as_i64_range(&key, span, item, 8..=64)? as u8;
            }
            "spectrum_fps" => {
                out.spectrum_fps = r.as_i64_range(&key, span, item, 5..=60)? as u8;
            }
            "spectrum_smoothing" => {
                out.spectrum_smoothing = r.as_f64_range(&key, span, item, 0.0..=0.95)? as f32;
            }
            "kitty_z" => {
                out.kitty_z = r.as_enum(&key, span, item, &KittyZ::allowed(), KittyZ::parse)?;
            }
            "kitty_z_index" => {
                out.kitty_z_index = r.as_i64_range(
                    &key,
                    span,
                    item,
                    GraphicsConfig::KITTY_Z_INDEX_MIN as i64
                        ..=GraphicsConfig::KITTY_Z_INDEX_MAX as i64,
                )? as i32;
            }
            "spectrum_rows" => {
                out.spectrum_rows = r.as_i64_range(&key, span, item, 1..=12)? as u8;
            }
            "spectrum_style" => {
                out.spectrum_style = r.as_enum(
                    &key,
                    span,
                    item,
                    &SpectrumStyle::allowed(),
                    SpectrumStyle::parse,
                )?;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_lyrics(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut LyricsConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("lyrics.{name}");
        match name {
            "enabled" => out.enabled = r.as_bool(&key, span, item)?,
            "search_sidecar" => out.search_sidecar = r.as_bool(&key, span, item)?,
            "offset_ms" => {
                out.offset_ms = r.as_i64_range(&key, span, item, -5000..=5000)? as i32;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_session(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut SessionConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("session.{name}");
        match name {
            "background" => out.background = r.as_bool(&key, span, item)?,
            "idle_exit_secs" => {
                out.idle_exit_secs =
                    r.as_i64_range(&key, span, item, 0..=u32::MAX as i64)? as u32;
            }
            "autosave_secs" => {
                out.autosave_secs = r.as_i64_range(&key, span, item, 1..=300)? as u32;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_integration(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut IntegrationConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("integration.{name}");
        match name {
            "now_playing" => out.now_playing = r.as_bool(&key, span, item)?,
            "media_keys" => out.media_keys = r.as_bool(&key, span, item)?,
            "notifications" => out.notifications = r.as_bool(&key, span, item)?,
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_ui(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut UiConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("ui.{name}");
        match name {
            "time_format" => {
                out.time_format =
                    r.as_enum(&key, span, item, &TimeFormat::allowed(), TimeFormat::parse)?;
            }
            "show_help_hints" => out.show_help_hints = r.as_bool(&key, span, item)?,
            "toast_ms" => out.toast_ms = r.as_i64_range(&key, span, item, 500..=20000)? as u32,
            "mouse" => out.mouse = r.as_bool(&key, span, item)?,
            "progress_click_seek" => out.progress_click_seek = r.as_bool(&key, span, item)?,
            "scroll_lines" => out.scroll_lines = r.as_i64_range(&key, span, item, 1..=20)? as u8,
            "icons" => {
                out.icons = r.as_enum(&key, span, item, &IconSet::allowed(), IconSet::parse)?;
            }
            "animations" => {
                out.animations =
                    r.as_enum(&key, span, item, &AnimationMode::allowed(), AnimationMode::parse)?;
            }
            "reduce_motion" => out.reduce_motion = r.as_bool(&key, span, item)?,
            "max_fps" => out.max_fps = r.as_i64_range(&key, span, item, 5..=60)? as u8,
            "led_breathing" => out.led_breathing = r.as_bool(&key, span, item)?,
            "background" => {
                out.background = r.as_enum(
                    &key,
                    span,
                    item,
                    &BackgroundMode::allowed(),
                    BackgroundMode::parse,
                )?;
            }
            "progress_style" => {
                out.progress_style = r.as_enum(
                    &key,
                    span,
                    item,
                    &ProgressStyle::allowed(),
                    ProgressStyle::parse,
                )?;
            }
            "header_stats" => out.header_stats = r.as_bool(&key, span, item)?,
            "toast_position" => {
                out.toast_position = r.as_enum(
                    &key,
                    span,
                    item,
                    &ToastPosition::allowed(),
                    ToastPosition::parse,
                )?;
            }
            "density" => {
                out.density = r.as_enum(&key, span, item, &Density::allowed(), Density::parse)?;
            }
            "layout" => {
                out.layout = r.as_enum(&key, span, item, &LayoutMode::allowed(), LayoutMode::parse)?;
            }
            "stage" => {
                out.stage = r.as_enum(&key, span, item, &StageTab::allowed(), StageTab::parse)?;
            }
            "show_cover_frame" => out.show_cover_frame = r.as_bool(&key, span, item)?,
            "lyrics_follow" => out.lyrics_follow = r.as_bool(&key, span, item)?,
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_keys(
    r: &mut Reader<'_>,
    span: Option<Range<usize>>,
    item: &Item,
    key_lines: &mut BTreeMap<String, usize>,
) -> Result<BTreeMap<String, Vec<String>>, ConfigError> {
    let Some(table) = item.as_table_like() else {
        return Err(r.err(
            "keys",
            span,
            format!("expected table, found {}", item.type_name()),
        ));
    };
    let mut overrides = BTreeMap::new();
    for (action, value) in table.iter() {
        let action_span = span_of(table, action, value);
        let key_path = format!("keys.{action}");
        if !KEY_ACTIONS.contains(&action) {
            return Err(r.err(
                &key_path,
                action_span,
                format!("unknown action; allowed actions: {}", KEY_ACTIONS.join(", ")),
            ));
        }
        let Some(array) = value.as_array() else {
            return Err(r.err(
                &key_path,
                action_span,
                format!("expected array of key strings, found {}", value.type_name()),
            ));
        };
        let mut keys = Vec::with_capacity(array.len());
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (index, elem) in array.iter().enumerate() {
            let elem_key = format!("{key_path}[{index}]");
            let elem_span = elem.span().or_else(|| action_span.clone());
            let Some(raw) = elem.as_str() else {
                return Err(r.err(
                    &elem_key,
                    elem_span,
                    format!("expected string, found {}", elem.type_name()),
                ));
            };
            let canonical =
                normalize_key(raw).map_err(|msg| r.err(&elem_key, elem_span.clone(), msg))?;
            if let Some(first) = seen.insert(canonical, index) {
                return Err(r.err(
                    &elem_key,
                    elem_span,
                    format!("duplicate key {raw:?} (already listed at index {first})"),
                ));
            }
            keys.push(raw.to_string());
        }
        key_lines.insert(action.to_string(), r.line_of(action_span));
        overrides.insert(action.to_string(), keys);
    }
    Ok(overrides)
}

fn validate_keys(
    r: &Reader<'_>,
    config: &Config,
    key_lines: &BTreeMap<String, usize>,
) -> Result<(), ConfigError> {
    // canonical key -> Vec<(action, line in config file if overridden)>
    let mut bindings: BTreeMap<String, Vec<(String, Option<usize>)>> = BTreeMap::new();
    for &action in KEY_ACTIONS {
        let line = key_lines.get(action).copied();
        let keys: Vec<String> = match config.keys.get(action) {
            Some(keys) => keys.clone(),
            None => default_keys_for(action)
                .iter()
                .map(|k| (*k).to_string())
                .collect(),
        };
        let mut local: HashMap<String, usize> = HashMap::new();
        for (index, raw) in keys.iter().enumerate() {
            let canonical = normalize_key(raw).map_err(|msg| ConfigError {
                file: r.file.to_string(),
                line: line.unwrap_or(1),
                key: Some(format!("keys.{action}[{index}]")),
                message: msg,
            })?;
            if let Some(first) = local.insert(canonical.clone(), index) {
                return Err(ConfigError {
                    file: r.file.to_string(),
                    line: line.unwrap_or(1),
                    key: Some(format!("keys.{action}[{index}]")),
                    message: format!("duplicate key {raw:?} (already listed at index {first})"),
                });
            }
            bindings
                .entry(canonical)
                .or_default()
                .push((action.to_string(), line));
        }
    }

    for (canonical, list) in &bindings {
        if list.len() > 1 {
            let (first_action, first_line) = &list[0];
            let (second_action, second_line) = &list[1];
            let (culprit, culprit_line) = if second_line.is_some() {
                (second_action, *second_line)
            } else {
                (first_action, *first_line)
            };
            let first_loc = match first_line {
                Some(l) => format!("line {l}"),
                None => "default binding".to_string(),
            };
            let second_loc = match second_line {
                Some(l) => format!("line {l}"),
                None => "default binding".to_string(),
            };
            return Err(ConfigError {
                file: r.file.to_string(),
                line: culprit_line.unwrap_or(1),
                key: Some(format!("keys.{culprit}")),
                message: format!(
                    "key {:?} is bound to both {:?} ({}) and {:?} ({})",
                    canonical, first_action, first_loc, second_action, second_loc
                ),
            });
        }
    }
    Ok(())
}

/// Parse and validate configuration TOML text.
///
/// `file` is only used for error/warning prefixes (e.g. the config path).
pub fn parse_str(text: &str, file: &str) -> Result<ParsedConfig, ConfigError> {
    // `ImDocument` keeps source spans (line numbers for warnings/errors);
    // `DocumentMut` strips them, so only use that for editing.
    let doc: ImDocument<&str> = ImDocument::parse(text).map_err(|e: toml_edit::TomlError| {
        let span = e.span();
        ConfigError {
            file: file.to_string(),
            line: line_of_span(text, span.as_ref()),
            key: None,
            message: format!("invalid TOML: {}", e.message()),
        }
    })?;

    let mut reader = Reader {
        file,
        text,
        warnings: Vec::new(),
    };
    let mut config = Config::default();
    let root = doc.as_table();

    for (name, item) in root.iter() {
        let span = root
            .key(name)
            .and_then(|k| k.span())
            .or_else(|| item.span());
        match name {
            "lang" => {
                let raw = reader.as_str("lang", span.clone(), item)?;
                config.lang = parse_lang_strict(&raw).ok_or_else(|| {
                    reader.err("lang", span, format!("invalid value {raw:?}; allowed: cn | en"))
                })?;
            }
            "theme" => {
                let theme = reader.as_str("theme", span.clone(), item)?;
                if theme.is_empty() {
                    return Err(reader.err(
                        "theme",
                        span,
                        "must not be empty (use \"auto\" for automatic)",
                    ));
                }
                config.theme = theme;
            }
            "theme_auto_dark" | "theme_auto_light" => {
                let value = reader.as_str(name, span.clone(), item)?;
                if value.is_empty() {
                    return Err(reader.err(name, span, "must not be empty"));
                }
                if name == "theme_auto_dark" {
                    config.theme_auto_dark = value;
                } else {
                    config.theme_auto_light = value;
                }
            }
            "playback" => {
                let table = expect_table(&reader, "playback", span, item)?;
                parse_playback(&mut reader, table, &mut config.playback)?;
            }
            "audio" => {
                let table = expect_table(&reader, "audio", span, item)?;
                parse_audio(&mut reader, table, &mut config.audio)?;
            }
            "library" => {
                let table = expect_table(&reader, "library", span, item)?;
                parse_library(&mut reader, table, &mut config.library)?;
            }
            "graphics" => {
                let table = expect_table(&reader, "graphics", span, item)?;
                parse_graphics(&mut reader, table, &mut config.graphics)?;
            }
            "lyrics" => {
                let table = expect_table(&reader, "lyrics", span, item)?;
                parse_lyrics(&mut reader, table, &mut config.lyrics)?;
            }
            "session" => {
                let table = expect_table(&reader, "session", span, item)?;
                parse_session(&mut reader, table, &mut config.session)?;
            }
            "integration" => {
                let table = expect_table(&reader, "integration", span, item)?;
                parse_integration(&mut reader, table, &mut config.integration)?;
            }
            "ui" => {
                let table = expect_table(&reader, "ui", span, item)?;
                parse_ui(&mut reader, table, &mut config.ui)?;
            }
            "keys" => {
                let mut key_lines = BTreeMap::new();
                config.keys = parse_keys(&mut reader, span, item, &mut key_lines)?;
                validate_keys(&reader, &config, &key_lines)?;
            }
            _ => reader.warn(name, span, "unknown key (ignored)"),
        }
    }

    Ok(ParsedConfig {
        config,
        warnings: reader.warnings,
    })
}

// ---------------------------------------------------------------------------
// Path resolution (docs/config.md §2)
// ---------------------------------------------------------------------------

/// Raw environment inputs for path resolution. Injecting this instead of
/// reading `std::env` keeps tests hermetic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathEnv {
    pub home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub ym_config_dir: Option<PathBuf>,
}

impl PathEnv {
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty());
        Self {
            home,
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            ym_config_dir: std::env::var_os("YM_CONFIG_DIR").map(PathBuf::from),
        }
    }

    /// Resolve all paths. Priority: absolute `YM_CONFIG_DIR` >
    /// absolute `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`.
    pub fn paths(&self) -> Option<Paths> {
        let home = self.home.as_ref()?;
        let config_base = self
            .ym_config_dir
            .as_ref()
            .filter(|p| p.is_absolute())
            .cloned()
            .or_else(|| {
                self.xdg_config_home
                    .as_ref()
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("ym"))
            })
            .unwrap_or_else(|| home.join(".config").join("ym"));
        let legacy_base = self
            .xdg_config_home
            .as_ref()
            .filter(|p| p.is_absolute())
            .cloned()
            .unwrap_or_else(|| home.join(".config"));

        let config_root = config_base.join("ymp");
        let config_toml = config_root.join("config.toml");
        Some(Paths {
            config_root,
            config_toml,
            legacy_config: Some(legacy_base.join("ymp").join("config")),
            state_root: home.join(".local").join("state").join("ym").join("ymp"),
            cache_root: home.join(".cache").join("ym").join("ymp"),
        })
    }
}

/// Concrete paths for ymp's config, state and cache files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    config_root: PathBuf,
    config_toml: PathBuf,
    legacy_config: Option<PathBuf>,
    state_root: PathBuf,
    cache_root: PathBuf,
}

impl Paths {
    /// Paths from the current process environment, if HOME is available.
    pub fn from_env() -> Option<Self> {
        PathEnv::from_env().paths()
    }

    /// Paths for a synthetic home directory (used by tests).
    pub fn from_home(home: &Path) -> Self {
        PathEnv {
            home: Some(home.to_path_buf()),
            ..PathEnv::default()
        }
        .paths()
        .expect("a home directory always resolves paths")
    }

    /// Apply `--config-dir <DIR>` (equivalent to a temporary `YM_CONFIG_DIR`,
    /// so config.toml lives at `<DIR>/ymp/config.toml`) and `--config <FILE>`
    /// (single-use config file; disables legacy migration).
    pub fn with_overrides(mut self, config: Option<&Path>, config_dir: Option<&Path>) -> Self {
        if let Some(dir) = config_dir {
            self.config_root = dir.join("ymp");
            self.config_toml = self.config_root.join("config.toml");
        }
        if let Some(file) = config {
            self.config_toml = file.to_path_buf();
            self.legacy_config = None;
        }
        self
    }

    /// `~/.config/ym/ymp` (or the `YM_CONFIG_DIR` / `--config-dir` equivalent).
    pub fn config_root(&self) -> &Path {
        &self.config_root
    }

    /// `.../ymp/config.toml` (or the `--config` override).
    pub fn config_file(&self) -> &Path {
        &self.config_toml
    }

    /// Legacy `~/.config/ymp/config` (absent when `--config` was used).
    pub fn legacy_config_file(&self) -> Option<&Path> {
        self.legacy_config.as_deref()
    }

    /// `~/.local/state/ym/ymp`.
    pub fn state_dir(&self) -> &Path {
        &self.state_root
    }

    /// `~/.cache/ym/ymp`.
    pub fn cache_dir(&self) -> &Path {        &self.cache_root
    }

    pub fn themes_dir(&self) -> PathBuf {
        self.config_root.join("themes")
    }

    /// `~/.config/ym/ymp/backgrounds` — drop background images here and
    /// reference them by relative name from a theme file.
    pub fn backgrounds_dir(&self) -> PathBuf {
        self.config_root.join("backgrounds")
    }

    /// Kitty transcode cache for background images, kept inside the config
    /// directory as requested (`backgrounds/.kitty`).
    pub fn background_cache_dir(&self) -> PathBuf {
        self.backgrounds_dir().join(".kitty")
    }

    pub fn playlists_dir(&self) -> PathBuf {
        self.config_root.join("playlists")
    }

    pub fn run_dir(&self) -> PathBuf {
        self.state_root.join("run")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.state_root.join("sessions")
    }

    pub fn session_lock(&self, session: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session}.lock"))
    }

    pub fn session_state(&self, session: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session}.json"))
    }

    /// Unix socket path for a session. If the preferred path exceeds the
    /// portable Unix-domain limit (~104 bytes), fall back to
    /// `/tmp/ym-<uid>/ymp/<session>.sock` (docs/config.md §2).
    pub fn session_socket(&self, session: &str) -> PathBuf {
        let preferred = self.run_dir().join(format!("{session}.sock"));
        if preferred.as_os_str().as_encoded_bytes().len() > 100 {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/ym-{uid}/ymp")).join(format!("{session}.sock"))
        } else {
            preferred
        }
    }

    /// `~/.cache/ym/ymp/index.sqlite`.
    pub fn index_cache(&self) -> PathBuf {
        self.cache_root.join("index.sqlite")
    }
}

/// Environment-resolved new config file path (`.../ym/ymp/config.toml`).
pub fn path() -> Option<PathBuf> {
    Paths::from_env().map(|p| p.config_toml)
}

pub fn config_path() -> Option<PathBuf> {
    path()
}

pub fn legacy_config_path() -> Option<PathBuf> {
    Paths::from_env().and_then(|p| p.legacy_config)
}

pub fn state_dir() -> Option<PathBuf> {
    Paths::from_env().map(|p| p.state_root)
}

pub fn cache_dir() -> Option<PathBuf> {
    Paths::from_env().map(|p| p.cache_root)
}

// ---------------------------------------------------------------------------
// Loading, legacy migration and `lang` read/write
// ---------------------------------------------------------------------------

/// Load the configuration using environment-resolved paths.
pub fn load() -> Result<LoadedConfig, ConfigError> {
    let paths = Paths::from_env().ok_or_else(|| {
        ConfigError::plain("cannot determine config directory: HOME is not set")
    })?;
    load_from_paths(&paths)
}

/// Load the configuration for explicit paths (injectable for tests).
///
/// If `config.toml` is missing but the legacy file exists with a valid
/// `lang`, a minimal new config is written (copying leading comments) while
/// the legacy file stays untouched. If writing fails, the legacy `lang`
/// still applies and a warning is returned.
pub fn load_from_paths(paths: &Paths) -> Result<LoadedConfig, ConfigError> {
    let file_str = paths.config_toml.to_string_lossy().into_owned();
    if paths.config_toml.exists() {
        let text = std::fs::read_to_string(&paths.config_toml)
            .map_err(|e| ConfigError::io(&file_str, e))?;
        let parsed = parse_str(&text, &file_str)?;
        return Ok(LoadedConfig {
            config: parsed.config,
            warnings: parsed.warnings,
            path: paths.config_toml.clone(),
            exists: true,
            migrated_from: None,
        });
    }

    if let Some(legacy) = &paths.legacy_config {
        if legacy.exists() {
            if let Ok(old_text) = std::fs::read_to_string(legacy) {
                let legacy_file = legacy.to_string_lossy().into_owned();
                let (lang, invalid) = parse_legacy_lang(&old_text);
                if let Some(lang) = lang {
                    let mut config = Config::default();
                    config.lang = lang;
                    return match migrate_legacy(paths, &old_text, lang) {
                        Ok(()) => Ok(LoadedConfig {
                            config,
                            warnings: Vec::new(),
                            path: paths.config_toml.clone(),
                            exists: true,
                            migrated_from: Some(legacy.clone()),
                        }),
                        Err(e) => {
                            let warning = ConfigWarning {
                                file: legacy_file,
                                line: 1,
                                key: "lang".to_string(),
                                message: format!(
                                    "could not migrate legacy config to {}: {e}",
                                    paths.config_toml.display()
                                ),
                            };
                            Ok(LoadedConfig {
                                config,
                                warnings: vec![warning],
                                path: paths.config_toml.clone(),
                                exists: false,
                                migrated_from: Some(legacy.clone()),
                            })
                        }
                    };
                }
                let mut warnings = Vec::new();
                if let Some((line, value)) = invalid {
                    warnings.push(ConfigWarning {
                        file: legacy_file,
                        line,
                        key: "lang".to_string(),
                        message: format!("invalid legacy lang value {value:?} (ignored)"),
                    });
                }
                return Ok(LoadedConfig {
                    config: Config::default(),
                    warnings,
                    path: paths.config_toml.clone(),
                    exists: false,
                    migrated_from: None,
                });
            }
        }
    }

    Ok(LoadedConfig {
        config: Config::default(),
        warnings: Vec::new(),
        path: paths.config_toml.clone(),
        exists: false,
        migrated_from: None,
    })
}

/// Parse the old `key = value` config, returning `lang` and the line/value of
/// an invalid `lang` entry (for a warning).
fn parse_legacy_lang(text: &str) -> (Option<Lang>, Option<(usize, String)>) {
    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        let bare = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = bare.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("lang") {
            let value = value.trim();
            return match Lang::parse(value) {
                Some(lang) => (Some(lang), None),
                None => (None, Some((line_no, value.to_string()))),
            };
        }
    }
    (None, None)
}

/// Build the migrated `config.toml` body: leading comment/blank lines from
/// the legacy file are preserved, followed by `lang = "xx"`.
pub fn migrated_config_content(legacy_text: &str, lang: Lang) -> String {
    let mut header = String::new();
    for line in legacy_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            header.push_str(line);
            header.push('\n');
        } else {
            break;
        }
    }
    if header.trim().is_empty() {
        header = "# ymp preferences\n".to_string();
    }
    format!("{header}lang = \"{}\"\n", lang.code())
}

fn migrate_legacy(paths: &Paths, legacy_text: &str, lang: Lang) -> std::io::Result<()> {
    let content = migrated_config_content(legacy_text, lang);
    write_atomic(&paths.config_toml, content.as_bytes())
}

fn lang_from_config_text(text: &str) -> Option<Lang> {
    let doc: DocumentMut = text.parse().ok()?;
    let raw = doc.as_table().get("lang")?.as_str()?;
    parse_lang_strict(raw)
}

/// Language stored on disk, if the config exists and says something valid.
///
/// Reads the new `config.toml`; when only the legacy `~/.config/ymp/config`
/// exists, migrates its `lang` (without deleting the old file) and returns
/// it even if the migration write fails.
pub fn read_lang() -> Option<Lang> {
    let paths = Paths::from_env()?;
    read_lang_from_paths(&paths)
}

pub fn read_lang_from_paths(paths: &Paths) -> Option<Lang> {
    if paths.config_toml.exists() {
        let text = std::fs::read_to_string(&paths.config_toml).ok()?;
        return lang_from_config_text(&text);
    }
    if let Some(legacy) = &paths.legacy_config {
        if legacy.exists() {
            if let Ok(old_text) = std::fs::read_to_string(legacy) {
                let (lang, _) = parse_legacy_lang(&old_text);
                if let Some(lang) = lang {
                    let _ = migrate_legacy(paths, &old_text, lang);
                    return Some(lang);
                }
            }
        }
    }
    None
}

/// Remember the language in the new `config.toml` (comment-preserving).
pub fn write_lang(lang: Lang) -> std::io::Result<PathBuf> {
    let paths = Paths::from_env().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no HOME or XDG_CONFIG_HOME",
        )
    })?;
    write_lang_to_paths(&paths, lang)
}

pub fn write_lang_to_paths(paths: &Paths, lang: Lang) -> std::io::Result<PathBuf> {
    write_lang_to_file(&paths.config_toml, lang)
}

/// Update only `lang` in `config.toml`, preserving other keys, comments and
/// ordering; creates the file/directory when missing. Atomic write.
pub fn write_lang_to_file(path: &Path, lang: Lang) -> std::io::Result<PathBuf> {
    let content = match std::fs::read_to_string(path) {
        Ok(old) => update_lang_in_toml(&old, lang)
            .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidData, msg))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("# ymp preferences\nlang = \"{}\"\n", lang.code())
        }
        Err(e) => return Err(e),
    };
    write_atomic(path, content.as_bytes())?;
    Ok(path.to_path_buf())
}

fn update_lang_in_toml(old: &str, lang: Lang) -> Result<String, String> {
    let mut doc: DocumentMut = old
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("existing config is not valid TOML: {}", e.message()))?;
    if doc.as_table().contains_key("lang") {
        let item = doc
            .as_table_mut()
            .get_mut("lang")
            .ok_or_else(|| "missing lang key".to_string())?;
        let old_decor = item.as_value().map(|v| v.decor().clone());
        let mut new_value = Value::String(toml_edit::Formatted::new(lang.code().to_string()));
        if let Some(decor) = old_decor {
            *new_value.decor_mut() = decor;
        }
        *item = Item::Value(new_value);
        Ok(doc.to_string())
    } else {
        // No top-level lang yet: insert it after leading comments, before the
        // first key or table header, keeping all existing text byte-for-byte.
        Ok(insert_top_level_lang(old, lang.code()))
    }
}

fn insert_top_level_lang(old: &str, code: &str) -> String {
    let mut offset = 0usize;
    for line in old.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            offset += line.len();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(old.len() + 16);
    out.push_str(&old[..offset]);
    if offset > 0 && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("lang = \"{code}\"\n"));
    out.push_str(&old[offset..]);
    out
}

/// Update only `theme` in config.toml, preserving other keys, comments and
/// ordering; creates the file/directory when missing. Atomic write.
pub fn write_theme_to_paths(paths: &Paths, theme: &str) -> std::io::Result<PathBuf> {
    write_theme_to_file(&paths.config_toml, theme)
}

pub fn write_theme_to_file(path: &Path, theme: &str) -> std::io::Result<PathBuf> {
    let content = match std::fs::read_to_string(path) {
        Ok(old) => update_string_key_in_toml(&old, "theme", theme)
            .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidData, msg))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("# ymp preferences\ntheme = \"{}\"\n", escape_toml(theme))
        }
        Err(e) => return Err(e),
    };
    write_atomic(path, content.as_bytes())?;
    Ok(path.to_path_buf())
}

fn escape_toml(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn update_string_key_in_toml(old: &str, key: &str, value: &str) -> Result<String, String> {
    let mut doc: DocumentMut = old
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("existing config is not valid TOML: {}", e.message()))?;
    if doc.as_table().contains_key(key) {
        let item = doc
            .as_table_mut()
            .get_mut(key)
            .ok_or_else(|| format!("missing {key} key"))?;
        let old_decor = item.as_value().map(|v| v.decor().clone());
        let mut new_value = toml_edit::Value::String(toml_edit::Formatted::new(value.to_string()));
        if let Some(decor) = old_decor {
            *new_value.decor_mut() = decor;
        }
        *item = Item::Value(new_value);
        Ok(doc.to_string())
    } else {
        Ok(insert_top_level_key(old, key, &format!("\"{}\"", escape_toml(value))))
    }
}

fn insert_top_level_key(old: &str, key: &str, rendered_value: &str) -> String {
    let mut offset = 0usize;
    for line in old.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            offset += line.len();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(old.len() + 32);
    out.push_str(&old[..offset]);
    if offset > 0 && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("{key} = {rendered_value}\n"));
    out.push_str(&old[offset..]);
    out
}

/// Write a boolean under `[ui]` (e.g. `mouse`), preserving comments and keys.
pub fn write_ui_bool_to_paths(paths: &Paths, key: &str, value: bool) -> std::io::Result<PathBuf> {
    write_ui_value(paths, key, Value::from(value))
}

/// Write a string under `[ui]` (e.g. `animations`, `background`).
pub fn write_ui_string_to_paths(paths: &Paths, key: &str, value: &str) -> std::io::Result<PathBuf> {
    write_ui_value(paths, key, Value::from(value))
}

fn write_ui_value(paths: &Paths, key: &str, value: Value) -> std::io::Result<PathBuf> {
    let path = &paths.config_toml;
    let content = match std::fs::read_to_string(path) {
        Ok(old) => {
            let mut doc: DocumentMut = old.parse().map_err(|e: toml_edit::TomlError| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("existing config is not valid TOML: {}", e.message()),
                )
            })?;
            let root = doc.as_table_mut();
            if !root.contains_key("ui") {
                let mut table = toml_edit::Table::new();
                table.set_implicit(false);
                root.insert("ui", Item::Table(table));
            }
            let ui = root
                .get_mut("ui")
                .and_then(|item| item.as_table_mut())
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "existing config has a non-table [ui]",
                    )
                })?;
            if let Some(existing) = ui.get_mut(key) {
                let decor = existing.as_value().map(|v| v.decor().clone());
                let mut new_value = value;
                if let Some(decor) = decor {
                    *new_value.decor_mut() = decor;
                }
                *existing = Item::Value(new_value);
            } else {
                ui.insert(key, Item::Value(value));
            }
            doc.to_string()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("# ymp preferences\n\n[ui]\n{key} = {value}\n")
        }
        Err(e) => return Err(e),
    };
    write_atomic(path, content.as_bytes())?;
    Ok(path.to_path_buf())
}

/// Set `[graphics] kitty_z` in config.toml, preserving other keys, comments
/// and ordering; creates the file/directory when missing. Atomic write.
/// When the key already holds `value`, the file is left byte-for-byte untouched.
pub fn write_kitty_z_to_paths(paths: &Paths, value: KittyZ) -> std::io::Result<PathBuf> {
    write_kitty_z_to_file(&paths.config_toml, value)
}

pub fn write_kitty_z_to_file(path: &Path, value: KittyZ) -> std::io::Result<PathBuf> {
    let content = match std::fs::read_to_string(path) {
        Ok(old) => match update_graphics_kitty_z_in_toml(&old, value)
            .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidData, msg))?
        {
            Some(updated) => updated,
            None => return Ok(path.to_path_buf()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!(
                "# ymp preferences\n\n[graphics]\nkitty_z = \"{}\"\n",
                value.as_str()
            )
        }
        Err(e) => return Err(e),
    };
    write_atomic(path, content.as_bytes())?;
    Ok(path.to_path_buf())
}

/// Rewrite only `[graphics] kitty_z`. Returns `Ok(None)` when it already
/// equals `value`, so callers can skip touching the file.
fn update_graphics_kitty_z_in_toml(old: &str, value: KittyZ) -> Result<Option<String>, String> {
    let mut doc: DocumentMut = old
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("existing config is not valid TOML: {}", e.message()))?;
    let root = doc.as_table_mut();
    if !root.contains_key("graphics") {
        // Append a fresh [graphics] section, keeping every existing byte
        // (comments, ordering, blank lines) intact.
        let mut out = String::with_capacity(old.len() + 32);
        out.push_str(old);
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str("[graphics]\n");
        out.push_str(&format!("kitty_z = \"{}\"\n", value.as_str()));
        return Ok(Some(out));
    }
    let graphics = root
        .get_mut("graphics")
        .and_then(|item| item.as_table_mut())
        .ok_or_else(|| "existing config has a non-table [graphics]".to_string())?;
    if let Some(existing) = graphics.get_mut("kitty_z") {
        if existing.as_str() == Some(value.as_str()) {
            return Ok(None);
        }
        let decor = existing.as_value().map(|v| v.decor().clone());
        let mut new_value = Value::String(toml_edit::Formatted::new(value.as_str().to_string()));
        if let Some(decor) = decor {
            *new_value.decor_mut() = decor;
        }
        *existing = Item::Value(new_value);
    } else {
        let new_value = Value::String(toml_edit::Formatted::new(value.as_str().to_string()));
        graphics.insert("kitty_z", Item::Value(new_value));
    }
    Ok(Some(doc.to_string()))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{}", std::process::id(), seq));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Full default configuration output for `--print-default-config`
/// (matches docs/ymp.md §8.2).
pub const DEFAULT_CONFIG_TOML: &str = r#"# ~/.config/ym/ymp/config.toml
lang = "cn"                       # cn | en；ymp --lang 会写回此字段
theme = "auto"                    # auto 跟随终端深浅色；或 themes/ 下的主题名
theme_auto_dark = "midnight"     # theme = "auto" 且终端为深色时使用的主题名
theme_auto_light = "paper"       # theme = "auto" 且终端为浅色时使用的主题名

[playback]
default_mode = "seq"              # seq | rev | shuffle | one | all
volume = 80                       # 0..100；会话中调整写回会话快照，不改文件
volume_curve = "perceptual"       # linear | perceptual
volume_step = 5                   # 1..25
seek_step_secs = 5                # 1..60
seek_long_step_secs = 30          # 5..600
resume = true                     # daemon 新启/重启时恢复上次队列与位置（暂停态）
restore_playback = false          # 恢复会话后是否自动继续播放
follow_playing = true             # 切歌时列表跟随当前曲
history_limit = 100               # 0..1000；用于 prev 回退
gapless = true
preload = true
crossfade_ms = 0                  # 0..15000；>0 时覆盖 gapless
replaygain = "off"                # off | track | album
replaygain_preamp_db = 0.0        # -15.0..15.0
replaygain_prevent_clipping = true

[audio]
device = "default"                # "default" 或设备名/UID；ymp --list-devices 查看
sample_rate = "auto"              # auto | 44100 | 48000 | 96000
resampler_quality = "high"        # high | medium（仅在需要重采样时生效）
output_buffer_ms = 150            # 50..500
decode_ahead_ms = 3000            # 1000..10000

[library]
default_dir = ""                  # "" = 当前目录；支持 ~ 展开
recursive = true
max_depth = 16                    # 1..64
follow_symlinks = false
ignore_hidden = true
ignore_dirs = [".git", "node_modules", ".Trash"]
extensions = ["mp3", "flac", "m4a", "aac", "alac", "wav", "aiff", "ogg", "oga", "opus"]
cover_names = ["cover", "folder", "front", "album", "albumart", "artwork", "folderart"]
cover_extensions = ["jpg", "jpeg", "png", "webp"]
sort = "album"                    # album | artist | title | year | path | track
sort_reverse = false
watch = false                     # FSEvents 增量监听
index_cache = true
metadata_threads = 0              # 0 = 自动

[graphics]
backend = "auto"                  # auto | kitty | iterm | blocks | off
guide = "once"                    # once | always | never
cover = true
cover_min_width = 58              # 内容区宽度低于此值不画封面
cover_min_height = 12
cover_max_cols = 36               # 0 = 不限制
cell_aspect = "auto"              # "auto" 或数字字符串/浮点，例如 2.1
cover_cache_items = 64            # 1..512
cover_cache_mb = 96               # 8..1024
kitty_transport = "auto"          # auto | direct | shm
spectrum = true
spectrum_bands = 16               # 8..64
spectrum_fps = 30                 # 5..60
spectrum_smoothing = 0.6          # 0.0..0.95
kitty_z = "auto"                 # auto | on | off；负 z 让封面画在文字之下（浮层可直接遮挡）
kitty_z_index = -1100000000      # -2147483648..0；与终端背景图冲突时调整
spectrum_rows = 6                # 1..12
spectrum_style = "bars"          # bars | peaks | dots

[lyrics]
enabled = true
search_sidecar = true
offset_ms = 0                     # -5000..5000

[session]
background = true                 # false = 关 UI 即停播（旧行为）
idle_exit_secs = 1800             # 0 = 不自动退出
autosave_secs = 10                # 1..300

[integration]
now_playing = true
media_keys = true
notifications = false

[ui]
time_format = "auto"              # auto | mm:ss | h:mm:ss
show_help_hints = true
toast_ms = 3000                   # 500..20000
mouse = true
progress_click_seek = true
scroll_lines = 3                  # 1..20
icons = "auto"                   # auto | unicode | nerd | ascii
animations = "auto"              # auto | on | off
reduce_motion = false            # 等价 animations = "off"（别名，不叠加）
max_fps = 30                     # 5..60
led_breathing = false
background = "terminal"          # terminal | solid | tint
progress_style = "scale"         # scale | bar | minimal
header_stats = true
toast_position = "bottom"        # bottom | top
density = "cozy"                 # compact | cozy | roomy
layout = "auto"                  # auto | columns | single
stage = "cover"                  # cover | lyrics | queue
show_cover_frame = false
lyrics_follow = true

# 键位：只写要覆盖的动作即可；完整动作集见 §4.7
# [keys]
# detach = ["q", "ctrl+c"]
# focus_cycle = ["w"]
# focus_prev = ["ctrl+left"]
# stage_cycle = ["t"]
# command_palette = ["ctrl+k"]
# open_dir = ["ctrl+o"]
# view_all = ["alt+1"]
# view_albums = ["alt+2"]
# view_artists = ["alt+3"]
# view_folders = ["alt+4"]
"#;

/// Default configuration text for `--print-default-config`.
pub fn default_config_toml() -> &'static str {
    DEFAULT_CONFIG_TOML
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;

    fn parse(text: &str) -> Result<ParsedConfig, ConfigError> {
        parse_str(text, "/tmp/test.toml")
    }

    fn expect_err(text: &str, key: &str, needle: &str, line: usize) -> ConfigError {
        let err = parse_str(text, "/x/config.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some(key), "{err}");
        assert_eq!(err.line, line, "{err}");
        assert!(
            err.message.contains(needle),
            "message {:?} missing {:?}",
            err.message,
            needle
        );
        let rendered = err.to_string();
        assert!(
            rendered.starts_with(&format!("/x/config.toml:{line}: {key}:")),
            "{rendered}"
        );
        err
    }

    #[test]
    fn default_config_output_parses_to_defaults() {
        let parsed = parse_str(DEFAULT_CONFIG_TOML, "default.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config, Config::default());
        assert_eq!(default_config_toml(), DEFAULT_CONFIG_TOML);
        assert!(DEFAULT_CONFIG_TOML.starts_with("# ~/.config/ym/ymp/config.toml\n"));
        assert!(DEFAULT_CONFIG_TOML.contains("[keys]"));
        // Spot-check a few values against docs/ymp.md §8.2.
        let c = Config::default();
        assert_eq!(c.lang, Lang::Cn);
        assert_eq!(c.theme, "auto");
        assert_eq!(c.playback.volume, 80);
        assert_eq!(c.playback.default_mode, Preset::Seq);
        assert_eq!(c.audio.device, "default");
        assert_eq!(c.graphics.cell_aspect, CellAspect::Auto);
        assert_eq!(c.graphics.spectrum_smoothing, 0.6);
        assert_eq!(c.library.extensions.len(), 10);
        assert_eq!(c.library.cover_names.len(), 7);
        assert_eq!(c.session.idle_exit_secs, 1800);
        assert!(c.keys.is_empty());
    }

    #[test]
    fn default_keymap_covers_every_action_without_conflicts() {
        assert_eq!(KEY_ACTIONS.len(), DEFAULT_KEYS.len());
        for (index, action) in KEY_ACTIONS.iter().enumerate() {
            assert_eq!(*action, DEFAULT_KEYS[index].0);
        }
        let keymap = Config::default().effective_keymap();
        assert_eq!(keymap.len(), KEY_ACTIONS.len());
        let mut seen: HashSet<String> = HashSet::new();
        for action in KEY_ACTIONS {
            let keys = &keymap[*action];
            assert!(!keys.is_empty(), "no default keys for {action}");
            for key in keys {
                let canonical = normalize_key(key).unwrap_or_else(|e| panic!("{action}: {key}: {e}"));
                assert!(
                    seen.insert(canonical.clone()),
                    "default key conflict on {canonical} ({action} / {key})"
                );
            }
        }
    }

    #[test]
    fn key_normalization_accepts_config_syntax() {
        assert_eq!(normalize_key("g").unwrap(), "g");
        assert_eq!(normalize_key("G").unwrap(), "G");
        assert_eq!(normalize_key("?").unwrap(), "?");
        assert_eq!(normalize_key("+").unwrap(), "+");
        assert_eq!(normalize_key("space").unwrap(), "space");
        assert_eq!(normalize_key("enter").unwrap(), "enter");
        assert_eq!(normalize_key("f12").unwrap(), "f12");
        assert_eq!(normalize_key("ctrl+c").unwrap(), "ctrl+c");
        assert_eq!(normalize_key("shift+tab").unwrap(), "shift+tab");
        assert_eq!(normalize_key("backtab").unwrap(), "shift+tab");
        assert_eq!(normalize_key("ctrl+backtab").unwrap(), "ctrl+shift+tab");
        assert_eq!(normalize_key("ctrl+shift+a").unwrap(), "ctrl+shift+a");
        assert_eq!(normalize_key("ctrl+alt+shift+f5").unwrap(), "ctrl+alt+shift+f5");

        for bad in [
            "",
            "nope",
            "ctrl+",
            "shift+ctrl+a",
            "ctrl+ctrl+a",
            "super+a",
            "ctrl+shift",
            "F5",
            "space+enter",
        ] {
            assert!(normalize_key(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn path_resolution_priority_and_helpers() {
        let home = Path::new("/Users/test");
        let base = PathEnv {
            home: Some(home.into()),
            ..PathEnv::default()
        };
        let p = base.paths().unwrap();
        assert_eq!(p.config_file(), Path::new("/Users/test/.config/ym/ymp/config.toml"));
        assert_eq!(p.config_root(), Path::new("/Users/test/.config/ym/ymp"));
        assert_eq!(
            p.legacy_config_file(),
            Some(Path::new("/Users/test/.config/ymp/config"))
        );
        assert_eq!(p.state_dir(), Path::new("/Users/test/.local/state/ym/ymp"));
        assert_eq!(p.cache_dir(), Path::new("/Users/test/.cache/ym/ymp"));
        assert_eq!(p.themes_dir(), Path::new("/Users/test/.config/ym/ymp/themes"));
        assert_eq!(
            p.playlists_dir(),
            Path::new("/Users/test/.config/ym/ymp/playlists")
        );
        assert_eq!(p.run_dir(), Path::new("/Users/test/.local/state/ym/ymp/run"));
        assert_eq!(
            p.sessions_dir(),
            Path::new("/Users/test/.local/state/ym/ymp/sessions")
        );
        assert_eq!(
            p.session_lock("default"),
            Path::new("/Users/test/.local/state/ym/ymp/sessions/default.lock")
        );
        assert_eq!(
            p.session_state("default"),
            Path::new("/Users/test/.local/state/ym/ymp/sessions/default.json")
        );
        assert_eq!(
            p.session_socket("default"),
            Path::new("/Users/test/.local/state/ym/ymp/run/default.sock")
        );
        assert_eq!(p.index_cache(), Path::new("/Users/test/.cache/ym/ymp/index.sqlite"));

        // XDG_CONFIG_HOME/ym wins over HOME/.config/ym
        let xdg = PathEnv {
            home: Some(home.into()),
            xdg_config_home: Some("/xdg".into()),
            ..PathEnv::default()
        };
        let p = xdg.paths().unwrap();
        assert_eq!(p.config_file(), Path::new("/xdg/ym/ymp/config.toml"));
        assert_eq!(p.legacy_config_file(), Some(Path::new("/xdg/ymp/config")));

        // absolute YM_CONFIG_DIR wins over XDG_CONFIG_HOME
        let ym = PathEnv {
            home: Some(home.into()),
            xdg_config_home: Some("/xdg".into()),
            ym_config_dir: Some("/custom/ym".into()),
        };
        let p = ym.paths().unwrap();
        assert_eq!(p.config_file(), Path::new("/custom/ym/ymp/config.toml"));
        assert_eq!(p.state_dir(), Path::new("/Users/test/.local/state/ym/ymp"));
        assert_eq!(p.cache_dir(), Path::new("/Users/test/.cache/ym/ymp"));
        assert_eq!(p.legacy_config_file(), Some(Path::new("/xdg/ymp/config")));

        // relative env values are ignored
        let rel = PathEnv {
            home: Some(home.into()),
            xdg_config_home: Some("relative/xdg".into()),
            ym_config_dir: Some("relative/ym".into()),
        };
        let p = rel.paths().unwrap();
        assert_eq!(p.config_file(), Path::new("/Users/test/.config/ym/ymp/config.toml"));

        // HOME is required for state/cache resolution
        assert!(PathEnv {
            home: None,
            ym_config_dir: Some("/custom/ym".into()),
            ..PathEnv::default()
        }
        .paths()
        .is_none());

        // from_home helper matches the default environment layout
        let temp = tempfile::tempdir().unwrap();
        let p = Paths::from_home(temp.path());
        assert_eq!(p.config_file(), temp.path().join(".config/ym/ymp/config.toml"));
        assert_eq!(p.state_dir(), temp.path().join(".local/state/ym/ymp"));
        assert_eq!(p.cache_dir(), temp.path().join(".cache/ym/ymp"));
    }

    #[test]
    fn cli_path_overrides_match_config_md() {
        let base = Paths::from_home(Path::new("/home/u"));
        let p = base.clone().with_overrides(None, Some(Path::new("/tmp/cfg")));
        assert_eq!(p.config_file(), Path::new("/tmp/cfg/ymp/config.toml"));
        assert_eq!(p.config_root(), Path::new("/tmp/cfg/ymp"));
        assert_eq!(p.state_dir(), base.state_dir());
        assert_eq!(p.cache_dir(), base.cache_dir());

        let p = base
            .clone()
            .with_overrides(Some(Path::new("/etc/ymp.toml")), None);
        assert_eq!(p.config_file(), Path::new("/etc/ymp.toml"));
        assert_eq!(p.legacy_config_file(), None);
        assert_eq!(p.config_root(), base.config_root());
    }

    #[test]
    fn long_socket_paths_fall_back_to_tmp() {
        let deep = PathBuf::from("/").join("very-long-directory-name".repeat(8)).join("home");
        let p = Paths::from_home(&deep);
        let socket = p.session_socket("default");
        let rendered = socket.to_string_lossy();
        assert!(rendered.starts_with("/tmp/ym-"), "{rendered}");
        assert!(rendered.ends_with("/ymp/default.sock"), "{rendered}");
    }

    #[test]
    fn parses_full_config() {
        let text = r#"
lang = "en"
theme = "nord"

[playback]
default_mode = "shuffle"
volume = 55
volume_curve = "linear"
volume_step = 10
seek_step_secs = 15
seek_long_step_secs = 45
resume = false
restore_playback = true
follow_playing = false
history_limit = 0
gapless = false
preload = false
crossfade_ms = 1200
replaygain = "album"
replaygain_preamp_db = -3.5
replaygain_prevent_clipping = false

[audio]
device = "USB DAC"
sample_rate = 48000
resampler_quality = "medium"
output_buffer_ms = 200
decode_ahead_ms = 5000

[library]
default_dir = "~/Music"
recursive = false
max_depth = 8
follow_symlinks = true
ignore_hidden = false
ignore_dirs = ["tmp"]
extensions = ["mp3", "flac"]
cover_names = ["cover"]
cover_extensions = ["png"]
sort = "title"
sort_reverse = true
watch = true
index_cache = false
metadata_threads = 4

[graphics]
backend = "kitty"
guide = "always"
cover = false
cover_min_width = 40
cover_min_height = 8
cover_max_cols = 0
cell_aspect = 2.1
cover_cache_items = 32
cover_cache_mb = 64
kitty_transport = "direct"
spectrum = false
spectrum_bands = 32
spectrum_fps = 24
spectrum_smoothing = 0.25

[lyrics]
enabled = false
search_sidecar = false
offset_ms = -250

[session]
background = false
idle_exit_secs = 0
autosave_secs = 60

[integration]
now_playing = false
media_keys = false
notifications = true

[ui]
time_format = "h:mm:ss"
show_help_hints = false
toast_ms = 5000
mouse = false
progress_click_seek = false
scroll_lines = 7

[keys]
next = ["n", "tab"]
prev = []
play_pause = ["space"]
"#;
        let parsed = parse_str(text, "custom.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let c = parsed.config;
        assert_eq!(c.lang, Lang::En);
        assert_eq!(c.theme, "nord");

        assert_eq!(c.playback.default_mode, Preset::Shuffle);
        assert_eq!(c.playback.volume, 55);
        assert_eq!(c.playback.volume_curve, VolumeCurve::Linear);
        assert_eq!(c.playback.volume_step, 10);
        assert_eq!(c.playback.seek_step_secs, 15);
        assert_eq!(c.playback.seek_long_step_secs, 45);
        assert!(!c.playback.resume);
        assert!(c.playback.restore_playback);
        assert!(!c.playback.follow_playing);
        assert_eq!(c.playback.history_limit, 0);
        assert!(!c.playback.gapless);
        assert!(!c.playback.preload);
        assert_eq!(c.playback.crossfade_ms, 1200);
        assert_eq!(c.playback.replaygain, ReplayGain::Album);
        assert_eq!(c.playback.replaygain_preamp_db, -3.5);
        assert!(!c.playback.replaygain_prevent_clipping);

        assert_eq!(c.audio.device, "USB DAC");
        assert_eq!(c.audio.sample_rate, SampleRate::Hz(48000));
        assert_eq!(c.audio.resampler_quality, ResamplerQuality::Medium);
        assert_eq!(c.audio.output_buffer_ms, 200);
        assert_eq!(c.audio.decode_ahead_ms, 5000);

        assert_eq!(c.library.default_dir, "~/Music");
        assert!(!c.library.recursive);
        assert_eq!(c.library.max_depth, 8);
        assert!(c.library.follow_symlinks);
        assert!(!c.library.ignore_hidden);
        assert_eq!(c.library.ignore_dirs, vec!["tmp"]);
        assert_eq!(c.library.extensions, vec!["mp3", "flac"]);
        assert_eq!(c.library.cover_names, vec!["cover"]);
        assert_eq!(c.library.cover_extensions, vec!["png"]);
        assert_eq!(c.library.sort, LibrarySort::Title);
        assert!(c.library.sort_reverse);
        assert!(c.library.watch);
        assert!(!c.library.index_cache);
        assert_eq!(c.library.metadata_threads, 4);

        assert_eq!(c.graphics.backend, GraphicsBackend::Kitty);
        assert_eq!(c.graphics.guide, GuideMode::Always);
        assert!(!c.graphics.cover);
        assert_eq!(c.graphics.cover_min_width, 40);
        assert_eq!(c.graphics.cover_min_height, 8);
        assert_eq!(c.graphics.cover_max_cols, 0);
        assert_eq!(c.graphics.cell_aspect, CellAspect::Ratio(2.1));
        assert_eq!(c.graphics.cover_cache_items, 32);
        assert_eq!(c.graphics.cover_cache_mb, 64);
        assert_eq!(c.graphics.kitty_transport, KittyTransport::Direct);
        assert!(!c.graphics.spectrum);
        assert_eq!(c.graphics.spectrum_bands, 32);
        assert_eq!(c.graphics.spectrum_fps, 24);
        assert_eq!(c.graphics.spectrum_smoothing, 0.25);

        assert!(!c.lyrics.enabled);
        assert!(!c.lyrics.search_sidecar);
        assert_eq!(c.lyrics.offset_ms, -250);

        assert!(!c.session.background);
        assert_eq!(c.session.idle_exit_secs, 0);
        assert_eq!(c.session.autosave_secs, 60);

        assert!(!c.integration.now_playing);
        assert!(!c.integration.media_keys);
        assert!(c.integration.notifications);

        assert_eq!(c.ui.time_format, TimeFormat::HhMmSs);
        assert!(!c.ui.show_help_hints);
        assert_eq!(c.ui.toast_ms, 5000);
        assert!(!c.ui.mouse);
        assert!(!c.ui.progress_click_seek);
        assert_eq!(c.ui.scroll_lines, 7);

        let keys = c.effective_keymap();
        assert_eq!(keys["prev"], Vec::<String>::new());
        assert!(keys["prev"].is_empty());
        assert_eq!(keys["play_pause"], vec!["space"]);
        assert_eq!(keys["next"], vec!["n", "tab"]);
        assert_eq!(keys["detach"], vec!["q", "ctrl+c"]);
        assert_eq!(c.keys_for_action("prev"), Vec::<String>::new());

        // omitted fields keep defaults
        let partial = parse_str("[playback]\nvolume = 10\n", "p.toml").unwrap().config;
        assert_eq!(partial.playback.volume, 10);
        assert_eq!(partial.playback.volume_step, 5);
        assert_eq!(partial.ui, UiConfig::default());
        assert_eq!(partial.graphics, GraphicsConfig::default());
        assert_eq!(partial.audio, AudioConfig::default());
        assert_eq!(partial.library, LibraryConfig::default());
        assert_eq!(partial.lyrics, LyricsConfig::default());
        assert_eq!(partial.session, SessionConfig::default());
        assert_eq!(partial.integration, IntegrationConfig::default());

        // inline tables work too
        let inline = parse_str("playback = { volume = 33, default_mode = \"all\" }\n", "i.toml")
            .unwrap()
            .config;
        assert_eq!(inline.playback.volume, 33);
        assert_eq!(inline.playback.default_mode, Preset::All);
    }

    #[test]
    fn cell_aspect_and_sample_rate_variants() {
        let auto = parse("[graphics]\ncell_aspect = \"auto\"\n").unwrap().config;
        assert_eq!(auto.graphics.cell_aspect, CellAspect::Auto);
        let num = parse("[graphics]\ncell_aspect = 2.1\n").unwrap().config;
        assert_eq!(num.graphics.cell_aspect, CellAspect::Ratio(2.1));
        let str_num = parse("[graphics]\ncell_aspect = \"2.5\"\n").unwrap().config;
        assert_eq!(str_num.graphics.cell_aspect, CellAspect::Ratio(2.5));
        let int_num = parse("[graphics]\ncell_aspect = 2\n").unwrap().config;
        assert_eq!(int_num.graphics.cell_aspect, CellAspect::Ratio(2.0));
        assert_eq!(CellAspect::Auto.to_string(), "auto");
        assert_eq!(CellAspect::Ratio(2.5).ratio(), Some(2.5));

        for raw in ["22050", "-1", "0", "\"2.0x\"", "true"] {
            let text = format!("[graphics]\ncell_aspect = {raw}\n");
            let err = parse(&text).unwrap_err();
            assert_eq!(err.key.as_deref(), Some("graphics.cell_aspect"), "{raw}: {err}");
            assert_eq!(err.line, 2);
            assert!(err.message.contains("0.1..=20"), "{raw}: {err}");
        }

        for (raw, expected) in [
            ("\"auto\"", SampleRate::Auto),
            ("44100", SampleRate::Hz(44100)),
            ("48000", SampleRate::Hz(48000)),
            ("96000", SampleRate::Hz(96000)),
        ] {
            let text = format!("[audio]\nsample_rate = {raw}\n");
            let cfg = parse(&text).unwrap().config;
            assert_eq!(cfg.audio.sample_rate, expected);
        }
        for raw in ["22050", "-1", "\"48000\"", "\"fast\""] {
            let text = format!("[audio]\nsample_rate = {raw}\n");
            let err = parse(&text).unwrap_err();
            assert_eq!(err.key.as_deref(), Some("audio.sample_rate"));
            assert!(
                err.message.contains("auto | 44100 | 48000 | 96000"),
                "{err}"
            );
        }
    }

    #[test]
    fn unknown_keys_warn_with_line_numbers_and_do_not_fail() {
        let text = "lang = \"en\"\n\n[playback]\nvolume = 70\nfrobnicate = 1\n\n[mystery]\nfoo = \"bar\"\n\n[ui]\nbogus = true\n";
        let parsed = parse_str(text, "/etc/ymp/config.toml").unwrap();
        assert_eq!(parsed.config.lang, Lang::En);
        assert_eq!(parsed.config.playback.volume, 70);
        assert_eq!(parsed.warnings.len(), 3, "{:?}", parsed.warnings);
        assert_eq!(parsed.warnings[0].key, "playback.frobnicate");
        assert_eq!(parsed.warnings[0].line, 5);
        assert!(parsed.warnings[0]
            .to_string()
            .contains("/etc/ymp/config.toml:5: warning: playback.frobnicate"));
        assert!(parsed.warnings[0].to_string().contains("unknown key"));
        assert_eq!(parsed.warnings[1].key, "mystery");
        assert_eq!(parsed.warnings[1].line, 7);
        assert_eq!(parsed.warnings[2].key, "ui.bogus");
        assert_eq!(parsed.warnings[2].line, 11);
    }

    #[test]
    fn rejects_invalid_values_with_key_line_and_allowed_range() {
        expect_err("lang = \"fr\"\n", "lang", "cn | en", 1);
        expect_err("lang = 1\n", "lang", "expected string", 1);
        expect_err("theme = \"\"\n", "theme", "must not be empty", 1);

        expect_err("[playback]\nvolume = 101\n", "playback.volume", "0..=100", 2);
        expect_err("[playback]\nvolume = -1\n", "playback.volume", "0..=100", 2);
        expect_err("[playback]\nvolume = \"80\"\n", "playback.volume", "expected integer", 2);
        expect_err("[playback]\nvolume_step = 0\n", "playback.volume_step", "1..=25", 2);
        expect_err("[playback]\nseek_step_secs = 61\n", "playback.seek_step_secs", "1..=60", 2);
        expect_err(
            "[playback]\nseek_long_step_secs = 4\n",
            "playback.seek_long_step_secs",
            "5..=600",
            2,
        );
        expect_err(
            "[playback]\nhistory_limit = 1001\n",
            "playback.history_limit",
            "0..=1000",
            2,
        );
        expect_err(
            "[playback]\ncrossfade_ms = 15001\n",
            "playback.crossfade_ms",
            "0..=15000",
            2,
        );
        expect_err(
            "[playback]\nreplaygain_preamp_db = 15.1\n",
            "playback.replaygain_preamp_db",
            "-15..=15",
            2,
        );
        expect_err(
            "[playback]\ndefault_mode = \"bogus\"\n",
            "playback.default_mode",
            "seq | rev | shuffle | one | all",
            2,
        );
        expect_err(
            "[playback]\nvolume_curve = \"cubic\"\n",
            "playback.volume_curve",
            "linear | perceptual",
            2,
        );
        expect_err(
            "[playback]\nreplaygain = \"peak\"\n",
            "playback.replaygain",
            "off | track | album",
            2,
        );
        expect_err("[playback]\nresume = 1\n", "playback.resume", "expected boolean", 2);

        expect_err(
            "[audio]\nresampler_quality = \"ultra\"\n",
            "audio.resampler_quality",
            "high | medium",
            2,
        );
        expect_err(
            "[audio]\noutput_buffer_ms = 49\n",
            "audio.output_buffer_ms",
            "50..=500",
            2,
        );
        expect_err(
            "[audio]\ndecode_ahead_ms = 10001\n",
            "audio.decode_ahead_ms",
            "1000..=10000",
            2,
        );

        expect_err("[library]\nmax_depth = 0\n", "library.max_depth", "1..=64", 2);
        expect_err(
            "[library]\nsort = \"random\"\n",
            "library.sort",
            "album | artist | title | year | path | track",
            2,
        );
        expect_err(
            "[library]\nignore_dirs = \".git\"\n",
            "library.ignore_dirs",
            "expected array",
            2,
        );
        expect_err(
            "[library]\nextensions = [\"mp3\", 3]\n",
            "library.extensions[1]",
            "expected string",
            2,
        );
        expect_err(
            "[library]\nignore_dirs = [\"\"]\n",
            "library.ignore_dirs[0]",
            "must not be empty",
            2,
        );
        expect_err(
            "[library]\nmetadata_threads = -1\n",
            "library.metadata_threads",
            "0..=64",
            2,
        );

        expect_err(
            "[graphics]\nbackend = \"sixel\"\n",
            "graphics.backend",
            "auto | kitty | iterm | blocks | off",
            2,
        );
        expect_err(
            "[graphics]\nguide = \"sometimes\"\n",
            "graphics.guide",
            "once | always | never",
            2,
        );
        expect_err(
            "[graphics]\ncover_cache_items = 0\n",
            "graphics.cover_cache_items",
            "1..=512",
            2,
        );
        expect_err(
            "[graphics]\ncover_cache_mb = 7\n",
            "graphics.cover_cache_mb",
            "8..=1024",
            2,
        );
        expect_err(
            "[graphics]\nkitty_transport = \"tcp\"\n",
            "graphics.kitty_transport",
            "auto | direct | shm",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_bands = 7\n",
            "graphics.spectrum_bands",
            "8..=64",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_fps = 61\n",
            "graphics.spectrum_fps",
            "5..=60",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_smoothing = 0.96\n",
            "graphics.spectrum_smoothing",
            "0..=0.95",
            2,
        );

        expect_err("[lyrics]\noffset_ms = 5001\n", "lyrics.offset_ms", "-5000..=5000", 2);
        expect_err(
            "[lyrics]\noffset_ms = -5001\n",
            "lyrics.offset_ms",
            "-5000..=5000",
            2,
        );
        expect_err(
            "[session]\nidle_exit_secs = -1\n",
            "session.idle_exit_secs",
            "0..=",
            2,
        );
        expect_err(
            "[session]\nautosave_secs = 0\n",
            "session.autosave_secs",
            "1..=300",
            2,
        );

        expect_err(
            "[ui]\ntime_format = \"hh:mm\"\n",
            "ui.time_format",
            "auto | mm:ss | h:mm:ss",
            2,
        );
        expect_err("[ui]\ntoast_ms = 499\n", "ui.toast_ms", "500..=20000", 2);
        expect_err("[ui]\nscroll_lines = 21\n", "ui.scroll_lines", "1..=20", 2);
        expect_err("[ui]\nscroll_lines = \"3\"\n", "ui.scroll_lines", "expected integer", 2);

        expect_err("playback = 1\n", "playback", "expected table", 1);
        expect_err("keys = [1]\n", "keys", "expected table", 1);

        let err = parse_str("[playback\nvolume = 1\n", "/x/config.toml").unwrap_err();
        assert!(err.to_string().starts_with("/x/config.toml:"), "{err}");
        assert_eq!(err.line, 1);
        assert!(err.message.contains("invalid TOML"), "{err}");
    }

    #[test]
    fn key_overrides_validate_syntax_conflicts_and_unbinding() {
        // valid overrides
        let parsed = parse_str(
            "[keys]\nnext = [\"n\", \"tab\"]\nhelp = [\"?\"]\nprev = []\n",
            "k.toml",
        )
        .unwrap();
        assert!(parsed.warnings.is_empty());
        let map = parsed.config.effective_keymap();
        assert_eq!(map["next"], vec!["n", "tab"]);
        assert_eq!(map["help"], vec!["?"]);
        assert!(map["prev"].is_empty());
        assert_eq!(map["detach"], vec!["q", "ctrl+c"]);

        // unbinding a conflicting default frees its key for another action
        let parsed = parse_str("[keys]\nnext = [\"p\"]\nprev = []\n", "k.toml").unwrap();
        let map = parsed.config.effective_keymap();
        assert_eq!(map["next"], vec!["p"]);
        assert!(map["prev"].is_empty());

        // conflict with a default binding
        let err = parse_str("[keys]\nnext = [\"space\"]\n", "/x/config.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some("keys.next"));
        assert_eq!(err.line, 2);
        assert!(err.message.contains("\"space\""), "{err}");
        assert!(err.message.contains("play_pause"), "{err}");
        assert!(err.message.contains("default binding"), "{err}");
        assert!(err.to_string().starts_with("/x/config.toml:2: keys.next:"));

        // conflict between two overrides lists both actions and line numbers
        let err = parse_str(
            "[keys]\nplay_pause = [\"space\"]\nnext = [\"space\"]\n",
            "/x/config.toml",
        )
        .unwrap_err();
        assert!(err.message.contains("next"), "{err}");
        assert!(err.message.contains("play_pause"), "{err}");
        assert!(err.message.contains("line 2"), "{err}");
        assert_eq!(err.key.as_deref(), Some("keys.next"));
        assert_eq!(err.line, 3);

        // backtab is the same physical key as shift+tab
        let err = parse_str("[keys]\nnext = [\"backtab\"]\n", "/x/config.toml").unwrap_err();
        assert!(err.message.contains("shift+tab"), "{err}");
        assert!(err.message.contains("prev"), "{err}");

        // unknown action is an error, unlike unknown keys elsewhere
        let err = parse_str("[keys]\nfrobnicate = [\"x\"]\n", "/x/config.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some("keys.frobnicate"));
        assert_eq!(err.line, 2);
        assert!(err.message.contains("unknown action"), "{err}");
        assert!(err.message.contains("detach"), "{err}");

        // key syntax errors
        for (text, key, needle) in [
            ("[keys]\nnext = [\"ctrl+\"]\n", "keys.next[0]", "allowed keys"),
            (
                "[keys]\nnext = [\"shift+ctrl+a\"]\n",
                "keys.next[0]",
                "ctrl+alt+shift",
            ),
            ("[keys]\nnext = [\"nope\"]\n", "keys.next[0]", "allowed keys"),
            (
                "[keys]\nnext = [\"n\", \"n\"]\n",
                "keys.next[1]",
                "duplicate key",
            ),
            (
                "[keys]\nnext = \"n\"\n",
                "keys.next",
                "expected array",
            ),
            (
                "[keys]\nnext = [1]\n",
                "keys.next[0]",
                "expected string",
            ),
        ] {
            let err = parse_str(text, "/x/config.toml").unwrap_err();
            assert_eq!(err.key.as_deref(), Some(key), "{text}: {err}");
            assert_eq!(err.line, 2, "{text}: {err}");
            assert!(err.message.contains(needle), "{text}: {err}");
        }
    }

    #[test]
    fn write_lang_creates_file_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        assert_eq!(read_lang_from_paths(&paths), None);

        let written = write_lang_to_paths(&paths, Lang::En).unwrap();
        assert_eq!(written, paths.config_file());
        assert!(paths.config_file().exists());
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("lang = \"en\""), "{text}");
        assert_eq!(read_lang_from_paths(&paths), Some(Lang::En));

        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config.lang, Lang::En);
        assert!(loaded.warnings.is_empty());
        assert!(loaded.exists);
        assert_eq!(loaded.migrated_from, None);

        write_lang_to_paths(&paths, Lang::Cn).unwrap();
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert_eq!(text.matches("lang =").count(), 1, "{text}");
        assert!(text.contains("lang = \"cn\""), "{text}");
        assert_eq!(read_lang_from_paths(&paths), Some(Lang::Cn));
        assert_eq!(load_from_paths(&paths).unwrap().config.lang, Lang::Cn);
    }

    #[test]
    fn write_lang_preserves_comments_keys_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        fs::create_dir_all(paths.config_file().parent().unwrap()).unwrap();
        let original = "# my ymp config\nlang = \"en\"  # keep this comment\ntheme = \"nord\" # theme comment\n\n[playback]\nvolume = 70 # volume comment\n";
        fs::write(paths.config_file(), original).unwrap();

        write_lang_to_paths(&paths, Lang::Cn).unwrap();
        let updated = fs::read_to_string(paths.config_file()).unwrap();
        assert!(updated.contains("# my ymp config"), "{updated}");
        assert!(
            updated.contains("lang = \"cn\"  # keep this comment"),
            "{updated}"
        );
        assert!(updated.contains("theme = \"nord\" # theme comment"), "{updated}");
        assert!(updated.contains("volume = 70 # volume comment"), "{updated}");
        let lang_pos = updated.find("lang = ").unwrap();
        let theme_pos = updated.find("theme = ").unwrap();
        let playback_pos = updated.find("[playback]").unwrap();
        assert!(lang_pos < theme_pos && theme_pos < playback_pos);

        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config.lang, Lang::Cn);
        assert_eq!(loaded.config.theme, "nord");
        assert_eq!(loaded.config.playback.volume, 70);
    }

    #[test]
    fn write_lang_inserts_key_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# header comment\ntheme = \"nord\"\n\n[playback]\nvolume = 42\n";
        fs::write(&path, original).unwrap();
        write_lang_to_file(&path, Lang::En).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with("# header comment\n"), "{updated}");
        assert!(
            updated.contains("lang = \"en\"\ntheme = \"nord\""),
            "{updated}"
        );
        assert!(updated.contains("[playback]\nvolume = 42"), "{updated}");
        let parsed = parse_str(&updated, "config.toml").unwrap();
        assert_eq!(parsed.config.lang, Lang::En);
        assert_eq!(parsed.config.theme, "nord");
        assert_eq!(parsed.config.playback.volume, 42);

        let only_tables = dir.path().join("only_tables.toml");
        fs::write(&only_tables, "[ui]\nmouse = false\n").unwrap();
        write_lang_to_file(&only_tables, Lang::Cn).unwrap();
        let text = fs::read_to_string(&only_tables).unwrap();
        assert!(text.starts_with("lang = \"cn\"\n[ui]"), "{text}");
        assert_eq!(
            parse_str(&text, "only_tables.toml").unwrap().config.ui.mouse,
            false
        );
    }

    #[test]
    fn write_lang_rejects_corrupt_existing_file_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "not = [valid\n";
        fs::write(&path, broken).unwrap();
        let err = write_lang_to_file(&path, Lang::En).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn write_kitty_z_creates_minimal_config_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        assert!(!paths.config_file().exists());

        let written = write_kitty_z_to_paths(&paths, KittyZ::On).unwrap();
        assert_eq!(written, paths.config_file());
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("[graphics]"), "{text}");
        assert!(text.contains("kitty_z = \"on\""), "{text}");
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On);
        assert_eq!(
            parsed.config.graphics.kitty_z_index,
            GraphicsConfig::DEFAULT_KITTY_Z_INDEX
        );
        // Atomic write leaves no temp files behind.
        let leftovers: Vec<String> = fs::read_dir(paths.config_root())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn write_kitty_z_preserves_comments_other_keys_and_graphics_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# my config\ntheme = \"nord\" # keep theme\nlang = \"en\"\n\n[playback]\nvolume = 70 # keep volume\n\n[graphics]\n# graphics comment\nspectrum_style = \"bars\" # keep style\nkitty_z = \"off\" # keep kitty_z\nkitty_z_index = -1200000000 # keep index\n\n[ui]\nmouse = false # keep mouse\n";
        fs::write(&path, original).unwrap();

        write_kitty_z_to_file(&path, KittyZ::On).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        for needle in [
            "# my config",
            "theme = \"nord\" # keep theme",
            "volume = 70 # keep volume",
            "# graphics comment",
            "spectrum_style = \"bars\" # keep style",
            "kitty_z = \"on\" # keep kitty_z",
            "kitty_z_index = -1200000000 # keep index",
            "mouse = false # keep mouse",
        ] {
            assert!(updated.contains(needle), "missing {needle:?} in:\n{updated}");
        }
        assert!(!updated.contains("\"off\""), "{updated}");
        let parsed = parse_str(&updated, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On);
        assert_eq!(parsed.config.graphics.kitty_z_index, -1_200_000_000);
        assert_eq!(parsed.config.graphics.spectrum_style, SpectrumStyle::Bars);
        assert_eq!(parsed.config.playback.volume, 70);
        assert_eq!(parsed.config.theme, "nord");
        assert_eq!(parsed.config.lang, Lang::En);
        assert!(!parsed.config.ui.mouse);
        // Order is preserved: graphics stays between playback and ui.
        let pb = updated.find("[playback]").unwrap();
        let gfx = updated.find("[graphics]").unwrap();
        let ui = updated.find("[ui]").unwrap();
        assert!(pb < gfx && gfx < ui, "{updated}");
    }

    #[test]
    fn write_kitty_z_inserts_key_into_existing_graphics_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# head comment\nlang = \"en\"\n\n[graphics]\n# graphics comment\nspectrum_style = \"dots\" # keep dots\n\n[ui]\nmouse = false # keep mouse\n";
        fs::write(&path, original).unwrap();

        write_kitty_z_to_file(&path, KittyZ::On).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# head comment"), "{updated}");
        assert!(updated.contains("# graphics comment"), "{updated}");
        assert!(updated.contains("spectrum_style = \"dots\" # keep dots"), "{updated}");
        assert!(updated.contains("kitty_z = \"on\""), "{updated}");
        assert!(updated.contains("mouse = false # keep mouse"), "{updated}");
        let kitty_pos = updated.find("kitty_z = ").unwrap();
        let ui_pos = updated.find("[ui]").unwrap();
        assert!(
            kitty_pos < ui_pos,
            "kitty_z must be inserted inside [graphics]:\n{updated}"
        );
        assert_eq!(updated.matches("kitty_z =").count(), 1, "{updated}");
        let parsed = parse_str(&updated, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On);
        assert_eq!(parsed.config.graphics.spectrum_style, SpectrumStyle::Dots);
        assert_eq!(parsed.config.lang, Lang::En);
        assert!(!parsed.config.ui.mouse);
    }

    #[test]
    fn write_kitty_z_appends_graphics_section_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // No trailing newline on purpose: one is added before [graphics].
        let original = "# header\nlang = \"en\"\n\n[playback]\nvolume = 42 # keep";
        fs::write(&path, original).unwrap();

        write_kitty_z_to_file(&path, KittyZ::On).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(
            updated.starts_with("# header\nlang = \"en\"\n\n[playback]\nvolume = 42 # keep\n"),
            "{updated}"
        );
        assert!(updated.ends_with("[graphics]\nkitty_z = \"on\"\n"), "{updated}");
        assert_eq!(updated.matches("[graphics]").count(), 1, "{updated}");
        let parsed = parse_str(&updated, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.graphics.kitty_z, KittyZ::On);
        assert_eq!(parsed.config.playback.volume, 42);
    }

    #[test]
    fn write_kitty_z_is_idempotent_and_leaves_manual_on_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let manual =
            "# manual on\n[graphics]\nkitty_z = \"on\"  # user comment\nspectrum_style = \"bars\"\n";
        fs::write(&path, manual).unwrap();
        write_kitty_z_to_file(&path, KittyZ::On).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            manual,
            "manual kitty_z = on must not be rewritten"
        );

        // Missing file: first write creates it, a second write is a no-op.
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("config.toml");
        write_kitty_z_to_file(&path2, KittyZ::On).unwrap();
        let first = fs::read_to_string(&path2).unwrap();
        write_kitty_z_to_file(&path2, KittyZ::On).unwrap();
        let second = fs::read_to_string(&path2).unwrap();
        assert_eq!(first, second);
        assert_eq!(second.matches("kitty_z = ").count(), 1, "{second}");
    }

    #[test]
    fn write_kitty_z_can_set_off_and_rejects_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[graphics]\nkitty_z = \"on\"\n").unwrap();
        write_kitty_z_to_file(&path, KittyZ::Off).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("kitty_z = \"off\""), "{text}");
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert_eq!(parsed.config.graphics.kitty_z, KittyZ::Off);

        let broken = "not = [valid\n";
        fs::write(&path, broken).unwrap();
        let err = write_kitty_z_to_file(&path, KittyZ::On).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            broken,
            "corrupt config is never overwritten"
        );
    }

    #[test]
    fn legacy_lang_is_migrated_and_old_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let legacy = paths.legacy_config_file().unwrap().to_path_buf();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let old = "# old ymp config\nlang = en\nunknown_old_key = 1\n";
        fs::write(&legacy, old).unwrap();
        assert!(!paths.config_file().exists());

        // read_lang triggers migration and still returns the legacy value
        assert_eq!(read_lang_from_paths(&paths), Some(Lang::En));
        assert!(paths.config_file().exists());
        let new_text = fs::read_to_string(paths.config_file()).unwrap();
        assert_eq!(new_text, "# old ymp config\nlang = \"en\"\n");
        assert_eq!(fs::read_to_string(&legacy).unwrap(), old);

        // once the new config exists, it wins and the legacy file is ignored
        fs::write(&legacy, "lang = cn\n").unwrap();
        assert_eq!(read_lang_from_paths(&paths), Some(Lang::En));
        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config.lang, Lang::En);
        assert!(loaded.warnings.is_empty());
        assert!(loaded.migrated_from.is_none());
    }

    #[test]
    fn load_from_paths_migrates_legacy_once_with_defaults_for_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let legacy = paths.legacy_config_file().unwrap().to_path_buf();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "# legacy header\nlang = en\n").unwrap();

        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config.lang, Lang::En);
        assert_eq!(loaded.config.playback, PlaybackConfig::default());
        assert_eq!(loaded.config.graphics, GraphicsConfig::default());
        assert!(loaded.exists);
        assert_eq!(loaded.migrated_from.as_deref(), Some(legacy.as_path()));
        assert!(loaded.warnings.is_empty());
        assert_eq!(
            fs::read_to_string(paths.config_file()).unwrap(),
            "# legacy header\nlang = \"en\"\n"
        );
        assert!(legacy.exists());
        assert_eq!(
            fs::read_to_string(&legacy).unwrap(),
            "# legacy header\nlang = en\n"
        );

        let second = load_from_paths(&paths).unwrap();
        assert_eq!(second.config.lang, Lang::En);
        assert!(second.migrated_from.is_none());
        assert!(second.warnings.is_empty());
    }

    #[test]
    fn legacy_invalid_lang_warns_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let legacy = paths.legacy_config_file().unwrap().to_path_buf();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "# old\nlang = klingon\n").unwrap();
        assert_eq!(read_lang_from_paths(&paths), None);
        assert!(!paths.config_file().exists());

        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config, Config::default());
        assert!(!loaded.exists);
        assert_eq!(loaded.warnings.len(), 1);
        assert_eq!(loaded.warnings[0].line, 2);
        assert_eq!(loaded.warnings[0].key, "lang");
        assert!(loaded.warnings[0].to_string().contains("invalid legacy lang"));
        assert!(!paths.config_file().exists());
    }

    #[test]
    fn legacy_without_lang_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let legacy = paths.legacy_config_file().unwrap().to_path_buf();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "other = value\n").unwrap();
        assert_eq!(read_lang_from_paths(&paths), None);
        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config, Config::default());
        assert!(loaded.warnings.is_empty());
        assert!(!paths.config_file().exists());
    }

    #[test]
    fn migrating_without_leading_comments_adds_a_header() {
        let content = migrated_config_content("lang = cn\n", Lang::Cn);
        assert_eq!(content, "# ymp preferences\nlang = \"cn\"\n");
        let parsed = parse_str(&content, "config.toml").unwrap();
        assert_eq!(parsed.config.lang, Lang::Cn);
    }

    #[test]
    fn migration_write_failure_still_returns_legacy_lang_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let legacy = paths.legacy_config_file().unwrap().to_path_buf();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "lang = en\n").unwrap();
        // A file where the new config directory should be blocks migration.
        fs::write(dir.path().join(".config/ym"), b"blocker").unwrap();

        let loaded = load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config.lang, Lang::En);
        assert!(!loaded.exists);
        assert_eq!(loaded.migrated_from.as_deref(), Some(legacy.as_path()));
        assert_eq!(loaded.warnings.len(), 1);
        assert!(loaded.warnings[0].to_string().contains("could not migrate"));
    }

    #[test]
    fn read_lang_ignores_legacy_when_new_config_exists_and_reports_bad_new_value_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        fs::create_dir_all(paths.config_file().parent().unwrap()).unwrap();
        fs::write(paths.config_file(), "lang = \"fr\"\n").unwrap();
        let legacy = paths.legacy_config_file().unwrap();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(legacy, "lang = en\n").unwrap();

        assert_eq!(read_lang_from_paths(&paths), None);
        let err = load_from_paths(&paths).unwrap_err();
        assert_eq!(err.key.as_deref(), Some("lang"));
        assert_eq!(err.line, 1);
        assert!(err.message.contains("cn | en"));
    }


    #[test]
    fn new_ui_and_graphics_keys_parse_with_defaults_and_ranges() {
        let text = r#"
theme_auto_dark = "glass"
theme_auto_light = "amber"

[ui]
icons = "nerd"
animations = "on"
reduce_motion = true
max_fps = 60
led_breathing = true
background = "solid"
progress_style = "minimal"
header_stats = false
toast_position = "top"
density = "roomy"
layout = "columns"
stage = "lyrics"
show_cover_frame = true
lyrics_follow = false

[graphics]
kitty_z = "on"
kitty_z_index = -1200000000
spectrum_rows = 12
spectrum_style = "dots"
"#;
        let parsed = parse_str(text, "new.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let c = parsed.config;
        assert_eq!(c.theme_auto_dark, "glass");
        assert_eq!(c.theme_auto_light, "amber");
        assert_eq!(c.ui.icons, IconSet::Nerd);
        assert_eq!(c.ui.animations, AnimationMode::On);
        assert!(c.ui.reduce_motion);
        assert_eq!(c.ui.max_fps, 60);
        assert!(c.ui.led_breathing);
        assert_eq!(c.ui.background, BackgroundMode::Solid);
        assert_eq!(c.ui.progress_style, ProgressStyle::Minimal);
        assert!(!c.ui.header_stats);
        assert_eq!(c.ui.toast_position, ToastPosition::Top);
        assert_eq!(c.ui.density, Density::Roomy);
        assert_eq!(c.ui.layout, LayoutMode::Columns);
        assert_eq!(c.ui.stage, StageTab::Lyrics);
        assert!(c.ui.show_cover_frame);
        assert!(!c.ui.lyrics_follow);
        assert_eq!(c.graphics.kitty_z, KittyZ::On);
        assert_eq!(c.graphics.kitty_z_index, -1_200_000_000);
        assert_eq!(c.graphics.spectrum_rows, 12);
        assert_eq!(c.graphics.spectrum_style, SpectrumStyle::Dots);

        // Display / as_str round trip for every new enum.
        for (rendered, expected) in [
            (IconSet::Auto.to_string(), "auto"),
            (IconSet::Ascii.to_string(), "ascii"),
            (AnimationMode::Off.to_string(), "off"),
            (BackgroundMode::Tint.to_string(), "tint"),
            (ProgressStyle::Bar.to_string(), "bar"),
            (ToastPosition::Bottom.to_string(), "bottom"),
            (Density::Compact.to_string(), "compact"),
            (LayoutMode::Single.to_string(), "single"),
            (StageTab::Queue.to_string(), "queue"),
            (KittyZ::Off.to_string(), "off"),
            (SpectrumStyle::Peaks.to_string(), "peaks"),
        ] {
            assert_eq!(rendered, expected);
        }
        assert_eq!(IconSet::allowed(), "auto | unicode | nerd | ascii");
        assert_eq!(KittyZ::allowed(), "auto | on | off");
        assert_eq!(SpectrumStyle::allowed(), "bars | peaks | dots");

        // Omitted keys keep the documented defaults.
        let defaults = parse_str("", "empty.toml").unwrap().config;
        assert_eq!(defaults.theme_auto_dark, "midnight");
        assert_eq!(defaults.theme_auto_light, "paper");
        assert_eq!(defaults.ui, UiConfig::default());
        assert_eq!(defaults.graphics, GraphicsConfig::default());
        assert_eq!(defaults.ui.max_fps, 30);
        assert_eq!(defaults.ui.density, Density::Cozy);
        assert_eq!(defaults.graphics.kitty_z, KittyZ::Auto);
        assert_eq!(defaults.graphics.kitty_z_index, -1_100_000_000);
        assert_eq!(defaults.graphics.spectrum_rows, 6);
        assert_eq!(defaults.graphics.spectrum_style, SpectrumStyle::Bars);
    }

    #[test]
    fn new_keys_reject_bad_values_with_key_line_and_allowed_values() {
        expect_err("[ui]\nmax_fps = 4\n", "ui.max_fps", "5..=60", 2);
        expect_err("[ui]\nmax_fps = 61\n", "ui.max_fps", "5..=60", 2);
        expect_err("[ui]\nmax_fps = true\n", "ui.max_fps", "expected integer", 2);
        expect_err(
            "[ui]\nicons = \"emoji\"\n",
            "ui.icons",
            "auto | unicode | nerd | ascii",
            2,
        );
        expect_err("[ui]\nanimations = \"maybe\"\n", "ui.animations", "auto | on | off", 2);
        expect_err("[ui]\nbackground = \"wallpaper\"\n", "ui.background", "terminal | solid | tint", 2);
        expect_err(
            "[ui]\nprogress_style = \"slider\"\n",
            "ui.progress_style",
            "scale | bar | minimal",
            2,
        );
        expect_err("[ui]\ntoast_position = \"left\"\n", "ui.toast_position", "bottom | top", 2);
        expect_err("[ui]\ndensity = \"tight\"\n", "ui.density", "compact | cozy | roomy", 2);
        expect_err("[ui]\nlayout = \"grid\"\n", "ui.layout", "auto | columns | single", 2);
        expect_err("[ui]\nstage = \"spectrum\"\n", "ui.stage", "cover | lyrics | queue", 2);
        expect_err("[ui]\nreduce_motion = 1\n", "ui.reduce_motion", "expected boolean", 2);
        expect_err("[ui]\nlyrics_follow = \"yes\"\n", "ui.lyrics_follow", "expected boolean", 2);

        expect_err("[graphics]\nkitty_z = \"maybe\"\n", "graphics.kitty_z", "auto | on | off", 2);
        expect_err(
            "[graphics]\nkitty_z_index = 1\n",
            "graphics.kitty_z_index",
            "-2147483648..=0",
            2,
        );
        expect_err(
            "[graphics]\nkitty_z_index = -2147483649\n",
            "graphics.kitty_z_index",
            "-2147483648..=0",
            2,
        );
        expect_err(
            "[graphics]\nkitty_z_index = \"-1\"\n",
            "graphics.kitty_z_index",
            "expected integer",
            2,
        );
        expect_err("[graphics]\nspectrum_rows = 0\n", "graphics.spectrum_rows", "1..=12", 2);
        expect_err("[graphics]\nspectrum_rows = 13\n", "graphics.spectrum_rows", "1..=12", 2);
        expect_err(
            "[graphics]\nspectrum_style = \"wave\"\n",
            "graphics.spectrum_style",
            "bars | peaks | dots",
            2,
        );

        expect_err("theme_auto_dark = \"\"\n", "theme_auto_dark", "must not be empty", 1);
        expect_err("theme_auto_light = 3\n", "theme_auto_light", "expected string", 1);

        // The documented extremes are accepted.
        let edge = parse_str(
            "[graphics]\nkitty_z_index = -2147483648\nspectrum_rows = 1\n",
            "edge.toml",
        )
        .unwrap()
        .config;
        assert_eq!(edge.graphics.kitty_z_index, i32::MIN);
        assert_eq!(edge.graphics.spectrum_rows, 1);
    }

    #[test]
    fn new_key_actions_keep_defaults_and_detect_conflicts() {
        for action in [
            "focus_cycle",
            "focus_prev",
            "stage_cycle",
            "command_palette",
            "open_dir",
            "view_all",
            "view_albums",
            "view_artists",
            "view_folders",
        ] {
            assert!(KEY_ACTIONS.contains(&action), "{action} missing from KEY_ACTIONS");
        }
        // The 48 pre-existing actions are all still present (48 + 9 new).
        assert_eq!(KEY_ACTIONS.len(), 57);
        assert_eq!(DEFAULT_KEYS.len(), KEY_ACTIONS.len());
        for action in [
            "detach", "quit", "back", "help", "play_pause", "play_selected", "next", "prev",
            "seek_backward", "seek_forward", "seek_backward_long", "seek_forward_long",
            "volume_down", "volume_up", "mute", "move_down", "move_up", "page_down", "page_up",
            "home", "end", "mode_seq", "mode_rev", "mode_shuffle", "mode_one", "mode_all",
            "cycle_mode", "cycle_repeat", "cycle_view", "cycle_sort", "search", "queue_view",
            "play_next", "add_to_queue", "remove_from_queue", "queue_move_up",
            "queue_move_down", "clear_queue", "goto_now", "toggle_follow", "toggle_cover",
            "toggle_spectrum", "toggle_lyrics", "playlist_open", "playlist_save", "rescan",
            "refresh_covers", "terminal_guide",
        ] {
            assert!(KEY_ACTIONS.contains(&action), "{action} must stay configurable");
        }

        let map = Config::default().effective_keymap();
        assert_eq!(map["focus_cycle"], vec!["w"]);
        assert_eq!(map["focus_prev"], vec!["ctrl+left"]);
        assert_eq!(map["stage_cycle"], vec!["t"]);
        assert_eq!(map["command_palette"], vec!["ctrl+k"]);
        assert_eq!(map["open_dir"], vec!["ctrl+o"]);
        assert_eq!(map["view_all"], vec!["alt+1"]);
        assert_eq!(map["view_albums"], vec!["alt+2"]);
        assert_eq!(map["view_artists"], vec!["alt+3"]);
        assert_eq!(map["view_folders"], vec!["alt+4"]);
        assert_eq!(map["detach"], vec!["q", "ctrl+c"]);

        // alt+<key> parses and canonicalises.
        assert_eq!(normalize_key("alt+1").unwrap(), "alt+1");
        assert_eq!(normalize_key("ctrl+left").unwrap(), "ctrl+left");
        assert_eq!(normalize_key("alt+shift+tab").unwrap(), "alt+shift+tab");

        // Overriding a new action works, and conflicts are still detected.
        let parsed = parse_str("[keys]\nfocus_cycle = [\"W\"]\nview_all = []\n", "k.toml").unwrap();
        let map = parsed.config.effective_keymap();
        assert_eq!(map["focus_cycle"], vec!["W"]);
        assert!(map["view_all"].is_empty());

        let err = parse_str("[keys]\nfocus_cycle = [\"q\"]\n", "/x/config.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some("keys.focus_cycle"));
        assert!(err.message.contains("detach"), "{err}");

        let err = parse_str("[keys]\nview_all = [\"alt+2\"]\n", "/x/config.toml").unwrap_err();
        assert!(err.message.contains("view_albums"), "{err}");

        // alt+<char> and alt+<named key> are valid; an unknown base key is not.
        let parsed = parse_str("[keys]\nopen_dir = [\"alt+x\"]\n", "k.toml").unwrap();
        assert_eq!(parsed.config.effective_keymap()["open_dir"], vec!["alt+x"]);
        let err = parse_str("[keys]\nopen_dir = [\"alt+nope\"]\n", "/x/config.toml").unwrap_err();
        assert!(err.message.contains("allowed keys"), "{err}");
    }

    #[test]
    fn legacy_parser_is_case_insensitive_and_ignores_comments() {
        assert_eq!(parse_legacy_lang("# lang = en\nLANG = cn # comment\n").0, Some(Lang::Cn));
        assert_eq!(parse_legacy_lang("other = 1\n").0, None);
        let (lang, invalid) = parse_legacy_lang("lang = nope\n");
        assert_eq!(lang, None);
        assert_eq!(invalid, Some((1, "nope".to_string())));
    }
}

