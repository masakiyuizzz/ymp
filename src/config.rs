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
use crate::theme::DEFAULT_THEME;
pub use crate::theme::BackgroundFit;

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
    /// `[audio] equalizer_preset`: built-in 10-band equalizer curve.
    /// `custom` marks hand-edited bands and has no fixed curve.
    EqualizerPreset {
        Flat => "flat",
        Pop => "pop",
        Rock => "rock",
        Jazz => "jazz",
        Classical => "classical",
        Bass => "bass",
        Treble => "treble",
        Vocal => "vocal",
        Custom => "custom",
    }
);

/// Center frequencies (Hz) of the 10 equalizer bands, in key order
/// (`equalizer_band_31` … `equalizer_band_16000`).
pub const EQ_BANDS_HZ: [u32; 10] = [31, 62, 125, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000];

/// Config leaf names of the 10 band gains, parallel to [`EQ_BANDS_HZ`].
pub const EQ_BAND_KEYS: [&str; 10] = [
    "equalizer_band_31",
    "equalizer_band_62",
    "equalizer_band_125",
    "equalizer_band_250",
    "equalizer_band_500",
    "equalizer_band_1000",
    "equalizer_band_2000",
    "equalizer_band_4000",
    "equalizer_band_8000",
    "equalizer_band_16000",
];

/// Inclusive lower bound for equalizer band gains and preamp (dB).
pub const EQ_GAIN_MIN_DB: f32 = -12.0;
/// Inclusive upper bound for equalizer band gains and preamp (dB).
pub const EQ_GAIN_MAX_DB: f32 = 12.0;

/// Preset gain curves in dB, in [`EQ_BANDS_HZ`] order. `custom` has no
/// fixed curve and yields `None`.
pub fn preset_bands(preset: EqualizerPreset) -> Option<[f32; 10]> {
    match preset {
        EqualizerPreset::Flat => Some([0.0; 10]),
        EqualizerPreset::Pop => Some([1.5, 2.5, 3.0, 2.0, 0.5, -0.5, -0.5, 1.0, 2.5, 2.0]),
        EqualizerPreset::Rock => Some([3.0, 2.5, 1.5, 0.0, -1.0, -1.0, 0.5, 2.0, 3.0, 3.5]),
        EqualizerPreset::Jazz => Some([2.0, 1.5, 0.5, 1.0, -0.5, -0.5, 1.0, 1.5, 2.0, 2.5]),
        EqualizerPreset::Classical => Some([2.0, 1.5, 0.5, 1.0, 0.0, 0.0, 0.5, 1.0, 1.5, 2.0]),
        EqualizerPreset::Bass => Some([5.0, 5.0, 4.0, 2.5, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        EqualizerPreset::Treble => Some([0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.5, 4.0, 5.0, 5.0]),
        EqualizerPreset::Vocal => Some([-1.0, -0.5, 0.0, 1.0, 3.0, 3.5, 2.5, 1.0, 0.0, -1.0]),
        EqualizerPreset::Custom => None,
    }
}

/// Return the preset whose curve matches `bands` (within 1e-3 dB), or
/// [`EqualizerPreset::Custom`] when the bands were edited by hand.
pub fn detect_preset(bands: &[f32; 10]) -> EqualizerPreset {
    for &preset in EqualizerPreset::ALL {
        if let Some(curve) = preset_bands(preset) {
            if curve
                .iter()
                .zip(bands.iter())
                .all(|(a, b)| (a - b).abs() <= 1e-3)
            {
                return preset;
            }
        }
    }
    EqualizerPreset::Custom
}

/// Runtime equalizer snapshot shared by config, audio engine and settings UI.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqualizerSettings {
    pub enabled: bool,
    pub preset: EqualizerPreset,
    pub preamp_db: f32,
    /// Band gains in dB, [`EQ_BANDS_HZ`] order.
    pub bands_db: [f32; 10],
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: EqualizerPreset::Flat,
            preamp_db: 0.0,
            bands_db: [0.0; 10],
        }
    }
}

impl EqualizerSettings {
    /// Build the runtime snapshot from a loaded configuration.
    pub fn from_config(cfg: &Config) -> Self {
        cfg.audio.equalizer()
    }

    /// True when the equalizer is switched off or effectively flat (preamp
    /// 0 dB and all ten bands 0 dB): the audio path is bypassed and output
    /// stays bit-identical to the input.
    pub fn is_bypass(&self) -> bool {
        !self.enabled || (self.preamp_db == 0.0 && self.bands_db.iter().all(|&g| g == 0.0))
    }

    /// Preset inferred from the current bands (`custom` when none matches).
    pub fn detected_preset(&self) -> EqualizerPreset {
        detect_preset(&self.bands_db)
    }
}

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

/// `[ui] animations`: three motion tiers (design §7.3).
///
/// Canonical values are `full` (default), `lite` and `off`. Legacy 0.0.2
/// values `auto` and `on` parse to `Full`; `off` stays `Off`.
/// `ui.reduce_motion` remains an alias for `off`; see
/// [`UiConfig::effective_animations`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AnimationMode {
    #[serde(rename = "full", alias = "auto", alias = "on")]
    Full,
    #[serde(rename = "lite")]
    Lite,
    #[serde(rename = "off")]
    Off,
}

impl AnimationMode {
    pub const ALL: &'static [Self] = &[Self::Full, Self::Lite, Self::Off];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Lite => "lite",
            Self::Off => "off",
        }
    }

    /// Parse `animations`; legacy `"auto"` / `"on"` map to [`Self::Full`].
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "full" | "auto" | "on" => Some(Self::Full),
            "lite" => Some(Self::Lite),
            "off" => Some(Self::Off),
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

impl fmt::Display for AnimationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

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
    /// `[lyrics] font_size`: lyric size step (Small / Medium / Large).
    ///
    /// Terminals cannot scale glyph pixels, so the step widens the blank rows
    /// kept after each lyric entry (see `gap_rows`): Small 0, Medium 1, Large 2.
    LyricFontSize {
        Small => "small",
        Medium => "medium",
        Large => "large",
    }
);

impl Default for LyricFontSize {
    fn default() -> Self {
        Self::Medium
    }
}

impl LyricFontSize {
    /// Blank rows kept after every lyric entry: Small 0, Medium 1, Large 2.
    /// The current entry's translation stays attached to its own row.
    pub const fn gap_rows(self) -> u16 {
        match self {
            Self::Small => 0,
            Self::Medium => 1,
            Self::Large => 2,
        }
    }
}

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

/// `[graphics] spectrum_style`: eight spectrum renderers (design §6).
///
/// Legacy `"peaks"` (the 0.0.2 default) parses to [`Self::Caps`] for config
/// compatibility. [`Self::Peaks`] remains as a source-compatible associated
/// constant (not a separate variant) so older call sites keep compiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpectrumStyle {
    #[serde(rename = "caps", alias = "peaks")]
    Caps,
    #[serde(rename = "bars")]
    Bars,
    #[serde(rename = "mirror")]
    Mirror,
    #[serde(rename = "dots")]
    Dots,
    #[serde(rename = "blocks")]
    Blocks,
    #[serde(rename = "wave")]
    Wave,
    #[serde(rename = "vector")]
    Vector,
    #[serde(rename = "rings")]
    Rings,
}

impl SpectrumStyle {
    pub const ALL: &'static [Self] = &[
        Self::Caps,
        Self::Bars,
        Self::Mirror,
        Self::Dots,
        Self::Blocks,
        Self::Wave,
        Self::Vector,
        Self::Rings,
    ];

    /// Source-compatible alias for the removed 0.0.2 `peaks` variant.
    #[allow(non_upper_case_globals)]
    pub const Peaks: Self = Self::Caps;

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Caps => "caps",
            Self::Bars => "bars",
            Self::Mirror => "mirror",
            Self::Dots => "dots",
            Self::Blocks => "blocks",
            Self::Wave => "wave",
            Self::Vector => "vector",
            Self::Rings => "rings",
        }
    }

    /// Parse a style name; legacy `"peaks"` maps to [`Self::Caps`].
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "caps" | "peaks" => Some(Self::Caps),
            "bars" => Some(Self::Bars),
            "mirror" => Some(Self::Mirror),
            "dots" => Some(Self::Dots),
            "blocks" => Some(Self::Blocks),
            "wave" => Some(Self::Wave),
            "vector" => Some(Self::Vector),
            "rings" => Some(Self::Rings),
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

impl fmt::Display for SpectrumStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

string_enum!(
    /// `[graphics] background_normal`: normal background preset (design §5.3).
    BackgroundNormal {
        Yun => "yun",
        Shan => "shan",
        Xing => "xing",
        None => "none",
    }
);

string_enum!(
    /// `[graphics] background_stage`: stage background preset (design §5.3).
    BackgroundStage {
        Spot => "spot",
        Aurora => "aurora",
        Star => "star",
        None => "none",
    }
);

string_enum!(
    /// `[providers.netease] quality`: five basic tiers plus special tiers.
    NeteaseQuality {
        Standard => "standard",
        Higher => "higher",
        Exhigh => "exhigh",
        Lossless => "lossless",
        Hires => "hires",
        Jyeffect => "jyeffect",
        Vivid => "vivid",
        Sky => "sky",
        Dolby => "dolby",
        Jymaster => "jymaster",
    }
);

impl NeteaseQuality {
    /// Basic tiers always shown in the settings page.
    pub const BASIC: &'static [Self] = &[
        Self::Standard,
        Self::Higher,
        Self::Exhigh,
        Self::Lossless,
        Self::Hires,
    ];

    /// Special tiers offered dynamically by the provider.
    pub const SPECIAL: &'static [Self] = &[
        Self::Jyeffect,
        Self::Vivid,
        Self::Sky,
        Self::Dolby,
        Self::Jymaster,
    ];

    /// Default quality for v0.0.3 (design §3.8).
    pub const DEFAULT: Self = Self::Hires;

    pub fn is_special(self) -> bool {
        Self::SPECIAL.contains(&self)
    }
}

string_enum!(
    /// `[providers.netease.download] transcode`: original or AAC 256k (P1 placeholder).
    DownloadTranscode {
        Original => "original",
        Aac => "aac",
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
    /// Prefetch the next online track while the current one plays.
    pub prefetch_next: bool,
    /// Mix local and online tracks in one queue (false = local only).
    pub mix_queue: bool,
    pub crossfade_ms: u32,
    pub replaygain: ReplayGain,
    pub replaygain_preamp_db: f32,
    pub replaygain_prevent_clipping: bool,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            default_mode: Preset::Seq,
            volume: 70,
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
            prefetch_next: true,
            mix_queue: true,
            crossfade_ms: 0,
            replaygain: ReplayGain::Off,
            replaygain_preamp_db: 0.0,
            replaygain_prevent_clipping: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioConfig {
    pub device: String,
    pub sample_rate: SampleRate,
    pub resampler_quality: ResamplerQuality,
    pub output_buffer_ms: u32,
    pub decode_ahead_ms: u32,
    /// `[audio] equalizer_enabled` (default false; settings page only).
    pub equalizer_enabled: bool,
    /// `[audio] equalizer_preset` (default `flat`; `custom` for hand-edited bands).
    pub equalizer_preset: EqualizerPreset,
    /// `[audio] equalizer_preamp_db` (-12.0..=12.0 dB, default 0.0).
    pub equalizer_preamp_db: f32,
    /// `[audio] equalizer_band_<hz>` gains in dB (-12.0..=12.0, default
    /// 0.0), in [`EQ_BANDS_HZ`] order.
    pub equalizer_bands_db: [f32; 10],
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device: "default".to_string(),
            sample_rate: SampleRate::Auto,
            resampler_quality: ResamplerQuality::High,
            output_buffer_ms: 150,
            decode_ahead_ms: 3000,
            equalizer_enabled: false,
            equalizer_preset: EqualizerPreset::Flat,
            equalizer_preamp_db: 0.0,
            equalizer_bands_db: [0.0; 10],
        }
    }
}

impl AudioConfig {
    /// Copy of the 10 band gains in dB ([`EQ_BANDS_HZ`] order).
    pub fn equalizer_bands(&self) -> [f32; 10] {
        self.equalizer_bands_db
    }

    /// Runtime equalizer snapshot for this `[audio]` section.
    pub fn equalizer(&self) -> EqualizerSettings {
        EqualizerSettings {
            enabled: self.equalizer_enabled,
            preset: self.equalizer_preset,
            preamp_db: self.equalizer_preamp_db,
            bands_db: self.equalizer_bands_db,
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
    /// Number of spectrum bands (16..=64).
    pub spectrum_bands: u8,
    pub spectrum_fps: u8,
    pub spectrum_smoothing: f32,
    /// Negative-z cover layering (design §6.5): auto | on | off.
    pub kitty_z: KittyZ,
    /// z value sent with the Kitty upload when negative z is enabled.
    pub kitty_z_index: i32,
    /// Spectrum height in rows (4..=8).
    pub spectrum_rows: u8,
    /// Spectrum renderer (8 styles).
    pub spectrum_style: SpectrumStyle,
    /// Draw peak caps (● / ○ / ▀ with decay).
    pub spectrum_peaks: bool,
    /// Mirror bars/caps/dots/blocks vertically.
    pub spectrum_mirror: bool,
    /// Normal background slot preset (yun | shan | xing | none).
    pub background_normal: BackgroundNormal,
    /// Stage background slot preset (spot | aurora | star | none).
    pub background_stage: BackgroundStage,
    /// Dimming percent baked into the normal background (0..=100, 5% steps in the UI).
    pub background_dim_normal: u8,
    /// Dimming percent baked into the stage background (0..=100, 5% steps in the UI).
    pub background_dim_stage: u8,
    /// Fit mode shared by both background slots.
    pub background_fit: BackgroundFit,
    /// Custom normal-slot background image file name inside `backgrounds/`
    /// (empty = use the preset).
    pub background_normal_image: String,
    /// Custom stage-slot background image file name inside `backgrounds/`
    /// (empty = use the preset).
    pub background_stage_image: String,
    /// Fit for the custom normal-slot image.
    pub background_normal_fit: BackgroundFit,
    /// Fit for the custom stage-slot image.
    pub background_stage_fit: BackgroundFit,
    /// Scale for the custom normal-slot image (0.1..=10.0).
    pub background_normal_scale: f32,
    /// Scale for the custom stage-slot image (0.1..=10.0).
    pub background_stage_scale: f32,
    /// Horizontal offset for the custom normal-slot image (-100.0..=100.0).
    pub background_normal_x: f32,
    /// Horizontal offset for the custom stage-slot image (-100.0..=100.0).
    pub background_stage_x: f32,
    /// Vertical offset for the custom normal-slot image (-100.0..=100.0).
    pub background_normal_y: f32,
    /// Vertical offset for the custom stage-slot image (-100.0..=100.0).
    pub background_stage_y: f32,
}

impl GraphicsConfig {
    /// Default negative z value (design §6.4 / §6.7 L1).
    pub const DEFAULT_KITTY_Z_INDEX: i32 = -1_100_000_000;
    /// Inclusive range accepted for `kitty_z_index`.
    pub const KITTY_Z_INDEX_MIN: i32 = i32::MIN;
    pub const KITTY_Z_INDEX_MAX: i32 = 0;
    /// Inclusive range accepted for `spectrum_bands`.
    pub const SPECTRUM_BANDS_MIN: u8 = 16;
    pub const SPECTRUM_BANDS_MAX: u8 = 64;
    /// Inclusive range accepted for `spectrum_rows`.
    pub const SPECTRUM_ROWS_MIN: u8 = 4;
    pub const SPECTRUM_ROWS_MAX: u8 = 8;
    /// Inclusive range accepted for the background dim percentages.
    pub const BACKGROUND_DIM_MIN: u8 = 0;
    pub const BACKGROUND_DIM_MAX: u8 = 100;
    /// Inclusive range accepted for the custom background slot scales.
    pub const BACKGROUND_SCALE_MIN: f32 = 0.1;
    pub const BACKGROUND_SCALE_MAX: f32 = 10.0;
    /// Inclusive range accepted for the custom background slot offsets.
    pub const BACKGROUND_OFFSET_MIN: f32 = -100.0;
    pub const BACKGROUND_OFFSET_MAX: f32 = 100.0;
}

/// Extensions accepted for custom background images (lower-case).
pub const BACKGROUND_IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// Validate a custom background image file name (a plain file directly inside
/// the config `backgrounds/` directory). An empty name means "use the slot
/// preset" and is valid. Returns the reason when rejected.
pub fn validate_background_image_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Ok(());
    }
    if name.chars().count() > 120 {
        return Err("file name is too long (max 120 characters)");
    }
    if name.contains('/') || name.contains('\\') {
        return Err("file name must not contain path separators");
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err("file name must not be a hidden or relative path entry");
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("file name must not contain control characters");
    }
    let lower = name.to_ascii_lowercase();
    let has_ext = BACKGROUND_IMAGE_EXTENSIONS
        .iter()
        .any(|ext| lower.len() > ext.len() + 1 && lower.ends_with(&format!(".{ext}")));
    if !has_ext {
        return Err("file name must end with .png, .jpg, .jpeg or .webp");
    }
    Ok(())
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
            spectrum_bands: 32,
            spectrum_fps: 30,
            spectrum_smoothing: 0.5,
            kitty_z: KittyZ::Auto,
            kitty_z_index: Self::DEFAULT_KITTY_Z_INDEX,
            spectrum_rows: 7,
            spectrum_style: SpectrumStyle::Caps,
            spectrum_peaks: true,
            spectrum_mirror: false,
            background_normal: BackgroundNormal::Yun,
            background_stage: BackgroundStage::Spot,
            background_dim_normal: 35,
            background_dim_stage: 50,
            background_fit: BackgroundFit::Cover,
            background_normal_image: String::new(),
            background_stage_image: String::new(),
            background_normal_fit: BackgroundFit::Cover,
            background_stage_fit: BackgroundFit::Cover,
            background_normal_scale: 1.0,
            background_stage_scale: 1.0,
            background_normal_x: 0.0,
            background_stage_x: 0.0,
            background_normal_y: 0.0,
            background_stage_y: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsConfig {
    pub enabled: bool,
    pub search_sidecar: bool,
    pub offset_ms: i32,
    /// Word-by-word (karaoke) lyrics.
    pub word_lyrics: bool,
    /// Show translated lines.
    pub translation: bool,
    /// Frame-rate divisor for lyric redraws (1..=8).
    pub lyric_frame_divisor: u8,
    /// Lyric size step; rendered as extra spacing between entries.
    pub font_size: LyricFontSize,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            search_sidecar: true,
            offset_ms: 0,
            word_lyrics: true,
            translation: true,
            lyric_frame_divisor: 2,
            font_size: LyricFontSize::Medium,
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
            animations: AnimationMode::Full,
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

impl UiConfig {
    /// Effective motion tier after folding the `reduce_motion` alias.
    ///
    /// `reduce_motion = true` is equivalent to `animations = "off"`; it never
    /// makes a config invalid or conflicts with `animations`.
    pub fn effective_animations(&self) -> AnimationMode {
        if self.reduce_motion {
            AnimationMode::Off
        } else {
            self.animations
        }
    }
}

/// `[providers]`: online source configuration (design §3.8 / §12.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProvidersConfig {
    pub netease: NeteaseConfig,
}

/// `[providers.netease]`: NetEase Cloud Music source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeteaseConfig {
    pub enabled: bool,
    pub quality: NeteaseQuality,
    pub cache: OnlineCacheConfig,
    pub download: OnlineDownloadConfig,
}

impl Default for NeteaseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            quality: NeteaseQuality::DEFAULT,
            cache: OnlineCacheConfig::default(),
            download: OnlineDownloadConfig::default(),
        }
    }
}

/// `[providers.netease.cache]`: online audio/cover/lyric cache limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineCacheConfig {
    pub directory: String,
    /// Cache size ceiling in MiB (64..=65536), default 2048 (2 GB).
    pub max_size_mb: u32,
    /// Maximum age of cache entries in days (1..=3650).
    pub max_age_days: u32,
    pub clean_on_startup: bool,
}

impl Default for OnlineCacheConfig {
    fn default() -> Self {
        Self {
            directory: "~/Music/ymp/cache".to_string(),
            max_size_mb: 2048,
            max_age_days: 30,
            clean_on_startup: true,
        }
    }
}

/// `[providers.netease.download]`: download destination and transcode option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineDownloadConfig {
    pub directory: String,
    pub transcode: DownloadTranscode,
    pub add_to_library: bool,
}

impl Default for OnlineDownloadConfig {
    fn default() -> Self {
        Self {
            directory: "~/Music/ymp/downloads".to_string(),
            transcode: DownloadTranscode::Original,
            add_to_library: false,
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
    pub providers: ProvidersConfig,
    /// Overrides from `[keys]`; only actions present in the file are stored.
    /// Use [`Config::effective_keymap`] for defaults merged with overrides.
    pub keys: BTreeMap<String, Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            lang: Lang::Cn,
            theme: DEFAULT_THEME.to_string(),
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
            providers: ProvidersConfig::default(),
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
    // Cloud II layers / stage toggles (v0.0.3).
    "stage",
    "source_switch",
    "menu",
    "downloads",
    "lyrics_options",
    "spectrum_style_next",
    // Search page scope cycle (Tab is reserved for source switching).
    "search_scope_next",
];

/// Default key bindings (docs/ymp.md §4.7, draft but stable for M0).
pub const DEFAULT_KEYS: &[(&str, &[&str])] = &[
    ("detach", &["q", "ctrl+c"]),
    ("quit", &["ctrl+q"]),
    ("back", &["esc"]),
    ("help", &["?", "h"]),
    ("play_pause", &["space"]),
    ("play_selected", &["enter"]),
    ("next", &["n"]),
    ("prev", &["p"]),
    ("seek_backward", &["left", ","]),
    ("seek_forward", &["right", "."]),
    ("seek_backward_long", &["shift+left"]),
    ("seek_forward_long", &["shift+right"]),
    ("volume_down", &["-", "_"]),
    ("volume_up", &["+", "="]),
    ("mute", &["0"]),
    ("move_down", &["j", "down"]),
    ("move_up", &["k", "up"]),
    ("page_down", &["pgdn"]),
    ("page_up", &["u", "pgup"]),
    ("home", &["g", "home"]),
    ("end", &["G", "end"]),
    ("mode_seq", &["1"]),
    ("mode_rev", &["2"]),
    ("mode_shuffle", &["3"]),
    ("mode_one", &["4"]),
    ("mode_all", &["5"]),
    ("cycle_mode", &[]),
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
    ("stage_cycle", &[]),
    ("command_palette", &["ctrl+k"]),
    ("open_dir", &["ctrl+o"]),
    ("view_all", &["alt+1"]),
    ("view_albums", &["alt+2"]),
    ("view_artists", &["alt+3"]),
    ("view_folders", &["alt+4"]),
    ("stage", &["ctrl+f"]),
    ("source_switch", &["tab"]),
    ("menu", &["m"]),
    ("downloads", &["d"]),
    ("lyrics_options", &["l"]),
    ("spectrum_style_next", &["b"]),
    ("search_scope_next", &["ctrl+b"]),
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
            "prefetch_next" => out.prefetch_next = r.as_bool(&key, span, item)?,
            "mix_queue" => out.mix_queue = r.as_bool(&key, span, item)?,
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
        if let Some(band) = EQ_BAND_KEYS.iter().position(|k| *k == name) {
            out.equalizer_bands_db[band] = r.as_f64_range(
                &key,
                span,
                item,
                f64::from(EQ_GAIN_MIN_DB)..=f64::from(EQ_GAIN_MAX_DB),
            )? as f32;
            continue;
        }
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
            "equalizer_enabled" => out.equalizer_enabled = r.as_bool(&key, span, item)?,
            "equalizer_preset" => {
                out.equalizer_preset = r.as_enum(
                    &key,
                    span,
                    item,
                    &EqualizerPreset::allowed(),
                    EqualizerPreset::parse,
                )?;
            }
            "equalizer_preamp_db" => {
                out.equalizer_preamp_db = r.as_f64_range(
                    &key,
                    span,
                    item,
                    f64::from(EQ_GAIN_MIN_DB)..=f64::from(EQ_GAIN_MAX_DB),
                )? as f32;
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
                out.spectrum_bands = r.as_i64_range(
                    &key,
                    span,
                    item,
                    GraphicsConfig::SPECTRUM_BANDS_MIN as i64
                        ..=GraphicsConfig::SPECTRUM_BANDS_MAX as i64,
                )? as u8;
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
                out.spectrum_rows = r.as_i64_range(
                    &key,
                    span,
                    item,
                    GraphicsConfig::SPECTRUM_ROWS_MIN as i64
                        ..=GraphicsConfig::SPECTRUM_ROWS_MAX as i64,
                )? as u8;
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
            "spectrum_peaks" => out.spectrum_peaks = r.as_bool(&key, span, item)?,
            "spectrum_mirror" => out.spectrum_mirror = r.as_bool(&key, span, item)?,
            "background_normal" => {
                out.background_normal = r.as_enum(
                    &key,
                    span,
                    item,
                    &BackgroundNormal::allowed(),
                    BackgroundNormal::parse,
                )?;
            }
            "background_stage" => {
                out.background_stage = r.as_enum(
                    &key,
                    span,
                    item,
                    &BackgroundStage::allowed(),
                    BackgroundStage::parse,
                )?;
            }
            "background_dim_normal" => {
                out.background_dim_normal = r.as_i64_range(
                    &key,
                    span,
                    item,
                    GraphicsConfig::BACKGROUND_DIM_MIN as i64
                        ..=GraphicsConfig::BACKGROUND_DIM_MAX as i64,
                )? as u8;
            }
            "background_dim_stage" => {
                out.background_dim_stage = r.as_i64_range(
                    &key,
                    span,
                    item,
                    GraphicsConfig::BACKGROUND_DIM_MIN as i64
                        ..=GraphicsConfig::BACKGROUND_DIM_MAX as i64,
                )? as u8;
            }
            "background_fit" => {
                out.background_fit = r.as_enum(
                    &key,
                    span,
                    item,
                    &BackgroundFit::allowed(),
                    BackgroundFit::parse,
                )?;
            }
            "background_normal_image" => {
                let raw = r.as_str(&key, span.clone(), item)?;
                validate_background_image_name(&raw).map_err(|reason| {
                    r.err(&key, span, format!("invalid background image name {raw:?}: {reason}"))
                })?;
                out.background_normal_image = raw;
            }
            "background_stage_image" => {
                let raw = r.as_str(&key, span.clone(), item)?;
                validate_background_image_name(&raw).map_err(|reason| {
                    r.err(&key, span, format!("invalid background image name {raw:?}: {reason}"))
                })?;
                out.background_stage_image = raw;
            }
            "background_normal_fit" => {
                out.background_normal_fit = r.as_enum(
                    &key,
                    span,
                    item,
                    &BackgroundFit::allowed(),
                    BackgroundFit::parse,
                )?;
            }
            "background_stage_fit" => {
                out.background_stage_fit = r.as_enum(
                    &key,
                    span,
                    item,
                    &BackgroundFit::allowed(),
                    BackgroundFit::parse,
                )?;
            }
            "background_normal_scale" => {
                out.background_normal_scale = r.as_f64_range(
                    &key,
                    span,
                    item,
                    0.1_f64..=10.0_f64,
                )? as f32;
            }
            "background_stage_scale" => {
                out.background_stage_scale = r.as_f64_range(
                    &key,
                    span,
                    item,
                    0.1_f64..=10.0_f64,
                )? as f32;
            }
            "background_normal_x" => {
                out.background_normal_x = r.as_f64_range(
                    &key,
                    span,
                    item,
                    -100.0_f64..=100.0_f64,
                )? as f32;
            }
            "background_stage_x" => {
                out.background_stage_x = r.as_f64_range(
                    &key,
                    span,
                    item,
                    -100.0_f64..=100.0_f64,
                )? as f32;
            }
            "background_normal_y" => {
                out.background_normal_y = r.as_f64_range(
                    &key,
                    span,
                    item,
                    -100.0_f64..=100.0_f64,
                )? as f32;
            }
            "background_stage_y" => {
                out.background_stage_y = r.as_f64_range(
                    &key,
                    span,
                    item,
                    -100.0_f64..=100.0_f64,
                )? as f32;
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
            "word_lyrics" => out.word_lyrics = r.as_bool(&key, span, item)?,
            "translation" => out.translation = r.as_bool(&key, span, item)?,
            "lyric_frame_divisor" => {
                out.lyric_frame_divisor = r.as_i64_range(&key, span, item, 1..=8)? as u8;
            }
            "font_size" => {
                out.font_size =
                    r.as_enum(&key, span, item, &LyricFontSize::allowed(), LyricFontSize::parse)?;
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

fn parse_providers(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut ProvidersConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("providers.{name}");
        match name {
            "netease" => {
                let sub = expect_table(r, &key, span, item)?;
                parse_netease(r, sub, &mut out.netease)?;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_netease(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut NeteaseConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("providers.netease.{name}");
        match name {
            "enabled" => out.enabled = r.as_bool(&key, span, item)?,
            "quality" => {
                out.quality =
                    r.as_enum(&key, span, item, &NeteaseQuality::allowed(), NeteaseQuality::parse)?;
            }
            "cache" => {
                let sub = expect_table(r, &key, span, item)?;
                parse_netease_cache(r, sub, &mut out.cache)?;
            }
            "download" => {
                let sub = expect_table(r, &key, span, item)?;
                parse_netease_download(r, sub, &mut out.download)?;
            }
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_netease_cache(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut OnlineCacheConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("providers.netease.cache.{name}");
        match name {
            "directory" => out.directory = r.as_str(&key, span, item)?,
            "max_size_mb" => {
                out.max_size_mb = r.as_i64_range(&key, span, item, 64..=65536)? as u32;
            }
            "max_age_days" => {
                out.max_age_days = r.as_i64_range(&key, span, item, 1..=3650)? as u32;
            }
            "clean_on_startup" => out.clean_on_startup = r.as_bool(&key, span, item)?,
            _ => r.warn(&key, span, "unknown key (ignored)"),
        }
    }
    Ok(())
}

fn parse_netease_download(
    r: &mut Reader<'_>,
    table: &dyn TableLike,
    out: &mut OnlineDownloadConfig,
) -> Result<(), ConfigError> {
    for (name, item) in table.iter() {
        let span = span_of(table, name, item);
        let key = format!("providers.netease.download.{name}");
        match name {
            "directory" => out.directory = r.as_str(&key, span, item)?,
            "transcode" => {
                out.transcode = r.as_enum(
                    &key,
                    span,
                    item,
                    &DownloadTranscode::allowed(),
                    DownloadTranscode::parse,
                )?;
            }
            "add_to_library" => out.add_to_library = r.as_bool(&key, span, item)?,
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
            "providers" => {
                let table = expect_table(&reader, "providers", span, item)?;
                parse_providers(&mut reader, table, &mut config.providers)?;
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

// ---------------------------------------------------------------------------
// Generic comment-preserving write-back (v0.0.3 settings page)
// ---------------------------------------------------------------------------

/// Typed value written back into `config.toml` by [`write_setting_to_file`].
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
}

impl SettingValue {
    fn to_toml_value(&self) -> Value {
        match self {
            Self::Bool(v) => Value::from(*v),
            Self::Integer(v) => Value::from(*v),
            Self::Float(v) => Value::from(*v),
            Self::String(v) => Value::from(v.clone()),
        }
    }

    /// TOML spelling used for appended tables and validation probes.
    fn render(&self) -> String {
        self.to_toml_value().to_string()
    }
}

impl From<bool> for SettingValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<f64> for SettingValue {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl From<f32> for SettingValue {
    fn from(v: f32) -> Self {
        // Keep the short decimal spelling of f32 values (0.2, not
        // 0.20000000298023224) now that the value is stored as f64.
        Self::Float(format!("{v}").parse::<f64>().unwrap_or(v as f64))
    }
}

impl From<&str> for SettingValue {
    fn from(v: &str) -> Self {
        Self::String(v.to_string())
    }
}

impl From<String> for SettingValue {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

macro_rules! setting_value_from_int {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl From<$ty> for SettingValue {
                fn from(v: $ty) -> Self {
                    Self::Integer(v as i64)
                }
            }
        )+
    };
}

setting_value_from_int!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

/// Split `section.sub.key` into table segments and the leaf key.
fn split_setting_path(key_path: &str) -> Result<(Vec<String>, String), String> {
    let segments: Vec<&str> = key_path.split('.').collect();
    for segment in &segments {
        if segment.is_empty()
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!("invalid setting key {key_path:?}"));
        }
    }
    let leaf = segments
        .last()
        .map(|s| (*s).to_string())
        .unwrap_or_default();
    let table = segments[..segments.len() - 1]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    Ok((table, leaf))
}

/// Validate a write through the same parser used for the config file, so
/// write-back can never store an unknown key or an out-of-range / wrong-type
/// value.
fn validate_setting_path(key_path: &str, value: &SettingValue) -> Result<(), String> {
    let (table, leaf) = split_setting_path(key_path)?;
    let rendered = value.render();
    let probe = if table.is_empty() {
        format!("{leaf} = {rendered}\n")
    } else {
        format!("[{}]\n{leaf} = {rendered}\n", table.join("."))
    };
    match parse_str(&probe, "<write-back>") {
        Ok(parsed) => {
            if let Some(warning) = parsed.warnings.first() {
                return Err(format!("unknown setting key {key_path:?} ({})", warning.key));
            }
            Ok(())
        }
        Err(err) => Err(format!("{key_path}: {}", err.message)),
    }
}

fn setting_matches(item: &Item, value: &SettingValue) -> bool {
    match value {
        SettingValue::Bool(v) => item.as_bool() == Some(*v),
        SettingValue::Integer(v) => item.as_integer() == Some(*v),
        SettingValue::Float(v) => item.as_float() == Some(*v),
        SettingValue::String(v) => item.as_str() == Some(v.as_str()),
    }
}

fn append_table_setting(old: &str, table: &str, leaf: &str, rendered: &str) -> String {
    let mut out = String::with_capacity(old.len() + table.len() + leaf.len() + rendered.len() + 16);
    out.push_str(old);
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push('[');
    out.push_str(table);
    out.push_str("]\n");
    out.push_str(leaf);
    out.push_str(" = ");
    out.push_str(rendered);
    out.push('\n');
    out
}

/// Rewrite one setting inside an existing document, preserving comments,
/// formatting and the order of all other keys. Returns the new document text.
fn update_setting_in_toml(
    old: &str,
    table_path: &[String],
    leaf: &str,
    value: &SettingValue,
) -> Result<String, String> {
    let mut doc: DocumentMut = old
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("existing config is not valid TOML: {}", e.message()))?;
    let new_value = value.to_toml_value();

    if table_path.is_empty() {
        let root = doc.as_table_mut();
        if let Some(existing) = root.get_mut(leaf) {
            if setting_matches(existing, value) {
                return Ok(old.to_string());
            }
            let decor = existing
                .as_value()
                .map(|v| v.decor().clone())
                .ok_or_else(|| format!("existing config has a non-value key {leaf:?}"))?;
            let mut replacement = new_value;
            *replacement.decor_mut() = decor;
            *existing = Item::Value(replacement);
            return Ok(doc.to_string());
        }
        // No top-level key yet: insert after leading comments, before tables.
        return Ok(insert_top_level_key(old, leaf, &value.render()));
    }

    // Walk existing intermediate tables without mutating anything first.
    let mut missing_table = false;
    {
        let mut current: &toml_edit::Table = doc.as_table();
        for (index, segment) in table_path.iter().enumerate() {
            match current.get(segment) {
                Some(Item::Table(next)) => current = next,
                Some(_) => {
                    return Err(format!(
                        "existing config has a non-table [{}]",
                        table_path[..=index].join(".")
                    ));
                }
                None => {
                    missing_table = true;
                    break;
                }
            }
        }
    }
    if missing_table {
        // Append the missing table verbatim after the existing text so every
        // existing byte (comments, ordering, blank lines) stays intact.
        return Ok(append_table_setting(
            old,
            &table_path.join("."),
            leaf,
            &value.render(),
        ));
    }

    let mut current: &mut toml_edit::Table = doc.as_table_mut();
    for segment in table_path {
        current = current
            .get_mut(segment)
            .and_then(|item| item.as_table_mut())
            .ok_or_else(|| format!("existing config has a non-table [{}]", table_path.join(".")))?;
    }
    if let Some(existing) = current.get_mut(leaf) {
        if setting_matches(existing, value) {
            return Ok(old.to_string());
        }
        let decor = existing
            .as_value()
            .map(|v| v.decor().clone())
            .ok_or_else(|| format!("existing config has a non-value key {leaf:?}"))?;
        let mut replacement = new_value;
        *replacement.decor_mut() = decor;
        *existing = Item::Value(replacement);
    } else {
        // An implicit table (created only as a parent of some other header)
        // needs an explicit header once it owns a key.
        current.set_implicit(false);
        current.insert(leaf, Item::Value(new_value));
    }
    Ok(doc.to_string())
}

fn write_setting_raw_to_file(
    path: &Path,
    key_path: &str,
    value: &SettingValue,
) -> std::io::Result<PathBuf> {
    let (table_path, leaf) = split_setting_path(key_path)
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    let rendered = value.render();
    let content = match std::fs::read_to_string(path) {
        Ok(old) => {
            let updated = update_setting_in_toml(&old, &table_path, &leaf, value)
                .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidData, msg))?;
            if updated == old {
                // Value already present: leave the file byte-for-byte untouched.
                return Ok(path.to_path_buf());
            }
            updated
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if table_path.is_empty() {
                format!("# ymp preferences\n{leaf} = {rendered}\n")
            } else {
                format!(
                    "# ymp preferences\n\n[{}]\n{leaf} = {rendered}\n",
                    table_path.join(".")
                )
            }
        }
        Err(e) => return Err(e),
    };
    write_atomic(path, content.as_bytes())?;
    Ok(path.to_path_buf())
}

/// Write one setting identified by its dotted key path (for example
/// `"graphics.spectrum_style"`, `"ui.mouse"` or
/// `"providers.netease.cache.max_size_mb"`) into `config.toml`.
///
/// - Preserves comments, other keys, ordering and inline comments.
/// - Inserts missing leaf keys in place; appends missing tables at the end
///   without touching existing bytes; creates the file when missing.
/// - Validates the key and value against the config schema (unknown keys and
///   wrong types / out-of-range values fail with [`std::io::ErrorKind::InvalidInput`]).
/// - Atomic write; when the value is already present the file is not touched.
pub fn write_setting_to_file(
    path: &Path,
    key_path: &str,
    value: impl Into<SettingValue>,
) -> std::io::Result<PathBuf> {
    let value = value.into();
    validate_setting_path(key_path, &value)
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    write_setting_raw_to_file(path, key_path, &value)
}

/// Path-based variant of [`write_setting_to_file`].
pub fn write_setting_to_paths(
    paths: &Paths,
    key_path: &str,
    value: impl Into<SettingValue>,
) -> std::io::Result<PathBuf> {
    write_setting_to_file(&paths.config_toml, key_path, value)
}

/// Environment-based variant of [`write_setting_to_file`].
pub fn write_setting(key_path: &str, value: impl Into<SettingValue>) -> std::io::Result<PathBuf> {
    let paths = Paths::from_env().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no HOME or XDG_CONFIG_HOME",
        )
    })?;
    write_setting_to_paths(&paths, key_path, value)
}

// --- Typed wrappers (settings page) ---------------------------------------

/// `[ui] animations` (full | lite | off).
pub fn write_animations_to_paths(paths: &Paths, mode: AnimationMode) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "ui.animations", mode.as_str())
}

/// `[ui] progress_style`.
pub fn write_progress_style_to_paths(paths: &Paths, style: ProgressStyle) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "ui.progress_style", style.as_str())
}

/// `[ui] time_format`.
pub fn write_time_format_to_paths(paths: &Paths, format: TimeFormat) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "ui.time_format", format.as_str())
}

/// `[graphics] background_normal`.
pub fn write_background_normal_to_paths(
    paths: &Paths,
    preset: BackgroundNormal,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_normal", preset.as_str())
}

/// `[graphics] background_stage`.
pub fn write_background_stage_to_paths(
    paths: &Paths,
    preset: BackgroundStage,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_stage", preset.as_str())
}

/// `[graphics] background_dim_normal` (0..=100).
pub fn write_background_dim_normal_to_paths(paths: &Paths, dim: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_dim_normal", dim)
}

/// `[graphics] background_dim_stage` (0..=100).
pub fn write_background_dim_stage_to_paths(paths: &Paths, dim: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_dim_stage", dim)
}

/// `[graphics] background_fit`.
pub fn write_background_fit_to_paths(paths: &Paths, fit: BackgroundFit) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_fit", fit.as_str())
}

/// `[graphics] background_normal_image` (file name inside `backgrounds/`;
/// empty string = use the preset).
pub fn write_background_normal_image_to_paths(
    paths: &Paths,
    image: &str,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_normal_image", image)
}

/// `[graphics] background_stage_image` (file name inside `backgrounds/`;
/// empty string = use the preset).
pub fn write_background_stage_image_to_paths(
    paths: &Paths,
    image: &str,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.background_stage_image", image)
}

/// `[graphics] spectrum_style` (8 styles).
pub fn write_spectrum_style_to_paths(
    paths: &Paths,
    style: SpectrumStyle,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_style", style.as_str())
}

/// `[graphics] spectrum_bands` (16..=64).
pub fn write_spectrum_bands_to_paths(paths: &Paths, bands: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_bands", bands)
}

/// `[graphics] spectrum_rows` (4..=8).
pub fn write_spectrum_rows_to_paths(paths: &Paths, rows: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_rows", rows)
}

/// `[graphics] spectrum_smoothing` (0.0..=0.95).
pub fn write_spectrum_smoothing_to_paths(paths: &Paths, smoothing: f32) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_smoothing", smoothing)
}

/// `[graphics] spectrum_fps` (5..=60).
pub fn write_spectrum_fps_to_paths(paths: &Paths, fps: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_fps", fps)
}

/// `[graphics] spectrum_peaks`.
pub fn write_spectrum_peaks_to_paths(paths: &Paths, peaks: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_peaks", peaks)
}

/// `[graphics] spectrum_mirror`.
pub fn write_spectrum_mirror_to_paths(paths: &Paths, mirror: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum_mirror", mirror)
}

/// `[graphics] spectrum` (master enable).
pub fn write_spectrum_enabled_to_paths(paths: &Paths, enabled: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "graphics.spectrum", enabled)
}

/// `[lyrics] offset_ms` (-5000..=5000).
pub fn write_lyrics_offset_to_paths(paths: &Paths, offset_ms: i32) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "lyrics.offset_ms", offset_ms)
}

/// `[lyrics] lyric_frame_divisor` (1..=8).
pub fn write_lyric_frame_divisor_to_paths(paths: &Paths, divisor: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "lyrics.lyric_frame_divisor", divisor)
}

/// `[lyrics] font_size` (small | medium | large).
pub fn write_lyrics_font_size_to_paths(
    paths: &Paths,
    size: LyricFontSize,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "lyrics.font_size", size.as_str())
}

/// `[providers.netease] enabled`.
pub fn write_netease_enabled_to_paths(paths: &Paths, enabled: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "providers.netease.enabled", enabled)
}

/// `[providers.netease] quality`.
pub fn write_netease_quality_to_paths(
    paths: &Paths,
    quality: NeteaseQuality,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "providers.netease.quality", quality.as_str())
}

/// `[providers.netease.cache] directory`.
pub fn write_netease_cache_dir_to_paths(paths: &Paths, directory: &str) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "providers.netease.cache.directory", directory)
}

/// `[providers.netease.cache] max_size_mb` (64..=65536).
pub fn write_netease_cache_max_size_mb_to_paths(
    paths: &Paths,
    max_size_mb: u32,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "providers.netease.cache.max_size_mb", max_size_mb)
}

/// `[providers.netease.cache] max_age_days` (1..=3650).
pub fn write_netease_cache_max_age_days_to_paths(
    paths: &Paths,
    max_age_days: u32,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "providers.netease.cache.max_age_days", max_age_days)
}

/// `[providers.netease.cache] clean_on_startup`.
pub fn write_netease_cache_clean_on_startup_to_paths(
    paths: &Paths,
    clean_on_startup: bool,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(
        paths,
        "providers.netease.cache.clean_on_startup",
        clean_on_startup,
    )
}

/// `[providers.netease.download] directory`.
pub fn write_netease_download_dir_to_paths(
    paths: &Paths,
    directory: &str,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "providers.netease.download.directory", directory)
}

/// `[providers.netease.download] transcode`.
pub fn write_netease_download_transcode_to_paths(
    paths: &Paths,
    transcode: DownloadTranscode,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(
        paths,
        "providers.netease.download.transcode",
        transcode.as_str(),
    )
}

/// `[providers.netease.download] add_to_library`.
pub fn write_netease_download_add_to_library_to_paths(
    paths: &Paths,
    add_to_library: bool,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(
        paths,
        "providers.netease.download.add_to_library",
        add_to_library,
    )
}

/// `[playback] default_mode`.
pub fn write_playback_default_mode_to_paths(paths: &Paths, mode: Preset) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.default_mode", mode.as_str())
}

/// `[playback] volume` (0..=100).
pub fn write_playback_volume_to_paths(paths: &Paths, volume: u8) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.volume", volume)
}

/// `[playback] gapless`.
pub fn write_playback_gapless_to_paths(paths: &Paths, gapless: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.gapless", gapless)
}

/// `[playback] preload`.
pub fn write_playback_preload_to_paths(paths: &Paths, preload: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.preload", preload)
}

/// `[playback] prefetch_next`.
pub fn write_playback_prefetch_next_to_paths(
    paths: &Paths,
    prefetch_next: bool,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.prefetch_next", prefetch_next)
}

/// `[playback] mix_queue`.
pub fn write_playback_mix_queue_to_paths(
    paths: &Paths,
    mix_queue: bool,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.mix_queue", mix_queue)
}

/// `[playback] replaygain`.
pub fn write_playback_replaygain_to_paths(
    paths: &Paths,
    mode: ReplayGain,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.replaygain", mode.as_str())
}

/// `[playback] resume`.
pub fn write_playback_resume_to_paths(paths: &Paths, resume: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "playback.resume", resume)
}

/// `[audio] equalizer_enabled` (default false; settings page only).
pub fn write_equalizer_enabled_to_paths(paths: &Paths, enabled: bool) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "audio.equalizer_enabled", enabled)
}

/// `[audio] equalizer_preset` (`flat | pop | rock | jazz | classical | bass |
/// treble | vocal | custom`).
pub fn write_equalizer_preset_to_paths(
    paths: &Paths,
    preset: EqualizerPreset,
) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "audio.equalizer_preset", preset.as_str())
}

/// `[audio] equalizer_preamp_db` (-12.0..=12.0 dB).
pub fn write_equalizer_preamp_db_to_paths(paths: &Paths, db: f32) -> std::io::Result<PathBuf> {
    write_setting_to_paths(paths, "audio.equalizer_preamp_db", db)
}

/// `[audio] equalizer_band_<hz>` for one band index `0..10`
/// ([`EQ_BANDS_HZ`] order).
pub fn write_equalizer_band_to_paths(
    paths: &Paths,
    band: usize,
    db: f32,
) -> std::io::Result<PathBuf> {
    let leaf = EQ_BAND_KEYS.get(band).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid equalizer band index {band} (allowed 0..=9)"),
        )
    })?;
    write_setting_to_paths(paths, &format!("audio.{leaf}"), db)
}

/// Write all 10 `[audio] equalizer_band_<hz>` gains in one call. Every band
/// is validated before anything is written, so an invalid value leaves the
/// file untouched.
pub fn write_equalizer_bands_to_paths(
    paths: &Paths,
    bands: &[f32; 10],
) -> std::io::Result<PathBuf> {
    let mut keys = Vec::with_capacity(EQ_BAND_KEYS.len());
    for (band, &db) in bands.iter().enumerate() {
        let key = format!("audio.{}", EQ_BAND_KEYS[band]);
        validate_setting_path(&key, &SettingValue::from(db))
            .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
        keys.push((key, db));
    }
    let mut last = paths.config_toml.clone();
    for (key, db) in keys {
        last = write_setting_to_paths(paths, &key, db)?;
    }
    Ok(last)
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
theme = "paper"                   # paper 默认暖纸；auto 跟随终端深浅色；或 midnight / glass / amber 与 themes/ 下主题名
theme_auto_dark = "midnight"     # theme = "auto" 且终端为深色时使用的主题名
theme_auto_light = "paper"       # theme = "auto" 且终端为浅色时使用的主题名

[playback]
default_mode = "seq"              # seq | rev | shuffle | one | all
volume = 70                       # 0..100；会话中调整写回会话快照，不改文件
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
prefetch_next = true              # 在线播放时预取下一首
mix_queue = true                  # true = 本地 + 在线混排队列；false = 仅本地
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
equalizer_enabled = false         # 均衡器开关（默认关闭；仅设置页可调）
equalizer_preset = "flat"         # flat | pop | rock | jazz | classical | bass | treble | vocal | custom
equalizer_preamp_db = 0.0         # 前置增益，-12.0..=12.0 dB（可用于防削波）
equalizer_band_31 = 0.0           # 31 Hz，-12.0..=12.0 dB
equalizer_band_62 = 0.0           # 62 Hz，-12.0..=12.0 dB
equalizer_band_125 = 0.0          # 125 Hz，-12.0..=12.0 dB
equalizer_band_250 = 0.0          # 250 Hz，-12.0..=12.0 dB
equalizer_band_500 = 0.0          # 500 Hz，-12.0..=12.0 dB
equalizer_band_1000 = 0.0         # 1000 Hz，-12.0..=12.0 dB
equalizer_band_2000 = 0.0         # 2000 Hz，-12.0..=12.0 dB
equalizer_band_4000 = 0.0         # 4000 Hz，-12.0..=12.0 dB
equalizer_band_8000 = 0.0         # 8000 Hz，-12.0..=12.0 dB
equalizer_band_16000 = 0.0        # 16000 Hz，-12.0..=12.0 dB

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
spectrum_style = "caps"           # caps | bars | mirror | dots | blocks | wave | vector | rings（旧 peaks 兼容映射 caps）
spectrum_bands = 32               # 16..64
spectrum_rows = 7                 # 4..8
spectrum_smoothing = 0.5          # 0.0..0.95
spectrum_fps = 30                 # 5..60
spectrum_peaks = true             # 峰值帽
spectrum_mirror = false           # 镜像（bars / caps / dots / blocks）
kitty_z = "auto"                  # auto | on | off；负 z 让封面画在文字之下（浮层可直接遮挡）
kitty_z_index = -1100000000       # -2147483648..0；与终端背景图冲突时调整
background_normal = "yun"         # yun | shan | xing | none；正常背景预设
background_stage = "spot"         # spot | aurora | star | none；舞台背景预设
background_dim_normal = 35        # 0..=100；正常背景变暗（%，5 为步进）
background_dim_stage = 50         # 0..=100；舞台背景变暗（%，5 为步进）
background_fit = "cover"          # cover | contain | stretch | center
background_normal_image = ""      # backgrounds/ 内文件名；空 = 使用正常背景预设
background_stage_image = ""       # backgrounds/ 内文件名；空 = 使用舞台背景预设
background_normal_fit = "cover"   # cover | contain | stretch | center；正常自定义图适应
background_stage_fit = "cover"    # cover | contain | stretch | center；舞台自定义图适应
background_normal_scale = 1.0     # 0.1..=10.0；正常自定义图缩放
background_stage_scale = 1.0      # 0.1..=10.0；舞台自定义图缩放
background_normal_x = 0.0         # -100.0..=100.0；正常自定义图水平位置
background_stage_x = 0.0          # -100.0..=100.0；舞台自定义图水平位置
background_normal_y = 0.0         # -100.0..=100.0；正常自定义图垂直位置
background_stage_y = 0.0          # -100.0..=100.0；舞台自定义图垂直位置

[lyrics]
enabled = true
word_lyrics = true                # 逐字歌词
translation = true                # 翻译
font_size = "medium"              # small | medium | large；字号档位（终端用歌词条目行距/留白体现）
search_sidecar = true
offset_ms = 0                     # -5000..5000
lyric_frame_divisor = 2           # 1..8；歌词刷新帧率分频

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
animations = "full"              # full | lite | off（旧值 auto / on 兼容为 full）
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

[providers.netease]
enabled = false                   # 启用网易云在线来源
quality = "hires"                 # standard | higher | exhigh | lossless | hires | jyeffect | vivid | sky | dolby | jymaster

[providers.netease.cache]
directory = "~/Music/ymp/cache"
max_size_mb = 2048                # 64..65536（MiB，默认 2 GB）
max_age_days = 30                 # 1..3650
clean_on_startup = true           # 启动时清理过期 / 孤儿缓存

[providers.netease.download]
directory = "~/Music/ymp/downloads"
transcode = "original"            # original | aac（AAC 256k 为 P1 占位）
add_to_library = false

# 键位：只写要覆盖的动作即可；完整动作集见 §4.7
# [keys]
# detach = ["q", "ctrl+c"]
# focus_cycle = ["w"]
# focus_prev = ["ctrl+left"]
# stage_cycle = []                 # 已移除（右侧仅显示歌词，不再切换右栏）
# command_palette = ["ctrl+k"]
# open_dir = ["ctrl+o"]
# view_all = ["alt+1"]
# view_albums = ["alt+2"]
# view_artists = ["alt+3"]
# view_folders = ["alt+4"]
# stage = ["ctrl+f"]
# source_switch = ["tab"]
# menu = ["m"]
# lyrics_options = ["l"]
# spectrum_style_next = ["b"]
# next = ["n"]
# prev = ["p"]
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
        // v0.0.3 defaults (docs/ymp-v0.0.3-implementation.md §1.1).
        let c = Config::default();
        assert_eq!(c.lang, Lang::Cn);
        assert_eq!(c.theme, "paper");
        assert_eq!(c.theme, crate::theme::DEFAULT_THEME);
        assert_eq!(c.playback.volume, 70);
        assert!(c.playback.mix_queue);
        assert!(c.playback.prefetch_next);
        assert_eq!(c.playback.default_mode, Preset::Seq);
        assert_eq!(c.audio.device, "default");
        assert_eq!(c.graphics.cell_aspect, CellAspect::Auto);
        assert_eq!(c.graphics.spectrum, true);
        assert_eq!(c.graphics.spectrum_style, SpectrumStyle::Caps);
        assert_eq!(c.graphics.spectrum_bands, 32);
        assert_eq!(c.graphics.spectrum_rows, 7);
        assert_eq!(c.graphics.spectrum_smoothing, 0.5);
        assert_eq!(c.graphics.spectrum_fps, 30);
        assert!(c.graphics.spectrum_peaks);
        assert!(!c.graphics.spectrum_mirror);
        assert_eq!(c.graphics.background_normal, BackgroundNormal::Yun);
        assert_eq!(c.graphics.background_stage, BackgroundStage::Spot);
        assert_eq!(c.graphics.background_dim_normal, 35);
        assert_eq!(c.graphics.background_dim_stage, 50);
        assert_eq!(c.graphics.background_fit, BackgroundFit::Cover);
        assert_eq!(c.graphics.kitty_z, KittyZ::Auto);
        assert_eq!(c.ui.animations, AnimationMode::Full);
        assert!(!c.ui.reduce_motion);
        assert_eq!(c.ui.effective_animations(), AnimationMode::Full);
        assert!(c.lyrics.enabled);
        assert!(c.lyrics.search_sidecar);
        assert_eq!(c.lyrics.offset_ms, 0);
        assert!(c.lyrics.word_lyrics);
        assert!(c.lyrics.translation);
        assert_eq!(c.lyrics.lyric_frame_divisor, 2);
        assert_eq!(c.lyrics.font_size, LyricFontSize::Medium);
        assert!(!c.providers.netease.enabled);
        assert_eq!(c.providers.netease.quality, NeteaseQuality::Hires);
        assert_eq!(c.providers.netease.cache.directory, "~/Music/ymp/cache");
        assert_eq!(c.providers.netease.cache.max_size_mb, 2048);
        assert_eq!(c.providers.netease.cache.max_age_days, 30);
        assert!(c.providers.netease.cache.clean_on_startup);
        assert_eq!(c.providers.netease.download.directory, "~/Music/ymp/downloads");
        assert_eq!(c.providers.netease.download.transcode, DownloadTranscode::Original);
        assert!(!c.providers.netease.download.add_to_library);
        assert_eq!(c.library.extensions.len(), 10);
        assert_eq!(c.library.cover_names.len(), 7);
        assert_eq!(c.session.idle_exit_secs, 1800);
        assert!(c.keys.is_empty());

        // The printed default config documents the new sections and defaults.
        for needle in [
            "theme = \"paper\"",
            "volume = 70",
            "prefetch_next = true",
            "mix_queue = true",
            "spectrum_style = \"caps\"",
            "spectrum_bands = 32",
            "spectrum_rows = 7",
            "spectrum_smoothing = 0.5",
            "spectrum_fps = 30",
            "spectrum_peaks = true",
            "spectrum_mirror = false",
            "background_normal = \"yun\"",
            "background_stage = \"spot\"",
            "background_dim_normal = 35",
            "background_dim_stage = 50",
            "background_fit = \"cover\"",
            "word_lyrics = true",
            "translation = true",
            "font_size = \"medium\"",
            "lyric_frame_divisor = 2",
            "animations = \"full\"",
            "[providers.netease]",
            "[providers.netease.cache]",
            "[providers.netease.download]",
            "quality = \"hires\"",
        ] {
            assert!(DEFAULT_CONFIG_TOML.contains(needle), "default config missing {needle:?}");
        }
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
                // v0.0.3: cycle_mode (m → menu) is intentionally unbound by default;
                // the stage side-column cycle was removed (right column is lyrics only).
            if keys.is_empty() {
                assert!(
                    matches!(*action, "cycle_mode" | "stage_cycle"),
                    "unexpected unbound default action: {action}"
                );
            }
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
prefetch_next = false
mix_queue = false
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
spectrum_style = "rings"
spectrum_bands = 64
spectrum_rows = 8
spectrum_fps = 24
spectrum_smoothing = 0.25
spectrum_peaks = false
spectrum_mirror = true
background_normal = "xing"
background_stage = "aurora"
background_dim_normal = 45
background_dim_stage = 62
background_fit = "contain"

[lyrics]
enabled = false
word_lyrics = false
translation = false
search_sidecar = false
offset_ms = -250
lyric_frame_divisor = 3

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
animations = "lite"

[providers.netease]
enabled = true
quality = "dolby"

[providers.netease.cache]
directory = "~/Music/custom-cache"
max_size_mb = 4096
max_age_days = 90
clean_on_startup = false

[providers.netease.download]
directory = "~/Music/custom-downloads"
transcode = "aac"
add_to_library = true

[keys]
next = ["n"]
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
        assert!(!c.playback.prefetch_next);
        assert!(!c.playback.mix_queue);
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
        assert_eq!(c.graphics.spectrum_style, SpectrumStyle::Rings);
        assert_eq!(c.graphics.spectrum_bands, 64);
        assert_eq!(c.graphics.spectrum_rows, 8);
        assert_eq!(c.graphics.spectrum_fps, 24);
        assert_eq!(c.graphics.spectrum_smoothing, 0.25);
        assert!(!c.graphics.spectrum_peaks);
        assert!(c.graphics.spectrum_mirror);
        assert_eq!(c.graphics.background_normal, BackgroundNormal::Xing);
        assert_eq!(c.graphics.background_stage, BackgroundStage::Aurora);
        assert_eq!(c.graphics.background_dim_normal, 45);
        assert_eq!(c.graphics.background_dim_stage, 62);
        assert_eq!(c.graphics.background_fit, BackgroundFit::Contain);

        assert!(!c.lyrics.enabled);
        assert!(!c.lyrics.word_lyrics);
        assert!(!c.lyrics.translation);
        assert!(!c.lyrics.search_sidecar);
        assert_eq!(c.lyrics.offset_ms, -250);
        assert_eq!(c.lyrics.lyric_frame_divisor, 3);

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
        assert_eq!(c.ui.animations, AnimationMode::Lite);

        assert!(c.providers.netease.enabled);
        assert_eq!(c.providers.netease.quality, NeteaseQuality::Dolby);
        assert_eq!(c.providers.netease.cache.directory, "~/Music/custom-cache");
        assert_eq!(c.providers.netease.cache.max_size_mb, 4096);
        assert_eq!(c.providers.netease.cache.max_age_days, 90);
        assert!(!c.providers.netease.cache.clean_on_startup);
        assert_eq!(c.providers.netease.download.directory, "~/Music/custom-downloads");
        assert_eq!(c.providers.netease.download.transcode, DownloadTranscode::Aac);
        assert!(c.providers.netease.download.add_to_library);

        let keys = c.effective_keymap();
        assert_eq!(keys["prev"], Vec::<String>::new());
        assert!(keys["prev"].is_empty());
        assert_eq!(keys["play_pause"], vec!["space"]);
        assert_eq!(keys["next"], vec!["n"]);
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
        assert_eq!(partial.providers, ProvidersConfig::default());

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
            "[graphics]\nspectrum_bands = 15\n",
            "graphics.spectrum_bands",
            "16..=64",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_bands = 65\n",
            "graphics.spectrum_bands",
            "16..=64",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_rows = 3\n",
            "graphics.spectrum_rows",
            "4..=8",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_rows = 9\n",
            "graphics.spectrum_rows",
            "4..=8",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_fps = 61\n",
            "graphics.spectrum_fps",
            "5..=60",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_fps = 4\n",
            "graphics.spectrum_fps",
            "5..=60",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_peaks = 1\n",
            "graphics.spectrum_peaks",
            "expected boolean",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_mirror = \"yes\"\n",
            "graphics.spectrum_mirror",
            "expected boolean",
            2,
        );
        expect_err(
            "[graphics]\nbackground_normal = \"moon\"\n",
            "graphics.background_normal",
            "yun | shan | xing | none",
            2,
        );
        expect_err(
            "[graphics]\nbackground_stage = \"nebula\"\n",
            "graphics.background_stage",
            "spot | aurora | star | none",
            2,
        );
        // Dim accepts every integer percent in 0..=100 (5% steps in the UI):
        // old defaults (35/50) and the legacy stage value 62 stay valid.
        for value in [0, 5, 25, 30, 35, 45, 50, 60, 62, 100] {
            let text = format!(
                "[graphics]\nbackground_dim_normal = {value}\nbackground_dim_stage = {value}\n"
            );
            let parsed = parse_str(&text, "dim.toml").unwrap();
            assert!(parsed.warnings.is_empty(), "{value}: {:?}", parsed.warnings);
            assert_eq!(parsed.config.graphics.background_dim_normal, value);
            assert_eq!(parsed.config.graphics.background_dim_stage, value);
        }
        expect_err(
            "[graphics]\nbackground_dim_normal = -1\n",
            "graphics.background_dim_normal",
            "0..=100",
            2,
        );
        expect_err(
            "[graphics]\nbackground_dim_normal = 101\n",
            "graphics.background_dim_normal",
            "0..=100",
            2,
        );
        expect_err(
            "[graphics]\nbackground_dim_normal = \"35\"\n",
            "graphics.background_dim_normal",
            "expected integer",
            2,
        );
        expect_err(
            "[graphics]\nbackground_dim_stage = -1\n",
            "graphics.background_dim_stage",
            "0..=100",
            2,
        );
        expect_err(
            "[graphics]\nbackground_dim_stage = 101\n",
            "graphics.background_dim_stage",
            "0..=100",
            2,
        );
        expect_err(
            "[graphics]\nbackground_fit = \"tile\"\n",
            "graphics.background_fit",
            "cover | contain | stretch | center",
            2,
        );
        expect_err(
            "[graphics]\nspectrum_style = \"spiral\"\n",
            "graphics.spectrum_style",
            "caps | bars | mirror | dots | blocks | wave | vector | rings",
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
            "[keys]\nnext = [\"n\"]\nhelp = [\"?\"]\nprev = []\n",
            "k.toml",
        )
        .unwrap();
        assert!(parsed.warnings.is_empty());
        let map = parsed.config.effective_keymap();
        assert_eq!(map["next"], vec!["n"]);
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

        // Tab belongs to source_switch by default now; next/prev no longer use it.
        let err = parse_str("[keys]\nnext = [\"tab\"]\n", "/x/config.toml").unwrap_err();
        assert!(err.message.contains("tab"), "{err}");
        assert!(err.message.contains("source_switch"), "{err}");
        // backtab canonicalises to shift+tab, which no default action owns.
        let parsed = parse_str("[keys]\nnext = [\"backtab\"]\n", "k.toml").unwrap();
        assert_eq!(parsed.config.effective_keymap()["next"], vec!["backtab"]);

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
spectrum_rows = 8
spectrum_style = "dots"
background_normal = "shan"
background_stage = "star"
background_dim_normal = 25
background_dim_stage = 35
background_fit = "stretch"
"#;
        let parsed = parse_str(text, "new.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let c = parsed.config;
        assert_eq!(c.theme_auto_dark, "glass");
        assert_eq!(c.theme_auto_light, "amber");
        assert_eq!(c.ui.icons, IconSet::Nerd);
        // Legacy "on" (and "auto") parse to Full.
        assert_eq!(c.ui.animations, AnimationMode::Full);
        assert_eq!(c.ui.effective_animations(), AnimationMode::Off);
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
        assert_eq!(c.graphics.spectrum_rows, 8);
        assert_eq!(c.graphics.spectrum_style, SpectrumStyle::Dots);
        assert_eq!(c.graphics.background_normal, BackgroundNormal::Shan);
        assert_eq!(c.graphics.background_stage, BackgroundStage::Star);
        assert_eq!(c.graphics.background_dim_normal, 25);
        assert_eq!(c.graphics.background_dim_stage, 35);
        assert_eq!(c.graphics.background_fit, BackgroundFit::Stretch);

        // Display / as_str round trip for every enum.
        for (rendered, expected) in [
            (IconSet::Auto.to_string(), "auto"),
            (IconSet::Ascii.to_string(), "ascii"),
            (AnimationMode::Full.to_string(), "full"),
            (AnimationMode::Lite.to_string(), "lite"),
            (AnimationMode::Off.to_string(), "off"),
            (BackgroundMode::Tint.to_string(), "tint"),
            (ProgressStyle::Bar.to_string(), "bar"),
            (ToastPosition::Bottom.to_string(), "bottom"),
            (Density::Compact.to_string(), "compact"),
            (LayoutMode::Single.to_string(), "single"),
            (StageTab::Queue.to_string(), "queue"),
            (KittyZ::Off.to_string(), "off"),
            (SpectrumStyle::Caps.to_string(), "caps"),
            (SpectrumStyle::Bars.to_string(), "bars"),
            (SpectrumStyle::Mirror.to_string(), "mirror"),
            (SpectrumStyle::Dots.to_string(), "dots"),
            (SpectrumStyle::Blocks.to_string(), "blocks"),
            (SpectrumStyle::Wave.to_string(), "wave"),
            (SpectrumStyle::Vector.to_string(), "vector"),
            (SpectrumStyle::Rings.to_string(), "rings"),
            (BackgroundNormal::Yun.to_string(), "yun"),
            (BackgroundNormal::Shan.to_string(), "shan"),
            (BackgroundNormal::Xing.to_string(), "xing"),
            (BackgroundNormal::None.to_string(), "none"),
            (BackgroundStage::Spot.to_string(), "spot"),
            (BackgroundStage::Aurora.to_string(), "aurora"),
            (BackgroundStage::Star.to_string(), "star"),
            (BackgroundStage::None.to_string(), "none"),
            (NeteaseQuality::Standard.to_string(), "standard"),
            (NeteaseQuality::Higher.to_string(), "higher"),
            (NeteaseQuality::Exhigh.to_string(), "exhigh"),
            (NeteaseQuality::Lossless.to_string(), "lossless"),
            (NeteaseQuality::Hires.to_string(), "hires"),
            (NeteaseQuality::Jyeffect.to_string(), "jyeffect"),
            (NeteaseQuality::Vivid.to_string(), "vivid"),
            (NeteaseQuality::Sky.to_string(), "sky"),
            (NeteaseQuality::Dolby.to_string(), "dolby"),
            (NeteaseQuality::Jymaster.to_string(), "jymaster"),
            (DownloadTranscode::Original.to_string(), "original"),
            (DownloadTranscode::Aac.to_string(), "aac"),
            (BackgroundFit::Cover.to_string(), "cover"),
            (BackgroundFit::Contain.to_string(), "contain"),
            (BackgroundFit::Stretch.to_string(), "stretch"),
            (BackgroundFit::Center.to_string(), "center"),
        ] {
            assert_eq!(rendered, expected);
        }
        assert_eq!(IconSet::allowed(), "auto | unicode | nerd | ascii");
        assert_eq!(KittyZ::allowed(), "auto | on | off");
        assert_eq!(AnimationMode::allowed(), "full | lite | off");
        assert_eq!(
            SpectrumStyle::allowed(),
            "caps | bars | mirror | dots | blocks | wave | vector | rings"
        );
        assert_eq!(BackgroundNormal::allowed(), "yun | shan | xing | none");
        assert_eq!(BackgroundStage::allowed(), "spot | aurora | star | none");
        assert_eq!(
            NeteaseQuality::allowed(),
            "standard | higher | exhigh | lossless | hires | jyeffect | vivid | sky | dolby | jymaster"
        );
        assert_eq!(DownloadTranscode::allowed(), "original | aac");
        assert_eq!(BackgroundFit::allowed(), "cover | contain | stretch | center");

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
        assert_eq!(defaults.graphics.spectrum_rows, 7);
        assert_eq!(defaults.graphics.spectrum_style, SpectrumStyle::Caps);
        assert_eq!(defaults.graphics.spectrum_bands, 32);
        assert_eq!(defaults.graphics.spectrum_smoothing, 0.5);
        assert_eq!(defaults.graphics.spectrum_fps, 30);
        assert!(defaults.graphics.spectrum_peaks);
        assert!(!defaults.graphics.spectrum_mirror);
        assert_eq!(defaults.ui.animations, AnimationMode::Full);
        assert_eq!(defaults.playback.volume, 70);
        assert!(defaults.playback.mix_queue);
        assert!(defaults.playback.prefetch_next);
        assert_eq!(defaults.lyrics.word_lyrics, true);
        assert_eq!(defaults.lyrics.translation, true);
        assert_eq!(defaults.lyrics.lyric_frame_divisor, 2);
        assert_eq!(defaults.providers, ProvidersConfig::default());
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
        expect_err("[ui]\nanimations = \"maybe\"\n", "ui.animations", "full | lite | off", 2);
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
        expect_err("[graphics]\nspectrum_rows = 0\n", "graphics.spectrum_rows", "4..=8", 2);
        expect_err("[graphics]\nspectrum_rows = 13\n", "graphics.spectrum_rows", "4..=8", 2);
        expect_err(
            "[graphics]\nspectrum_style = \"spiral\"\n",
            "graphics.spectrum_style",
            "caps | bars | mirror | dots | blocks | wave | vector | rings",
            2,
        );

        expect_err("theme_auto_dark = \"\"\n", "theme_auto_dark", "must not be empty", 1);
        expect_err("theme_auto_light = 3\n", "theme_auto_light", "expected string", 1);

        // The documented extremes are accepted.
        let edge = parse_str(
            "[graphics]\nkitty_z_index = -2147483648\nspectrum_rows = 4\nspectrum_bands = 16\nbackground_dim_normal = 25\nbackground_dim_stage = 62\n[lyrics]\nlyric_frame_divisor = 8\n[playback]\nvolume = 100\n[providers.netease.cache]\nmax_size_mb = 64\nmax_age_days = 3650\n",
            "edge.toml",
        )
        .unwrap()
        .config;
        assert_eq!(edge.graphics.kitty_z_index, i32::MIN);
        assert_eq!(edge.graphics.spectrum_rows, 4);
        assert_eq!(edge.graphics.spectrum_bands, 16);
        assert_eq!(edge.graphics.background_dim_normal, 25);
        assert_eq!(edge.graphics.background_dim_stage, 62);
        assert_eq!(edge.lyrics.lyric_frame_divisor, 8);
        assert_eq!(edge.playback.volume, 100);
        assert_eq!(edge.providers.netease.cache.max_size_mb, 64);
        assert_eq!(edge.providers.netease.cache.max_age_days, 3650);

        let high = parse_str(
            "[graphics]\nspectrum_rows = 8\nspectrum_bands = 64\nbackground_dim_normal = 45\nbackground_dim_stage = 35\n[lyrics]\nlyric_frame_divisor = 1\n[providers.netease.cache]\nmax_size_mb = 65536\nmax_age_days = 1\n",
            "high.toml",
        )
        .unwrap()
        .config;
        assert_eq!(high.graphics.spectrum_rows, 8);
        assert_eq!(high.graphics.spectrum_bands, 64);
        assert_eq!(high.graphics.background_dim_normal, 45);
        assert_eq!(high.graphics.background_dim_stage, 35);
        assert_eq!(high.lyrics.lyric_frame_divisor, 1);
        assert_eq!(high.providers.netease.cache.max_size_mb, 65536);
        assert_eq!(high.providers.netease.cache.max_age_days, 1);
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
        // Cloud II layer actions are configurable too (57 + 6 + 1 new = 64).
        for action in [
            "stage",
            "source_switch",
            "menu",
            "downloads",
            "lyrics_options",
            "spectrum_style_next",
            "search_scope_next",
        ] {
            assert!(KEY_ACTIONS.contains(&action), "{action} missing from KEY_ACTIONS");
        }
        assert_eq!(KEY_ACTIONS.len(), 64);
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
        // stage_cycle is kept as a configurable action but unbound by default
        // (the right column always shows lyrics; t no longer switches it).
        assert!(map["stage_cycle"].is_empty());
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

    #[test]
    fn v0_0_3_legacy_spectrum_peaks_and_animation_values_map_to_new_defaults() {
        let legacy = parse_str(
            "[graphics]\nspectrum_style = \"peaks\"\n[ui]\nanimations = \"auto\"\n",
            "legacy.toml",
        )
        .unwrap();
        assert!(legacy.warnings.is_empty(), "{:?}", legacy.warnings);
        assert_eq!(legacy.config.graphics.spectrum_style, SpectrumStyle::Caps);
        assert_eq!(legacy.config.ui.animations, AnimationMode::Full);
        assert_eq!(SpectrumStyle::Peaks, SpectrumStyle::Caps);
        assert_eq!(SpectrumStyle::parse("peaks"), Some(SpectrumStyle::Caps));
        assert_eq!(SpectrumStyle::parse("caps"), Some(SpectrumStyle::Caps));
        assert_eq!(SpectrumStyle::Peaks.as_str(), "caps");
        assert_eq!(SpectrumStyle::ALL.len(), 8);
        for raw in [
            "caps", "bars", "mirror", "dots", "blocks", "wave", "vector", "rings",
        ] {
            assert_eq!(SpectrumStyle::parse(raw).and_then(|s| Some(s.as_str())), Some(raw));
        }
        assert_eq!(SpectrumStyle::parse("spiral"), None);

        assert_eq!(AnimationMode::ALL.len(), 3);
        for (raw, expected) in [
            ("full", AnimationMode::Full),
            ("auto", AnimationMode::Full),
            ("on", AnimationMode::Full),
            ("lite", AnimationMode::Lite),
            ("off", AnimationMode::Off),
        ] {
            assert_eq!(AnimationMode::parse(raw), Some(expected), "{raw}");
        }
        assert_eq!(AnimationMode::parse("sometimes"), None);
        assert_eq!(AnimationMode::Full.as_str(), "full");

        let on = parse_str("[ui]\nanimations = \"on\"\n", "legacy.toml").unwrap();
        assert!(on.warnings.is_empty());
        assert_eq!(on.config.ui.animations, AnimationMode::Full);
        let off = parse_str("[ui]\nanimations = \"off\"\n", "legacy.toml").unwrap();
        assert_eq!(off.config.ui.animations, AnimationMode::Off);
        assert_eq!(off.config.ui.effective_animations(), AnimationMode::Off);

        // reduce_motion is an off alias and never conflicts with animations.
        let reduced = parse_str(
            "[ui]\nanimations = \"full\"\nreduce_motion = true\n",
            "legacy.toml",
        )
        .unwrap();
        assert!(reduced.warnings.is_empty());
        assert_eq!(reduced.config.ui.animations, AnimationMode::Full);
        assert_eq!(reduced.config.ui.effective_animations(), AnimationMode::Off);
        let soft = parse_str(
            "[ui]\nanimations = \"lite\"\nreduce_motion = false\n",
            "legacy.toml",
        )
        .unwrap();
        assert_eq!(soft.config.ui.effective_animations(), AnimationMode::Lite);
    }

    #[test]
    fn providers_subtree_defaults_parse_ranges_and_unknown_keys() {
        let defaults = parse_str("", "empty.toml").unwrap().config;
        assert_eq!(defaults.providers, ProvidersConfig::default());
        let n = &defaults.providers.netease;
        assert!(!n.enabled);
        assert_eq!(n.quality, NeteaseQuality::Hires);
        assert_eq!(NeteaseQuality::DEFAULT, NeteaseQuality::Hires);
        assert_eq!(NeteaseQuality::BASIC.len(), 5);
        assert_eq!(NeteaseQuality::SPECIAL.len(), 5);
        assert!(!NeteaseQuality::Hires.is_special());
        for special in NeteaseQuality::SPECIAL {
            assert!(special.is_special(), "{special}");
        }
        assert_eq!(n.cache.directory, "~/Music/ymp/cache");
        assert_eq!(n.cache.max_size_mb, 2048);
        assert_eq!(n.cache.max_age_days, 30);
        assert!(n.cache.clean_on_startup);
        assert_eq!(n.download.directory, "~/Music/ymp/downloads");
        assert_eq!(n.download.transcode, DownloadTranscode::Original);
        assert!(!n.download.add_to_library);

        // An empty [providers.netease] table keeps defaults.
        let minimal = parse_str("[providers.netease]\n", "p.toml").unwrap();
        assert!(minimal.warnings.is_empty());
        assert_eq!(minimal.config.providers, ProvidersConfig::default());

        // Inline tables work.
        let inline = parse_str(
            "providers = { netease = { enabled = true, quality = \"sky\", cache = { max_size_mb = 512 }, download = { transcode = \"aac\" } } }\n",
            "p.toml",
        )
        .unwrap();
        assert!(inline.warnings.is_empty(), "{:?}", inline.warnings);
        assert!(inline.config.providers.netease.enabled);
        assert_eq!(inline.config.providers.netease.quality, NeteaseQuality::Sky);
        assert_eq!(inline.config.providers.netease.cache.max_size_mb, 512);
        assert_eq!(inline.config.providers.netease.cache.directory, "~/Music/ymp/cache");
        assert_eq!(inline.config.providers.netease.cache.max_age_days, 30);
        assert_eq!(inline.config.providers.netease.download.transcode, DownloadTranscode::Aac);
        assert!(!inline.config.providers.netease.download.add_to_library);

        // Every quality tier parses.
        for q in NeteaseQuality::ALL {
            let text = format!("[providers.netease]\nquality = \"{}\"\n", q.as_str());
            let parsed = parse_str(&text, "q.toml").unwrap();
            assert!(parsed.warnings.is_empty());
            assert_eq!(parsed.config.providers.netease.quality, *q);
        }

        // Types and ranges fail with dotted key + line + allowed values.
        let cases: &[(&str, &str, &str)] = &[
            (
                "[providers.netease]\nenabled = \"yes\"\n",
                "providers.netease.enabled",
                "expected boolean",
            ),
            (
                "[providers.netease]\nquality = \"ultra\"\n",
                "providers.netease.quality",
                "standard | higher | exhigh | lossless | hires | jyeffect | vivid | sky | dolby | jymaster",
            ),
            (
                "[providers.netease.cache]\ndirectory = 1\n",
                "providers.netease.cache.directory",
                "expected string",
            ),
            (
                "[providers.netease.cache]\nmax_size_mb = 63\n",
                "providers.netease.cache.max_size_mb",
                "64..=65536",
            ),
            (
                "[providers.netease.cache]\nmax_size_mb = 65537\n",
                "providers.netease.cache.max_size_mb",
                "64..=65536",
            ),
            (
                "[providers.netease.cache]\nmax_age_days = 0\n",
                "providers.netease.cache.max_age_days",
                "1..=3650",
            ),
            (
                "[providers.netease.cache]\nmax_age_days = 3651\n",
                "providers.netease.cache.max_age_days",
                "1..=3650",
            ),
            (
                "[providers.netease.cache]\nclean_on_startup = 1\n",
                "providers.netease.cache.clean_on_startup",
                "expected boolean",
            ),
            (
                "[providers.netease.download]\ndirectory = []\n",
                "providers.netease.download.directory",
                "expected string",
            ),
            (
                "[providers.netease.download]\ntranscode = \"opus\"\n",
                "providers.netease.download.transcode",
                "original | aac",
            ),
            (
                "[providers.netease.download]\nadd_to_library = \"no\"\n",
                "providers.netease.download.add_to_library",
                "expected boolean",
            ),
        ];
        for (text, key, needle) in cases {
            let err = parse_str(text, "/x/config.toml").unwrap_err();
            assert_eq!(err.key.as_deref(), Some(*key), "{text}: {err}");
            assert_eq!(err.line, 2, "{text}: {err}");
            assert!(err.message.contains(needle), "{text}: {err}");
            assert!(
                err.to_string().starts_with(&format!("/x/config.toml:2: {key}:")),
                "{text}: {err}"
            );
        }
        expect_err("providers = 1\n", "providers", "expected table", 1);
        expect_err("providers = { netease = 1 }\n", "providers.netease", "expected table", 1);
        expect_err("[providers.netease]\ncache = 1\n", "providers.netease.cache", "expected table", 2);
        expect_err(
            "[providers.netease]\ndownload = []\n",
            "providers.netease.download",
            "expected table",
            2,
        );
        expect_err("[providers]\nnetease = \"on\"\n", "providers.netease", "expected table", 2);

        // Unknown keys warn with dotted key and line numbers, never fail.
        let text = "[providers]\nfoo = 1\n\n[providers.netease]\nbar = 2\n\n[providers.netease.cache]\nbaz = 3\n\n[providers.netease.download]\nqux = 4\n";
        let parsed = parse_str(text, "/x/config.toml").unwrap();
        assert_eq!(parsed.config, Config::default());
        let keys: Vec<(&str, usize)> = parsed
            .warnings
            .iter()
            .map(|w| (w.key.as_str(), w.line))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("providers.foo", 2),
                ("providers.netease.bar", 5),
                ("providers.netease.cache.baz", 8),
                ("providers.netease.download.qux", 11),
            ]
        );
        for warning in &parsed.warnings {
            assert!(
                warning
                    .to_string()
                    .starts_with("/x/config.toml:")
                    && warning.to_string().contains("unknown key"),
                "{warning}"
            );
        }
    }

    #[test]
    fn lyrics_and_playback_new_keys_validate_and_keep_defaults() {
        let defaults = parse_str("", "empty.toml").unwrap().config;
        assert!(defaults.lyrics.word_lyrics);
        assert!(defaults.lyrics.translation);
        assert_eq!(defaults.lyrics.lyric_frame_divisor, 2);
        assert_eq!(defaults.lyrics.font_size, LyricFontSize::Medium);
        assert_eq!(defaults.playback.volume, 70);
        assert!(defaults.playback.mix_queue);
        assert!(defaults.playback.prefetch_next);

        expect_err("[lyrics]\nword_lyrics = 1\n", "lyrics.word_lyrics", "expected boolean", 2);
        expect_err(
            "[lyrics]\ntranslation = \"yes\"\n",
            "lyrics.translation",
            "expected boolean",
            2,
        );
        expect_err(
            "[lyrics]\nlyric_frame_divisor = 0\n",
            "lyrics.lyric_frame_divisor",
            "1..=8",
            2,
        );
        expect_err(
            "[lyrics]\nlyric_frame_divisor = 9\n",
            "lyrics.lyric_frame_divisor",
            "1..=8",
            2,
        );
        expect_err(
            "[lyrics]\nlyric_frame_divisor = \"2\"\n",
            "lyrics.lyric_frame_divisor",
            "expected integer",
            2,
        );
        expect_err(
            "[lyrics]\nfont_size = \"huge\"\n",
            "lyrics.font_size",
            "small | medium | large",
            2,
        );
        expect_err(
            "[lyrics]\nfont_size = 2\n",
            "lyrics.font_size",
            "expected a string",
            2,
        );
        expect_err("[playback]\nmix_queue = 1\n", "playback.mix_queue", "expected boolean", 2);
        expect_err(
            "[playback]\nprefetch_next = \"on\"\n",
            "playback.prefetch_next",
            "expected boolean",
            2,
        );
        expect_err("[playback]\nvolume = 70.5\n", "playback.volume", "expected integer", 2);

        let parsed = parse_str(
            "[lyrics]\nlyric_frame_divisor = 1\nword_lyrics = false\ntranslation = false\nfont_size = \"large\"\n[playback]\nvolume = 70\nmix_queue = false\n",
            "n.toml",
        )
        .unwrap();
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.config.lyrics.lyric_frame_divisor, 1);
        assert_eq!(parsed.config.lyrics.font_size, LyricFontSize::Large);
        assert!(!parsed.config.lyrics.word_lyrics);
        assert!(!parsed.config.lyrics.translation);
        assert!(!parsed.config.playback.mix_queue);
        assert!(parsed.config.playback.prefetch_next);
        assert_eq!(parsed.config.playback.volume, 70);
    }

    #[test]
    fn lyric_font_size_enum_roundtrips_and_defaults_to_medium() {
        assert_eq!(LyricFontSize::default(), LyricFontSize::Medium);
        assert_eq!(
            LyricFontSize::ALL,
            &[LyricFontSize::Small, LyricFontSize::Medium, LyricFontSize::Large]
        );
        assert_eq!(LyricFontSize::allowed(), "small | medium | large");
        for size in LyricFontSize::ALL {
            assert_eq!(LyricFontSize::parse(size.as_str()), Some(*size));
            assert_eq!(size.to_string(), size.as_str());
        }
        assert_eq!(LyricFontSize::Small.gap_rows(), 0);
        assert_eq!(LyricFontSize::Medium.gap_rows(), 1);
        assert_eq!(LyricFontSize::Large.gap_rows(), 2);
        assert!(LyricFontSize::parse("huge").is_none());
        assert!(LyricFontSize::parse("").is_none());
        assert!(LyricFontSize::parse("Medium").is_none());

        // Template advertises the key and the default document parses cleanly.
        assert!(DEFAULT_CONFIG_TOML.contains("font_size = \"medium\""));
        let parsed = parse_str(DEFAULT_CONFIG_TOML, "default.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.lyrics.font_size, LyricFontSize::Medium);

        // Per-size parsing and error reporting.
        for (raw, want) in [
            ("small", LyricFontSize::Small),
            ("medium", LyricFontSize::Medium),
            ("large", LyricFontSize::Large),
        ] {
            let parsed =
                parse_str(&format!("[lyrics]\nfont_size = \"{raw}\"\n"), "f.toml").unwrap();
            assert!(parsed.warnings.is_empty());
            assert_eq!(parsed.config.lyrics.font_size, want);
        }
        let err = parse_str("[lyrics]\nfont_size = \"huge\"\n", "f.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some("lyrics.font_size"));
        assert_eq!(err.line, 2);
        assert!(
            err.message.contains("small | medium | large"),
            "{}",
            err.message
        );
    }

    #[test]
    fn write_setting_preserves_comments_and_handles_missing_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# my config\ntheme = \"paper\" # keep theme\nlang = \"cn\"\n\n[playback]\nvolume = 70 # keep volume\nmix_queue = true # keep mix\n\n[graphics]\n# graphics comment\nspectrum_style = \"caps\" # keep style\nbackground_dim_normal = 35 # keep dim\n\n[ui]\nmouse = true # keep mouse\n";
        fs::write(&path, original).unwrap();

        // Existing leaf: value replaced, inline comment and structure kept.
        write_setting_to_file(&path, "graphics.spectrum_style", "vector").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("spectrum_style = \"vector\" # keep style"),
            "{text}"
        );
        for needle in [
            "# my config",
            "theme = \"paper\" # keep theme",
            "volume = 70 # keep volume",
            "# graphics comment",
            "mouse = true # keep mouse",
        ] {
            assert!(text.contains(needle), "missing {needle:?}:\n{text}");
        }

        // Bool, integer and float leaves.
        write_setting_to_file(&path, "ui.mouse", false).unwrap();
        write_setting_to_file(&path, "playback.volume", 60).unwrap();
        write_setting_to_file(&path, "graphics.background_dim_normal", 45).unwrap();
        write_setting_to_file(&path, "graphics.spectrum_smoothing", 0.2_f32).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("mouse = false # keep mouse"), "{text}");
        assert!(text.contains("volume = 60 # keep volume"), "{text}");
        assert!(text.contains("background_dim_normal = 45 # keep dim"), "{text}");
        // f32 keeps its short decimal spelling.
        assert!(text.contains("spectrum_smoothing = 0.2"), "{text}");

        // Missing leaf in an existing table is inserted into that table.
        write_setting_to_file(&path, "graphics.spectrum_peaks", false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let peaks_pos = text.find("spectrum_peaks = false").unwrap();
        let ui_pos = text.find("[ui]").unwrap();
        assert!(
            peaks_pos < ui_pos,
            "new graphics key must stay inside [graphics]:\n{text}"
        );

        // Missing nested tables are appended without rewriting existing bytes.
        let before_append = text.clone();
        write_setting_to_file(&path, "providers.netease.cache.max_size_mb", 4096).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(&before_append), "{text}");
        assert!(
            text.ends_with("[providers.netease.cache]\nmax_size_mb = 4096\n"),
            "{text}"
        );

        // A second key in the materialised parent tables inserts its leaf
        // without duplicating or losing tables.
        write_setting_to_file(&path, "providers.netease.enabled", true).unwrap();
        write_setting_to_file(&path, "providers.netease.cache.clean_on_startup", false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert!(parsed.config.providers.netease.enabled);
        assert_eq!(parsed.config.providers.netease.cache.max_size_mb, 4096);
        assert!(!parsed.config.providers.netease.cache.clean_on_startup);
        assert_eq!(parsed.config.graphics.spectrum_style, SpectrumStyle::Vector);
        assert_eq!(parsed.config.graphics.background_dim_normal, 45);
        assert!(!parsed.config.graphics.spectrum_peaks);
        assert_eq!(parsed.config.graphics.spectrum_smoothing, 0.2);
        assert_eq!(parsed.config.playback.volume, 60);
        assert!(!parsed.config.ui.mouse);
        assert!(text.contains("# my config"), "{text}");
        assert_eq!(text.matches("[providers.netease]").count(), 1, "{text}");
        assert_eq!(text.matches("[providers.netease.cache]").count(), 1, "{text}");
        for needle in [
            "theme = \"paper\" # keep theme",
            "volume = 60 # keep volume",
            "spectrum_style = \"vector\" # keep style",
            "mouse = false # keep mouse",
        ] {
            assert!(text.contains(needle), "missing {needle:?}:\n{text}");
        }

        // Top-level missing key goes after leading comments and before tables.
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("config.toml");
        fs::write(&path2, "# header\n\n[playback]\nvolume = 70\n").unwrap();
        write_setting_to_file(&path2, "theme", "glass").unwrap();
        let text2 = fs::read_to_string(&path2).unwrap();
        assert!(
            text2.starts_with("# header\n\ntheme = \"glass\"\n[playback]\nvolume = 70\n"),
            "{text2}"
        );
        assert_eq!(parse_str(&text2, "config.toml").unwrap().config.theme, "glass");

        // Missing file: created with a header and no temp files left behind.
        let dir3 = tempfile::tempdir().unwrap();
        let path3 = dir3.path().join("nested/config.toml");
        write_setting_to_file(&path3, "providers.netease.cache.clean_on_startup", false).unwrap();
        let text3 = fs::read_to_string(&path3).unwrap();
        assert!(text3.starts_with("# ymp preferences\n"), "{text3}");
        assert!(text3.contains("[providers.netease.cache]"), "{text3}");
        let parsed3 = parse_str(&text3, "config.toml").unwrap();
        assert!(parsed3.warnings.is_empty());
        assert!(!parsed3.config.providers.netease.cache.clean_on_startup);
        let leftovers: Vec<String> = fs::read_dir(path3.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn write_setting_validates_schema_and_never_writes_invalid_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# keep\n[playback]\nvolume = 70 # vol\n";
        fs::write(&path, original).unwrap();

        // Same value: file untouched byte-for-byte.
        write_setting_to_file(&path, "playback.volume", 70).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let cases: Vec<(&str, SettingValue, &str)> = vec![
            ("ui.bogus", SettingValue::Bool(true), "unknown setting key"),
            ("mystery.key", SettingValue::Bool(true), "unknown setting key"),
            ("playback.volume", SettingValue::Integer(101), "0..=100"),
            ("playback.volume", SettingValue::Integer(-1), "0..=100"),
            ("playback.volume", SettingValue::Float(70.5), "expected integer"),
            ("playback.volume", SettingValue::String("70".into()), "expected integer"),
            (
                "ui.animations",
                SettingValue::String("maybe".into()),
                "full | lite | off",
            ),
            (
                "graphics.background_dim_normal",
                SettingValue::Integer(101),
                "0..=100",
            ),
            (
                "graphics.background_dim_normal",
                SettingValue::Integer(-1),
                "0..=100",
            ),
            (
                "graphics.background_dim_stage",
                SettingValue::Integer(101),
                "0..=100",
            ),
            (
                "graphics.background_fit",
                SettingValue::String("tile".into()),
                "cover | contain | stretch | center",
            ),
            (
                "graphics.spectrum_style",
                SettingValue::String("spiral".into()),
                "caps | bars | mirror | dots | blocks | wave | vector | rings",
            ),
            (
                "lyrics.lyric_frame_divisor",
                SettingValue::Integer(9),
                "1..=8",
            ),
            (
                "lyrics.font_size",
                SettingValue::String("huge".into()),
                "small | medium | large",
            ),
            (
                "providers.netease.quality",
                SettingValue::String("ultra".into()),
                "standard | higher | exhigh | lossless | hires | jyeffect | vivid | sky | dolby | jymaster",
            ),
            (
                "providers.netease.cache.max_size_mb",
                SettingValue::Integer(63),
                "64..=65536",
            ),
            (
                "providers.netease.cache.max_age_days",
                SettingValue::Integer(0),
                "1..=3650",
            ),
            (
                "providers.netease.download.transcode",
                SettingValue::String("flac".into()),
                "original | aac",
            ),
            ("theme", SettingValue::String(String::new()), "must not be empty"),
            ("lang", SettingValue::String("fr".into()), "cn | en"),
            ("bad key", SettingValue::Bool(true), "invalid setting key"),
            ("ui..mouse", SettingValue::Bool(true), "invalid setting key"),
        ];
        for (key, value, needle) in cases {
            let err = write_setting_to_file(&path, key, value.clone()).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{key}: {err}");
            assert!(err.to_string().contains(needle), "{key}: {err}");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                original,
                "{key} must not touch the file"
            );
        }

        // Dim now accepts any percent in 0..=100 through the generic writer
        // (30 and 60 used to be rejected by the old fixed-step allow-list).
        write_setting_to_file(&path, "graphics.background_dim_normal", 30).unwrap();
        write_setting_to_file(&path, "graphics.background_dim_stage", 60).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert_eq!(parsed.config.graphics.background_dim_normal, 30);
        assert_eq!(parsed.config.graphics.background_dim_stage, 60);

        // Legacy spellings are accepted by the generic writer too.
        write_setting_to_file(&path, "ui.animations", "auto").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("volume = 70 # vol"), "{text}");
        assert!(text.contains("animations = \"auto\""), "{text}");
        assert_eq!(
            parse_str(&text, "config.toml").unwrap().config.ui.animations,
            AnimationMode::Full
        );

        // Corrupt existing TOML is rejected without overwriting.
        let broken = "not = [valid\n";
        fs::write(&path, broken).unwrap();
        let err = write_setting_to_file(&path, "playback.volume", 50).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);

        // Non-table existing parent is rejected without overwriting.
        let bad_table = "[ui]\nmouse = true\n";
        fs::write(&path, bad_table).unwrap();
        write_setting_to_file(&path, "ui.animations", "lite").unwrap();
        let good = fs::read_to_string(&path).unwrap();
        assert_eq!(
            parse_str(&good, "config.toml").unwrap().config.ui.animations,
            AnimationMode::Lite
        );
        fs::write(&path, "ui = 1\n").unwrap();
        let err = write_setting_to_file(&path, "ui.mouse", false).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), "ui = 1\n");
    }


    #[test]
    fn write_setting_generic_covers_theme_lang_ui_and_lyrics_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        write_setting_to_paths(&paths, "theme", "auto").unwrap();
        write_setting_to_paths(&paths, "lang", "en").unwrap();
        write_setting_to_paths(&paths, "ui.mouse", false).unwrap();
        write_setting_to_paths(&paths, "ui.show_help_hints", false).unwrap();
        write_setting_to_paths(&paths, "ui.lyrics_follow", false).unwrap();
        write_setting_to_paths(&paths, "ui.animations", "full").unwrap();
        write_setting_to_paths(&paths, "lyrics.enabled", false).unwrap();
        write_setting_to_paths(&paths, "lyrics.word_lyrics", false).unwrap();
        write_setting_to_paths(&paths, "lyrics.translation", false).unwrap();
        write_setting_to_paths(&paths, "lyrics.offset_ms", -50).unwrap();
        write_setting_to_paths(&paths, "lyrics.lyric_frame_divisor", 3).unwrap();
        write_setting_to_paths(&paths, "lyrics.font_size", "large").unwrap();
        write_lyrics_font_size_to_paths(&paths, LyricFontSize::Large).unwrap();
        write_setting_to_paths(&paths, "playback.mix_queue", false).unwrap();
        write_setting_to_paths(&paths, "playback.prefetch_next", false).unwrap();
        write_setting_to_paths(&paths, "playback.resume", false).unwrap();
        write_setting_to_paths(&paths, "playback.gapless", false).unwrap();
        write_setting_to_paths(&paths, "playback.preload", false).unwrap();
        write_setting_to_paths(&paths, "playback.replaygain", "track").unwrap();
        write_setting_to_paths(&paths, "playback.prefetch_next", false).unwrap();
        write_setting_to_paths(&paths, "graphics.background_normal", "xing").unwrap();
        write_setting_to_paths(&paths, "graphics.background_stage", "star").unwrap();
        write_setting_to_paths(&paths, "graphics.background_dim_normal", 25).unwrap();
        write_setting_to_paths(&paths, "graphics.background_dim_stage", 35).unwrap();
        write_setting_to_paths(&paths, "graphics.background_fit", "center").unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_style", "vector").unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_bands", 16).unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_rows", 4).unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_smoothing", 0.8).unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_fps", 15).unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_peaks", false).unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum_mirror", true).unwrap();
        write_setting_to_paths(&paths, "graphics.spectrum", false).unwrap();
        write_setting_to_paths(&paths, "ui.animations", "off").unwrap();
        write_setting_to_paths(&paths, "providers.netease.enabled", true).unwrap();
        write_setting_to_paths(&paths, "providers.netease.quality", "vivid").unwrap();
        write_setting_to_paths(&paths, "providers.netease.cache.directory", "~/c").unwrap();
        write_setting_to_paths(&paths, "providers.netease.cache.max_size_mb", 1024_u32).unwrap();
        write_setting_to_paths(&paths, "providers.netease.cache.max_age_days", 7_u32).unwrap();
        write_setting_to_paths(&paths, "providers.netease.cache.clean_on_startup", false).unwrap();
        write_setting_to_paths(&paths, "providers.netease.download.directory", "~/d").unwrap();
        write_setting_to_paths(&paths, "providers.netease.download.transcode", "original").unwrap();
        write_setting_to_paths(&paths, "providers.netease.download.add_to_library", true).unwrap();

        let text = fs::read_to_string(paths.config_file()).unwrap();
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let c = parsed.config;
        assert_eq!(c.theme, "auto");
        assert_eq!(c.lang, Lang::En);
        assert!(!c.ui.mouse);
        assert!(!c.ui.show_help_hints);
        assert!(!c.ui.lyrics_follow);
        assert_eq!(c.ui.animations, AnimationMode::Off);
        assert!(!c.lyrics.enabled);
        assert!(!c.lyrics.word_lyrics);
        assert!(!c.lyrics.translation);
        assert_eq!(c.lyrics.offset_ms, -50);
        assert_eq!(c.lyrics.lyric_frame_divisor, 3);
        assert_eq!(c.lyrics.font_size, LyricFontSize::Large);
        assert!(!c.playback.mix_queue);
        assert!(!c.playback.prefetch_next);
        assert!(!c.playback.resume);
        assert!(!c.playback.gapless);
        assert!(!c.playback.preload);
        assert_eq!(c.playback.replaygain, ReplayGain::Track);
        assert_eq!(c.graphics.background_normal, BackgroundNormal::Xing);
        assert_eq!(c.graphics.background_stage, BackgroundStage::Star);
        assert_eq!(c.graphics.background_dim_normal, 25);
        assert_eq!(c.graphics.background_dim_stage, 35);
        assert_eq!(c.graphics.background_fit, BackgroundFit::Center);
        assert_eq!(c.graphics.spectrum_style, SpectrumStyle::Vector);
        assert_eq!(c.graphics.spectrum_bands, 16);
        assert_eq!(c.graphics.spectrum_rows, 4);
        assert_eq!(c.graphics.spectrum_smoothing, 0.8);
        assert_eq!(c.graphics.spectrum_fps, 15);
        assert!(!c.graphics.spectrum_peaks);
        assert!(c.graphics.spectrum_mirror);
        assert!(!c.graphics.spectrum);
        assert!(c.providers.netease.enabled);
        assert_eq!(c.providers.netease.quality, NeteaseQuality::Vivid);
        assert_eq!(c.providers.netease.cache.directory, "~/c");
        assert_eq!(c.providers.netease.cache.max_size_mb, 1024);
        assert_eq!(c.providers.netease.cache.max_age_days, 7);
        assert!(!c.providers.netease.cache.clean_on_startup);
        assert_eq!(c.providers.netease.download.directory, "~/d");
        assert_eq!(c.providers.netease.download.transcode, DownloadTranscode::Original);
        assert!(c.providers.netease.download.add_to_library);

        // Result is still a valid default-like config document.
        let reparsed = parse_str(&text, "config.toml").unwrap();
        assert_eq!(reparsed.config, c);
        assert!(!text.contains(".tmp"));
    }

    #[test]
    fn typed_write_helpers_cover_settings_page_and_preserve_comments() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        fs::create_dir_all(paths.config_file().parent().unwrap()).unwrap();
        let original = r#"# settings fixture
theme = "paper" # keep theme

[playback]
default_mode = "seq" # keep mode
volume = 70 # keep volume
gapless = true # keep gapless
preload = true # keep preload
prefetch_next = true # keep prefetch
mix_queue = true # keep mix
replaygain = "off" # keep replaygain
resume = true # keep resume

[graphics]
spectrum = true # keep spectrum
spectrum_style = "caps" # keep style
spectrum_bands = 32 # keep bands
spectrum_rows = 7 # keep rows
spectrum_smoothing = 0.5 # keep smoothing
spectrum_fps = 30 # keep fps
spectrum_peaks = true # keep peaks
spectrum_mirror = false # keep mirror
background_normal = "yun" # keep normal
background_stage = "spot" # keep stage
background_dim_normal = 35 # keep dimnormal
background_dim_stage = 50 # keep dimstage
background_fit = "cover" # keep fit

[lyrics]
offset_ms = 0 # keep offset
lyric_frame_divisor = 2 # keep divisor

[ui]
animations = "full" # keep anim
progress_style = "scale" # keep progress
time_format = "auto" # keep time

[providers.netease]
enabled = false # keep enabled
quality = "hires" # keep quality

[providers.netease.cache]
directory = "~/Music/ymp/cache" # keep cdir
max_size_mb = 2048 # keep msize
max_age_days = 30 # keep mage
clean_on_startup = true # keep clean

[providers.netease.download]
directory = "~/Music/ymp/downloads" # keep ddir
transcode = "original" # keep transcode
add_to_library = false # keep addlib
"#;
        fs::write(paths.config_file(), original).unwrap();

        write_animations_to_paths(&paths, AnimationMode::Lite).unwrap();
        write_progress_style_to_paths(&paths, ProgressStyle::Bar).unwrap();
        write_time_format_to_paths(&paths, TimeFormat::MmSs).unwrap();
        write_background_normal_to_paths(&paths, BackgroundNormal::Shan).unwrap();
        write_background_stage_to_paths(&paths, BackgroundStage::Aurora).unwrap();
        write_background_dim_normal_to_paths(&paths, 45).unwrap();
        write_background_dim_stage_to_paths(&paths, 62).unwrap();
        write_background_fit_to_paths(&paths, BackgroundFit::Contain).unwrap();
        write_spectrum_style_to_paths(&paths, SpectrumStyle::Blocks).unwrap();
        write_spectrum_bands_to_paths(&paths, 48).unwrap();
        write_spectrum_rows_to_paths(&paths, 8).unwrap();
        write_spectrum_smoothing_to_paths(&paths, 0.2).unwrap();
        write_spectrum_fps_to_paths(&paths, 60).unwrap();
        write_spectrum_peaks_to_paths(&paths, false).unwrap();
        write_spectrum_mirror_to_paths(&paths, true).unwrap();
        write_spectrum_enabled_to_paths(&paths, false).unwrap();
        write_lyrics_offset_to_paths(&paths, 50).unwrap();
        write_lyric_frame_divisor_to_paths(&paths, 3).unwrap();
        write_netease_enabled_to_paths(&paths, true).unwrap();
        write_netease_quality_to_paths(&paths, NeteaseQuality::Jymaster).unwrap();
        write_netease_cache_dir_to_paths(&paths, "~/Music/cache2").unwrap();
        write_netease_cache_max_size_mb_to_paths(&paths, 4096).unwrap();
        write_netease_cache_max_age_days_to_paths(&paths, 90).unwrap();
        write_netease_cache_clean_on_startup_to_paths(&paths, false).unwrap();
        write_netease_download_dir_to_paths(&paths, "~/Music/dl2").unwrap();
        write_netease_download_transcode_to_paths(&paths, DownloadTranscode::Aac).unwrap();
        write_netease_download_add_to_library_to_paths(&paths, true).unwrap();
        write_playback_default_mode_to_paths(&paths, Preset::Shuffle).unwrap();
        write_playback_volume_to_paths(&paths, 60).unwrap();
        write_playback_gapless_to_paths(&paths, false).unwrap();
        write_playback_preload_to_paths(&paths, false).unwrap();
        write_playback_prefetch_next_to_paths(&paths, false).unwrap();
        write_playback_mix_queue_to_paths(&paths, false).unwrap();
        write_playback_replaygain_to_paths(&paths, ReplayGain::Album).unwrap();
        write_playback_resume_to_paths(&paths, false).unwrap();

        let text = fs::read_to_string(paths.config_file()).unwrap();
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let c = parsed.config;
        assert_eq!(c.ui.animations, AnimationMode::Lite);
        assert_eq!(c.ui.progress_style, ProgressStyle::Bar);
        assert_eq!(c.ui.time_format, TimeFormat::MmSs);
        assert_eq!(c.graphics.background_normal, BackgroundNormal::Shan);
        assert_eq!(c.graphics.background_stage, BackgroundStage::Aurora);
        assert_eq!(c.graphics.background_dim_normal, 45);
        assert_eq!(c.graphics.background_dim_stage, 62);
        assert_eq!(c.graphics.background_fit, BackgroundFit::Contain);
        assert_eq!(c.graphics.spectrum_style, SpectrumStyle::Blocks);
        assert_eq!(c.graphics.spectrum_bands, 48);
        assert_eq!(c.graphics.spectrum_rows, 8);
        assert_eq!(c.graphics.spectrum_smoothing, 0.2);
        assert_eq!(c.graphics.spectrum_fps, 60);
        assert!(!c.graphics.spectrum_peaks);
        assert!(c.graphics.spectrum_mirror);
        assert!(!c.graphics.spectrum);
        assert_eq!(c.lyrics.offset_ms, 50);
        assert_eq!(c.lyrics.lyric_frame_divisor, 3);
        assert!(c.providers.netease.enabled);
        assert_eq!(c.providers.netease.quality, NeteaseQuality::Jymaster);
        assert_eq!(c.providers.netease.cache.directory, "~/Music/cache2");
        assert_eq!(c.providers.netease.cache.max_size_mb, 4096);
        assert_eq!(c.providers.netease.cache.max_age_days, 90);
        assert!(!c.providers.netease.cache.clean_on_startup);
        assert_eq!(c.providers.netease.download.directory, "~/Music/dl2");
        assert_eq!(c.providers.netease.download.transcode, DownloadTranscode::Aac);
        assert!(c.providers.netease.download.add_to_library);
        assert_eq!(c.playback.default_mode, Preset::Shuffle);
        assert_eq!(c.playback.volume, 60);
        assert!(!c.playback.gapless);
        assert!(!c.playback.preload);
        assert!(!c.playback.prefetch_next);
        assert!(!c.playback.mix_queue);
        assert_eq!(c.playback.replaygain, ReplayGain::Album);
        assert!(!c.playback.resume);
        assert_eq!(c.theme, "paper");

        for needle in [
            "# settings fixture",
            "theme = \"paper\" # keep theme",
            "default_mode = \"shuffle\" # keep mode",
            "volume = 60 # keep volume",
            "gapless = false # keep gapless",
            "preload = false # keep preload",
            "prefetch_next = false # keep prefetch",
            "mix_queue = false # keep mix",
            "replaygain = \"album\" # keep replaygain",
            "resume = false # keep resume",
            "spectrum = false # keep spectrum",
            "spectrum_style = \"blocks\" # keep style",
            "spectrum_bands = 48 # keep bands",
            "spectrum_rows = 8 # keep rows",
            "spectrum_smoothing = 0.2 # keep smoothing",
            "spectrum_fps = 60 # keep fps",
            "spectrum_peaks = false # keep peaks",
            "spectrum_mirror = true # keep mirror",
            "background_normal = \"shan\" # keep normal",
            "background_stage = \"aurora\" # keep stage",
            "background_dim_normal = 45 # keep dimnormal",
            "background_dim_stage = 62 # keep dimstage",
            "background_fit = \"contain\" # keep fit",
            "offset_ms = 50 # keep offset",
            "lyric_frame_divisor = 3 # keep divisor",
            "animations = \"lite\" # keep anim",
            "progress_style = \"bar\" # keep progress",
            "time_format = \"mm:ss\" # keep time",
            "enabled = true # keep enabled",
            "quality = \"jymaster\" # keep quality",
            "directory = \"~/Music/cache2\" # keep cdir",
            "max_size_mb = 4096 # keep msize",
            "max_age_days = 90 # keep mage",
            "clean_on_startup = false # keep clean",
            "directory = \"~/Music/dl2\" # keep ddir",
            "transcode = \"aac\" # keep transcode",
            "add_to_library = true # keep addlib",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        // Section order is preserved.
        let pb = text.find("[playback]").unwrap();
        let gfx = text.find("[graphics]").unwrap();
        let lyr = text.find("[lyrics]").unwrap();
        let ui = text.find("[ui]").unwrap();
        let net = text.find("[providers.netease]").unwrap();
        let cache = text.find("[providers.netease.cache]").unwrap();
        let dl = text.find("[providers.netease.download]").unwrap();
        assert!(pb < gfx && gfx < lyr && lyr < ui && ui < net && net < cache && cache < dl, "{text}");

        // Out-of-range values are rejected and leave the file untouched.
        let before = fs::read_to_string(paths.config_file()).unwrap();
        let errors = [
            write_background_dim_normal_to_paths(&paths, 101).unwrap_err(),
            write_background_dim_stage_to_paths(&paths, 101).unwrap_err(),
            write_spectrum_bands_to_paths(&paths, 15).unwrap_err(),
            write_spectrum_rows_to_paths(&paths, 9).unwrap_err(),
            write_spectrum_smoothing_to_paths(&paths, 0.96).unwrap_err(),
            write_spectrum_fps_to_paths(&paths, 61).unwrap_err(),
            write_lyrics_offset_to_paths(&paths, 5001).unwrap_err(),
            write_lyric_frame_divisor_to_paths(&paths, 0).unwrap_err(),
            write_netease_cache_max_size_mb_to_paths(&paths, 63).unwrap_err(),
            write_netease_cache_max_age_days_to_paths(&paths, 3651).unwrap_err(),
            write_playback_volume_to_paths(&paths, 101).unwrap_err(),
        ];
        for err in &errors {
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
        }
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before);

        // Writing the current value again leaves the file byte-for-byte untouched.
        write_animations_to_paths(&paths, AnimationMode::Lite).unwrap();
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before);
    }


    #[test]
    fn custom_background_slot_defaults_and_old_configs_keep_working() {
        let c = Config::default();
        assert_eq!(c.graphics.background_normal_image, "");
        assert_eq!(c.graphics.background_stage_image, "");
        assert_eq!(c.graphics.background_normal_fit, BackgroundFit::Cover);
        assert_eq!(c.graphics.background_stage_fit, BackgroundFit::Cover);
        assert_eq!(c.graphics.background_normal_scale, 1.0);
        assert_eq!(c.graphics.background_stage_scale, 1.0);
        assert_eq!(c.graphics.background_normal_x, 0.0);
        assert_eq!(c.graphics.background_stage_x, 0.0);
        assert_eq!(c.graphics.background_normal_y, 0.0);
        assert_eq!(c.graphics.background_stage_y, 0.0);

        // The printed default config documents every new key and still parses
        // back to Config::default().
        for needle in [
            "background_normal_image = \"\"",
            "background_stage_image = \"\"",
            "background_normal_fit = \"cover\"",
            "background_stage_fit = \"cover\"",
            "background_normal_scale = 1.0",
            "background_stage_scale = 1.0",
            "background_normal_x = 0.0",
            "background_stage_x = 0.0",
            "background_normal_y = 0.0",
            "background_stage_y = 0.0",
        ] {
            assert!(
                DEFAULT_CONFIG_TOML.contains(needle),
                "default config missing {needle:?}"
            );
        }

        // An old config without any custom-slot key keeps the defaults and
        // emits no warnings.
        let old = parse_str(
            "[graphics]\nbackground_normal = \"shan\"\nbackground_fit = \"contain\"\n",
            "old.toml",
        )
        .unwrap();
        assert!(old.warnings.is_empty(), "{:?}", old.warnings);
        assert_eq!(old.config.graphics.background_normal, BackgroundNormal::Shan);
        assert_eq!(old.config.graphics.background_normal_image, "");
        assert_eq!(old.config.graphics.background_normal_scale, 1.0);
        assert_eq!(old.config.graphics.background_stage_y, 0.0);
    }

    #[test]
    fn custom_background_slot_keys_parse_and_validate() {
        let parsed = parse_str(
            r#"
[graphics]
background_normal_image = "city-night.png"
background_stage_image = "aurora_WEBP.webp"
background_normal_fit = "contain"
background_stage_fit = "stretch"
background_normal_scale = 1.5
background_stage_scale = 10
background_normal_x = -100
background_stage_x = 100.0
background_normal_y = 12.5
background_stage_y = -7.5
"#,
            "custom.toml",
        )
        .unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let g = parsed.config.graphics;
        assert_eq!(g.background_normal_image, "city-night.png");
        assert_eq!(g.background_stage_image, "aurora_WEBP.webp");
        assert_eq!(g.background_normal_fit, BackgroundFit::Contain);
        assert_eq!(g.background_stage_fit, BackgroundFit::Stretch);
        assert_eq!(g.background_normal_scale, 1.5);
        assert_eq!(g.background_stage_scale, 10.0);
        assert_eq!(g.background_normal_x, -100.0);
        assert_eq!(g.background_stage_x, 100.0);
        assert_eq!(g.background_normal_y, 12.5);
        assert_eq!(g.background_stage_y, -7.5);

        // Every image name extension is accepted case-insensitively.
        for name in ["a.png", "b.jpg", "c.jpeg", "d.webp", "e.PNG"] {
            assert!(validate_background_image_name(name).is_ok(), "{name}");
            let ok = parse_str(
                &format!("[graphics]\nbackground_normal_image = \"{name}\"\n"),
                "ok.toml",
            );
            assert!(ok.is_ok(), "{name}: {ok:?}");
        }
        assert!(validate_background_image_name("").is_ok());

        let bad_names = [
            ("dir/city.png", "path separators"),
            ("dir\\\\city.png", "path separators"),
            ("/tmp/city.png", "path separators"),
            ("../city.png", "path separators"),
            ("..", ""),
            (".", ""),
            (".hidden.png", "hidden"),
            ("notes.txt", ".png, .jpg, .jpeg or .webp"),
            ("city.png.exe", ".png, .jpg, .jpeg or .webp"),
            ("noext", ".png, .jpg, .jpeg or .webp"),
            (".png", "hidden"),
        ];
        for (name, needle) in bad_names {
            let err = validate_background_image_name(name).unwrap_err();
            assert!(err.contains(needle), "{name}: {err}");
            let probe = format!(
                "[graphics]\nbackground_normal_image = \"{}\"\n",
                name.replace('\\', "\\\\")
            );
            let parsed = parse_str(&probe, "bad.toml").unwrap_err();
            assert_eq!(parsed.key.as_deref(), Some("graphics.background_normal_image"), "{name}");
            assert!(parsed.message.contains("invalid background image name"), "{name}: {}", parsed.message);
        }
        // A 121-character file name is rejected.
        let long = format!("{}.png", "a".repeat(118));
        assert!(validate_background_image_name(&long).unwrap_err().contains("too long"));

        // Ranges and types.
        let wide = parse_str(
            "[graphics]\nbackground_normal_image = \"wide.png\"\nbackground_stage_fit = \"contain\"\nbackground_normal_scale = 0.1\nbackground_stage_scale = 10.0\nbackground_normal_x = -100.0\nbackground_stage_x = 100.0\nbackground_normal_y = -100.0\nbackground_stage_y = 100.0\n",
            "edge.toml",
        )
        .unwrap();
        assert!(wide.warnings.is_empty());
        assert_eq!(wide.config.graphics.background_normal_scale, 0.1);
        assert_eq!(wide.config.graphics.background_stage_scale, 10.0);

        let bad_values: Vec<(&str, &str)> = vec![
            ("[graphics]\nbackground_normal_scale = 0.05\n", "graphics.background_normal_scale"),
            ("[graphics]\nbackground_normal_scale = 10.1\n", "graphics.background_normal_scale"),
            ("[graphics]\nbackground_stage_scale = 0\n", "graphics.background_stage_scale"),
            ("[graphics]\nbackground_normal_x = -100.5\n", "graphics.background_normal_x"),
            ("[graphics]\nbackground_stage_x = 101\n", "graphics.background_stage_x"),
            ("[graphics]\nbackground_normal_y = 100.1\n", "graphics.background_normal_y"),
            ("[graphics]\nbackground_stage_y = -101\n", "graphics.background_stage_y"),
            ("[graphics]\nbackground_normal_y = \"10\"\n", "graphics.background_normal_y"),
            ("[graphics]\nbackground_normal_image = 7\n", "graphics.background_normal_image"),
            ("[graphics]\nbackground_normal_fit = \"tile\"\n", "graphics.background_normal_fit"),
            ("[graphics]\nbackground_stage_fit = \"fill\"\n", "graphics.background_stage_fit"),
        ];
        for (text, key) in bad_values {
            let err = parse_str(text, "bad.toml").unwrap_err();
            assert_eq!(err.key.as_deref(), Some(key), "{text}: {}", err.message);
        }
    }

    #[test]
    fn custom_background_slot_write_back_preserves_comments_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        fs::create_dir_all(paths.config_file().parent().unwrap()).unwrap();
        let original = "# keep header\n[graphics]\n# keep comment\nbackground_normal = \"yun\" # keep normal\nbackground_fit = \"cover\" # keep fit\n";
        fs::write(paths.config_file(), original).unwrap();

        write_background_normal_image_to_paths(&paths, "city night.png").unwrap();
        write_background_stage_image_to_paths(&paths, "stage.webp").unwrap();
        write_setting_to_paths(&paths, "graphics.background_normal_fit", "contain").unwrap();
        write_setting_to_paths(&paths, "graphics.background_stage_fit", "stretch").unwrap();
        write_setting_to_paths(&paths, "graphics.background_normal_scale", 1.5_f32).unwrap();
        write_setting_to_paths(&paths, "graphics.background_stage_scale", 2.5_f32).unwrap();
        write_setting_to_paths(&paths, "graphics.background_normal_x", -25.0_f32).unwrap();
        write_setting_to_paths(&paths, "graphics.background_stage_x", 35.0_f32).unwrap();
        write_setting_to_paths(&paths, "graphics.background_normal_y", 15.0_f32).unwrap();
        write_setting_to_paths(&paths, "graphics.background_stage_y", -45.0_f32).unwrap();

        let text = fs::read_to_string(paths.config_file()).unwrap();
        for needle in [
            "# keep header",
            "# keep comment",
            "background_normal = \"yun\" # keep normal",
            "background_fit = \"cover\" # keep fit",
            "background_normal_image = \"city night.png\"",
            "background_stage_image = \"stage.webp\"",
            "background_normal_fit = \"contain\"",
            "background_stage_fit = \"stretch\"",
            "background_normal_scale = 1.5",
            "background_stage_scale = 2.5",
            "background_normal_x = -25.0",
            "background_stage_x = 35.0",
            "background_normal_y = 15.0",
            "background_stage_y = -45.0",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let g = parsed.config.graphics;
        assert_eq!(g.background_normal_image, "city night.png");
        assert_eq!(g.background_stage_image, "stage.webp");
        assert_eq!(g.background_normal_fit, BackgroundFit::Contain);
        assert_eq!(g.background_stage_fit, BackgroundFit::Stretch);
        assert_eq!(g.background_normal_scale, 1.5);
        assert_eq!(g.background_stage_scale, 2.5);
        assert_eq!(g.background_normal_x, -25.0);
        assert_eq!(g.background_stage_x, 35.0);
        assert_eq!(g.background_normal_y, 15.0);
        assert_eq!(g.background_stage_y, -45.0);

        // Invalid writes are rejected through the shared schema and never touch
        // the file; clearing an image name back to "" is allowed.
        let before = fs::read_to_string(paths.config_file()).unwrap();
        let cases: Vec<(&str, SettingValue, &str)> = vec![
            ("graphics.background_normal_image", SettingValue::String("dir/x.png".into()), "path separators"),
            ("graphics.background_stage_image", SettingValue::String("../x.png".into()), "path separators"),
            ("graphics.background_normal_image", SettingValue::String("x.exe".into()), ".png, .jpg, .jpeg or .webp"),
            ("graphics.background_normal_image", SettingValue::Integer(1), "expected string"),
            ("graphics.background_normal_scale", SettingValue::Float(0.0), "0.1..=10"),
            ("graphics.background_stage_scale", SettingValue::Float(10.5), "0.1..=10"),
            ("graphics.background_normal_x", SettingValue::Float(-101.0), "-100..=100"),
            ("graphics.background_stage_y", SettingValue::Float(100.5), "-100..=100"),
            ("graphics.background_normal_fit", SettingValue::String("tile".into()), "cover | contain | stretch | center"),
            ("graphics.background_stage_fit", SettingValue::String("fill".into()), "cover | contain | stretch | center"),
        ];
        for (key, value, needle) in cases {
            let err = write_setting_to_file(&paths.config_toml, key, value).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{key}: {err}");
            assert!(err.to_string().contains(needle), "{key}: {err}");
            assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before, "{key}");
        }
        write_background_normal_image_to_paths(&paths, "").unwrap();
        write_background_stage_image_to_paths(&paths, "").unwrap();
        let cleared = parse_str(&fs::read_to_string(paths.config_file()).unwrap(), "config.toml").unwrap();
        assert_eq!(cleared.config.graphics.background_normal_image, "");
        assert_eq!(cleared.config.graphics.background_stage_image, "");
    }

    #[test]
    fn equalizer_config_defaults_toml_and_parsing() {
        // Defaults: disabled, flat, 0 dB preamp and bands.
        let c = Config::default();
        assert!(!c.audio.equalizer_enabled);
        assert_eq!(c.audio.equalizer_preset, EqualizerPreset::Flat);
        assert_eq!(c.audio.equalizer_preamp_db, 0.0);
        assert_eq!(c.audio.equalizer_bands_db, [0.0; 10]);
        assert_eq!(c.audio.equalizer_bands(), [0.0; 10]);
        assert_eq!(c.audio.equalizer(), EqualizerSettings::default());
        assert!(EqualizerSettings::from_config(&c).is_bypass());
        assert_eq!(
            EQ_BANDS_HZ,
            [31, 62, 125, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000]
        );
        assert_eq!(EQ_BAND_KEYS.len(), 10);
        assert_eq!(EQ_GAIN_MIN_DB, -12.0);
        assert_eq!(EQ_GAIN_MAX_DB, 12.0);

        // Default TOML documents every equalizer key with Chinese comments and
        // still parses back to defaults (no warnings).
        for needle in [
            "equalizer_enabled = false",
            "# 均衡器开关（默认关闭；仅设置页可调）",
            "equalizer_preset = \"flat\"",
            "# flat | pop | rock | jazz | classical | bass | treble | vocal | custom",
            "equalizer_preamp_db = 0.0",
            "-12.0..=12.0 dB",
            "equalizer_band_31 = 0.0",
            "equalizer_band_62 = 0.0",
            "equalizer_band_125 = 0.0",
            "equalizer_band_250 = 0.0",
            "equalizer_band_500 = 0.0",
            "equalizer_band_1000 = 0.0",
            "equalizer_band_2000 = 0.0",
            "equalizer_band_4000 = 0.0",
            "equalizer_band_8000 = 0.0",
            "equalizer_band_16000 = 0.0",
        ] {
            assert!(
                DEFAULT_CONFIG_TOML.contains(needle),
                "default config missing {needle:?}"
            );
        }
        let parsed_default = parse_str(DEFAULT_CONFIG_TOML, "default.toml").unwrap();
        assert!(
            parsed_default.warnings.is_empty(),
            "{:?}",
            parsed_default.warnings
        );
        assert_eq!(parsed_default.config, Config::default());

        // An old config without equalizer keys keeps defaults and zero warnings.
        let old = parse_str(
            "[audio]\ndevice = \"USB DAC\"\noutput_buffer_ms = 200\n",
            "old.toml",
        )
        .unwrap();
        assert!(old.warnings.is_empty(), "{:?}", old.warnings);
        assert_eq!(old.config.audio.device, "USB DAC");
        assert_eq!(old.config.audio.equalizer(), EqualizerSettings::default());

        // Every equalizer key parses; integers are accepted for float fields.
        let parsed = parse_str(
            r#"
[audio]
equalizer_enabled = true
equalizer_preset = "rock"
equalizer_preamp_db = -3.5
equalizer_band_31 = 4.0
equalizer_band_62 = 3
equalizer_band_125 = -1.25
equalizer_band_250 = 0.0
equalizer_band_500 = 2.5
equalizer_band_1000 = -6.0
equalizer_band_2000 = 5.5
equalizer_band_4000 = -2.0
equalizer_band_8000 = 1.25
equalizer_band_16000 = 6.0
"#,
            "eq.toml",
        )
        .unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let eq = parsed.config.audio.equalizer();
        assert!(eq.enabled);
        assert_eq!(eq.preset, EqualizerPreset::Rock);
        assert_eq!(eq.preamp_db, -3.5);
        assert_eq!(
            eq.bands_db,
            [4.0, 3.0, -1.25, 0.0, 2.5, -6.0, 5.5, -2.0, 1.25, 6.0]
        );
        assert!(!eq.is_bypass());
        assert_eq!(parsed.config.audio.equalizer_bands(), eq.bands_db);
        assert_eq!(EqualizerSettings::from_config(&parsed.config), eq);

        // Enabled but flat (0 dB preamp + 0 dB bands) is still bypass.
        let flat_enabled = parse_str("[audio]\nequalizer_enabled = true\n", "flat.toml").unwrap();
        assert!(flat_enabled.config.audio.equalizer().is_bypass());
        // Non-zero preamp alone is not bypass.
        let preamp_only = parse_str(
            "[audio]\nequalizer_enabled = true\nequalizer_preamp_db = 1.0\n",
            "pre.toml",
        )
        .unwrap();
        assert!(!preamp_only.config.audio.equalizer().is_bypass());
    }

    #[test]
    fn equalizer_config_rejects_invalid_values_with_key_and_line() {
        expect_err(
            "[audio]\nequalizer_preset = \"dance\"\n",
            "audio.equalizer_preset",
            "flat | pop | rock | jazz | classical | bass | treble | vocal | custom",
            2,
        );
        expect_err(
            "[audio]\nequalizer_preset = 1\n",
            "audio.equalizer_preset",
            "expected a string",
            2,
        );
        expect_err(
            "[audio]\nequalizer_enabled = 1\n",
            "audio.equalizer_enabled",
            "expected boolean",
            2,
        );
        for raw in ["12.01", "-12.01", "13", "nan", "inf"] {
            let err = parse(&format!("[audio]\nequalizer_preamp_db = {raw}\n")).unwrap_err();
            assert_eq!(
                err.key.as_deref(),
                Some("audio.equalizer_preamp_db"),
                "{raw}: {err}"
            );
            assert_eq!(err.line, 2, "{raw}: {err}");
            assert!(err.message.contains("-12..=12"), "{raw}: {err}");
            assert!(err.message.contains("out of range"), "{raw}: {err}");
        }
        let band_keys = [
            "equalizer_band_31",
            "equalizer_band_62",
            "equalizer_band_125",
            "equalizer_band_250",
            "equalizer_band_500",
            "equalizer_band_1000",
            "equalizer_band_2000",
            "equalizer_band_4000",
            "equalizer_band_8000",
            "equalizer_band_16000",
        ];
        for key in band_keys {
            // Boundary values are accepted with no warnings.
            let ok_hi = parse(&format!("[audio]\n{key} = 12.0\n")).unwrap();
            assert!(ok_hi.warnings.is_empty(), "{key}: {:?}", ok_hi.warnings);
            let ok_lo = parse(&format!("[audio]\n{key} = -12\n")).unwrap();
            assert!(ok_lo.warnings.is_empty(), "{key}: {:?}", ok_lo.warnings);
            // Out-of-range values name the exact key.
            for raw in ["12.5", "-12.5"] {
                expect_err(
                    &format!("[audio]\n{key} = {raw}\n"),
                    &format!("audio.{key}"),
                    "-12..=12",
                    2,
                );
            }
            expect_err(
                &format!("[audio]\n{key} = \"loud\"\n"),
                &format!("audio.{key}"),
                "expected a number",
                2,
            );
        }
        // Equalizer keys are recognized (not reported as unknown).
        let parsed = parse_str(
            "[audio]\nequalizer_band_1000 = 3.0\nequalizer_preset = \"custom\"\n",
            "ok.toml",
        )
        .unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.audio.equalizer_bands_db[5], 3.0);
        assert_eq!(parsed.config.audio.equalizer_preset, EqualizerPreset::Custom);
        // A genuinely unknown audio key still warns.
        let unknown = parse_str("[audio]\nequalizer_band_32 = 1.0\n", "bad.toml").unwrap();
        assert_eq!(unknown.warnings.len(), 1);
        assert_eq!(unknown.warnings[0].key, "audio.equalizer_band_32");
    }

    #[test]
    fn equalizer_presets_curves_and_detection() {
        assert_eq!(
            EqualizerPreset::allowed(),
            "flat | pop | rock | jazz | classical | bass | treble | vocal | custom"
        );
        assert_eq!(EqualizerPreset::ALL.len(), 9);
        for &preset in EqualizerPreset::ALL {
            assert_eq!(EqualizerPreset::parse(preset.as_str()), Some(preset));
            assert_eq!(
                EqualizerPreset::parse(&format!(" {} ", preset.as_str())),
                Some(preset)
            );
            assert_eq!(preset.to_string(), preset.as_str());
            match preset_bands(preset) {
                Some(curve) => {
                    assert_ne!(preset, EqualizerPreset::Custom);
                    assert!(
                        curve.iter().all(|g| g.is_finite() && (-6.0..=6.0).contains(g)),
                        "{preset:?}: {curve:?}"
                    );
                    assert_eq!(
                        detect_preset(&curve),
                        preset,
                        "curve for {preset:?} must detect itself"
                    );
                }
                None => assert_eq!(preset, EqualizerPreset::Custom),
            }
        }
        assert_eq!(preset_bands(EqualizerPreset::Flat), Some([0.0; 10]));
        assert_eq!(preset_bands(EqualizerPreset::Custom), None);
        assert_eq!(EqualizerPreset::parse("bogus"), None);
        assert_eq!(EqualizerPreset::parse("ROCK"), None);
        assert_eq!(detect_preset(&[0.0; 10]), EqualizerPreset::Flat);

        let mut edited = preset_bands(EqualizerPreset::Rock).unwrap();
        edited[3] += 0.5;
        assert_eq!(detect_preset(&edited), EqualizerPreset::Custom);
        let custom = EqualizerSettings {
            enabled: true,
            preset: EqualizerPreset::Custom,
            preamp_db: 0.0,
            bands_db: edited,
        };
        assert_eq!(custom.detected_preset(), EqualizerPreset::Custom);

        let rock = EqualizerSettings {
            enabled: false,
            preset: EqualizerPreset::Rock,
            preamp_db: 0.0,
            bands_db: preset_bands(EqualizerPreset::Rock).unwrap(),
        };
        assert!(rock.is_bypass(), "disabled is bypass regardless of bands");
        assert_eq!(rock.detected_preset(), EqualizerPreset::Rock);

        // Characteristic shapes: bass lifts lows, treble lifts highs, vocal
        // lifts mids, rock lifts both ends.
        let bass = preset_bands(EqualizerPreset::Bass).unwrap();
        let treble = preset_bands(EqualizerPreset::Treble).unwrap();
        let vocal = preset_bands(EqualizerPreset::Vocal).unwrap();
        let rock_curve = preset_bands(EqualizerPreset::Rock).unwrap();
        assert!(bass[0] >= 4.0 && bass[9] <= 0.0);
        assert!(treble[9] >= 4.0 && treble[0] <= 0.0);
        assert!(vocal[5] >= 2.0 && vocal[0] < 0.0);
        assert!(rock_curve[0] > 0.0 && rock_curve[9] > 0.0 && rock_curve[5] <= 0.0);
    }

    #[test]
    fn write_setting_equalizer_keys_preserve_comments_and_reject_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        fs::create_dir_all(paths.config_file().parent().unwrap()).unwrap();
        let original = r#"# equalizer fixture
[audio]
device = "default" # keep device
output_buffer_ms = 150 # keep buffer
equalizer_enabled = false # keep enabled
equalizer_preset = "flat" # keep preset
equalizer_preamp_db = 0.0 # keep preamp
equalizer_band_31 = 0.0 # keep b31
equalizer_band_62 = 0.0 # keep b62
equalizer_band_125 = 0.0 # keep b125
equalizer_band_250 = 0.0 # keep b250
equalizer_band_500 = 0.0 # keep b500
equalizer_band_1000 = 0.0 # keep b1000
equalizer_band_2000 = 0.0 # keep b2000
equalizer_band_4000 = 0.0 # keep b4000
equalizer_band_8000 = 0.0 # keep b8000
equalizer_band_16000 = 0.0 # keep b16000
"#;
        fs::write(paths.config_file(), original).unwrap();

        // Typed helpers and the generic writer both handle equalizer keys.
        write_equalizer_enabled_to_paths(&paths, true).unwrap();
        write_equalizer_preset_to_paths(&paths, EqualizerPreset::Rock).unwrap();
        write_equalizer_preamp_db_to_paths(&paths, -3.5).unwrap();
        write_equalizer_band_to_paths(&paths, 9, -2.5).unwrap();
        write_setting_to_paths(&paths, "audio.equalizer_band_500", 3.0).unwrap();
        write_setting_to_paths(&paths, "audio.equalizer_band_1000", -3.0).unwrap();
        write_setting_to_paths(&paths, "audio.equalizer_preset", "custom").unwrap();

        let text = fs::read_to_string(paths.config_file()).unwrap();
        for needle in [
            "# equalizer fixture",
            "device = \"default\" # keep device",
            "output_buffer_ms = 150 # keep buffer",
            "equalizer_enabled = true # keep enabled",
            "equalizer_preset = \"custom\" # keep preset",
            "equalizer_preamp_db = -3.5 # keep preamp",
            "equalizer_band_31 = 0.0 # keep b31",
            "equalizer_band_500 = 3.0 # keep b500",
            "equalizer_band_1000 = -3.0 # keep b1000",
            "equalizer_band_16000 = -2.5 # keep b16000",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let eq = parsed.config.audio.equalizer();
        assert!(eq.enabled);
        assert_eq!(eq.preset, EqualizerPreset::Custom);
        assert_eq!(eq.preamp_db, -3.5);
        assert_eq!(
            eq.bands_db,
            [0.0, 0.0, 0.0, 0.0, 3.0, -3.0, 0.0, 0.0, 0.0, -2.5]
        );

        // Writing the same value again leaves the file byte-for-byte untouched.
        let before = fs::read_to_string(paths.config_file()).unwrap();
        write_equalizer_enabled_to_paths(&paths, true).unwrap();
        write_equalizer_preset_to_paths(&paths, EqualizerPreset::Custom).unwrap();
        write_setting_to_paths(&paths, "audio.equalizer_band_500", 3.0).unwrap();
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before);

        // Invalid values are rejected with InvalidInput and leave the file untouched.
        let invalid: Vec<(String, SettingValue, &str)> = vec![
            (
                "audio.equalizer_enabled".into(),
                SettingValue::String("yes".into()),
                "expected boolean",
            ),
            (
                "audio.equalizer_preset".into(),
                SettingValue::String("dance".into()),
                "flat | pop | rock | jazz | classical | bass | treble | vocal | custom",
            ),
            (
                "audio.equalizer_preamp_db".into(),
                SettingValue::Float(12.5),
                "-12..=12",
            ),
            (
                "audio.equalizer_preamp_db".into(),
                SettingValue::Float(-12.5),
                "-12..=12",
            ),
            (
                "audio.equalizer_preamp_db".into(),
                SettingValue::Float(f64::NAN),
                "out of range",
            ),
            (
                "audio.equalizer_band_31".into(),
                SettingValue::Float(12.01),
                "-12..=12",
            ),
            (
                "audio.equalizer_band_16000".into(),
                SettingValue::Float(-100.0),
                "-12..=12",
            ),
            (
                "audio.equalizer_band_1000".into(),
                SettingValue::String("3".into()),
                "expected a number",
            ),
            (
                "audio.equalizer_band_500".into(),
                SettingValue::Bool(true),
                "expected a number",
            ),
        ];
        for (key, value, needle) in invalid {
            let err = write_setting_to_paths(&paths, &key, value).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{key}: {err}");
            assert!(err.to_string().contains(needle), "{key}: {err}");
            assert_eq!(
                fs::read_to_string(paths.config_file()).unwrap(),
                before,
                "{key}"
            );
        }
        assert_eq!(
            write_equalizer_band_to_paths(&paths, 10, 1.0)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            write_equalizer_band_to_paths(&paths, 0, 12.5)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            write_equalizer_preamp_db_to_paths(&paths, f32::NAN)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before);

        // Writing all 10 bands validates everything first (no partial write).
        let bad_bands = [0.0, 0.0, 0.0, 0.0, 0.0, 13.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(
            write_equalizer_bands_to_paths(&paths, &bad_bands)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read_to_string(paths.config_file()).unwrap(), before);

        let good_bands = preset_bands(EqualizerPreset::Jazz).unwrap();
        write_equalizer_bands_to_paths(&paths, &good_bands).unwrap();
        write_equalizer_preset_to_paths(&paths, EqualizerPreset::Jazz).unwrap();
        let text = fs::read_to_string(paths.config_file()).unwrap();
        let parsed = parse_str(&text, "config.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.config.audio.equalizer_preset, EqualizerPreset::Jazz);
        assert_eq!(parsed.config.audio.equalizer_bands_db, good_bands);
        assert_eq!(
            detect_preset(&parsed.config.audio.equalizer_bands_db),
            EqualizerPreset::Jazz
        );
        for needle in [
            "# equalizer fixture",
            "device = \"default\" # keep device",
            "output_buffer_ms = 150 # keep buffer",
            "equalizer_band_31 = 2.0 # keep b31",
            "equalizer_band_1000 = -0.5 # keep b1000",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }

        // A fresh config without an [audio] table gets one appended.
        let fresh = tempfile::tempdir().unwrap();
        let fresh_paths = Paths::from_home(fresh.path());
        write_equalizer_enabled_to_paths(&fresh_paths, true).unwrap();
        write_equalizer_band_to_paths(&fresh_paths, 5, 3.0).unwrap();
        let text = fs::read_to_string(fresh_paths.config_file()).unwrap();
        assert!(text.contains("[audio]"), "{text}");
        let parsed = parse_str(&text, "fresh.toml").unwrap();
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert!(parsed.config.audio.equalizer_enabled);
        assert_eq!(parsed.config.audio.equalizer_bands_db[5], 3.0);
    }
}


