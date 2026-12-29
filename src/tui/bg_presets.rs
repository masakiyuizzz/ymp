// Public preset catalogue/helper API: parts are used by the App backdrop
// pipeline and the rest are exercised by tests and background.rs.
#![allow(dead_code)]

//! Procedural background presets for the dual-background feature
//! (UI design §5.3: normal slot = yun/shan/xing, stage slot = spot/aurora/star).
//!
//! Everything here is deterministic: the same theme tokens, theme name,
//! preset, dim and pixel size always produce byte-identical PNG output. No
//! wall-clock time, no RNG crate, no browser/JS runtime.
//!
//! Pipeline:
//! 1. [`render_preset`] paints one preset into an RGBA raster at the requested
//!    pixel size with the theme's colours and the dim amount baked in.
//! 2. [`encode_preset_png`] turns that raster into PNG bytes.
//! 3. [`ensure_preset_cached`] renders/encodes once and stores the PNG
//!    atomically in `cache_dir`, keyed by theme (name + token fingerprint),
//!    preset, dim and pixel size. Repeated calls reuse the file when its PNG
//!    header still matches the requested size.
//!
//! Wiring to the Kitty background layer: `background::preset_background_spec`
//! turns a preset into a `BackgroundSpec` whose `image` is the cached absolute
//! PNG path, so the existing [`crate::tui::background::BackgroundEngine`] can
//! upload it as the negative-z layer. `BgPreset::None` maps to "no spec":
//! the caller hides the layer and paints plain `bg.base`.
//!
//! Dim baking: dark themes blend towards `#04050A`, amber towards a warm
//! near-black (keeps the amber monochrome), paper towards warm dark ink at
//! 60% strength so paper backgrounds visibly dim without turning gray. Pixels
//! never get lighter when dim increases.

use std::f32::consts::PI;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use image::{DynamicImage, ImageFormat, RgbaImage};

use crate::theme::{builtin, ThemeTokens, TokenId};

// ---------------------------------------------------------------------------
// Public vocabulary
// ---------------------------------------------------------------------------

/// Which background slot a preset belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresetSlot {
    /// Bottom page + left of right sheets (`background_normal`).
    Normal,
    /// Full-window stage only (`background_stage`).
    Stage,
}

impl PresetSlot {
    pub const ALL: [Self; 2] = [Self::Normal, Self::Stage];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Stage => "stage",
        }
    }
}

/// Normal-slot presets (config key `background_normal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NormalPreset {
    /// 云纹 — paper fibres, ink cloud curls, fine grid, large cloud arcs.
    Yun,
    /// 远山 — warm dusk gradient, pale sun, five mountain layers, mist, birds.
    Shan,
    /// 星图 — deep indigo night, constellation polylines, ~150 stars, nebula glow.
    Xing,
    /// 无 — no background image; fall back to plain `bg.base`.
    None,
}

impl NormalPreset {
    /// Allowed values in config order (yun / shan / xing / none).
    pub const ALL: [Self; 4] = [Self::Yun, Self::Shan, Self::Xing, Self::None];
    /// Selectable image presets (None excluded).
    pub const NON_NONE: [Self; 3] = [Self::Yun, Self::Shan, Self::Xing];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yun => "yun",
            Self::Shan => "shan",
            Self::Xing => "xing",
            Self::None => "none",
        }
    }

    pub const fn id(self) -> &'static str {
        self.as_str()
    }

    /// Parse a config value (trimmed, ASCII case-insensitive). Only normal-slot
    /// ids are accepted; stage ids return `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "yun" => Some(Self::Yun),
            "shan" => Some(Self::Shan),
            "xing" => Some(Self::Xing),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    pub const fn name_zh(self) -> &'static str {
        match self {
            Self::Yun => "云纹",
            Self::Shan => "远山",
            Self::Xing => "星图",
            Self::None => "无",
        }
    }

    pub const fn name_en(self) -> &'static str {
        match self {
            Self::Yun => "Clouds",
            Self::Shan => "Far Hills",
            Self::Xing => "Star Map",
            Self::None => "None",
        }
    }

    pub const fn to_bg(self) -> BgPreset {
        match self {
            Self::Yun => BgPreset::Yun,
            Self::Shan => BgPreset::Shan,
            Self::Xing => BgPreset::Xing,
            Self::None => BgPreset::None,
        }
    }

    /// Map a unified preset back to the normal slot (`None` for stage presets).
    pub const fn from_bg(preset: BgPreset) -> Option<Self> {
        match preset {
            BgPreset::Yun => Some(Self::Yun),
            BgPreset::Shan => Some(Self::Shan),
            BgPreset::Xing => Some(Self::Xing),
            BgPreset::None => Some(Self::None),
            BgPreset::Spot | BgPreset::Aurora | BgPreset::Star => Option::None,
        }
    }

    /// Default normal dim step (35%).
    pub const fn default_dim(self) -> u8 {
        DEFAULT_DIM_NORMAL
    }

    /// Allowed dim steps for the normal slot (25 / 35 / 45).
    pub const fn dim_steps(self) -> &'static [u8] {
        &NORMAL_DIM_STEPS
    }
}

impl Default for NormalPreset {
    fn default() -> Self {
        Self::Yun
    }
}

impl fmt::Display for NormalPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<NormalPreset> for BgPreset {
    fn from(preset: NormalPreset) -> Self {
        preset.to_bg()
    }
}

/// Stage-slot presets (config key `background_stage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StagePreset {
    /// 追光 — 12 curtain folds, top spotlight cone, floor pool, floating dust.
    Spot,
    /// 极光 — deep blue night, 4 blurred aurora ribbons, stars, horizon ridge.
    Aurora,
    /// 星海 — deep blue night, nebula blobs, milky-way band, ~190 stars, 6 crosses.
    Star,
    /// 无 — no background image; stage falls back to plain `bg.base`.
    None,
}

impl StagePreset {
    /// Allowed values in config order (spot / aurora / star / none).
    pub const ALL: [Self; 4] = [Self::Spot, Self::Aurora, Self::Star, Self::None];
    /// Selectable image presets (None excluded).
    pub const NON_NONE: [Self; 3] = [Self::Spot, Self::Aurora, Self::Star];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spot => "spot",
            Self::Aurora => "aurora",
            Self::Star => "star",
            Self::None => "none",
        }
    }

    pub const fn id(self) -> &'static str {
        self.as_str()
    }

    /// Parse a config value (trimmed, ASCII case-insensitive). Only stage-slot
    /// ids are accepted; normal ids return `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "spot" => Some(Self::Spot),
            "aurora" => Some(Self::Aurora),
            "star" => Some(Self::Star),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    pub const fn name_zh(self) -> &'static str {
        match self {
            Self::Spot => "追光",
            Self::Aurora => "极光",
            Self::Star => "星海",
            Self::None => "无",
        }
    }

    pub const fn name_en(self) -> &'static str {
        match self {
            Self::Spot => "Spotlight",
            Self::Aurora => "Aurora",
            Self::Star => "Sea of Stars",
            Self::None => "None",
        }
    }

    pub const fn to_bg(self) -> BgPreset {
        match self {
            Self::Spot => BgPreset::Spot,
            Self::Aurora => BgPreset::Aurora,
            Self::Star => BgPreset::Star,
            Self::None => BgPreset::None,
        }
    }

    /// Map a unified preset back to the stage slot (`None` for normal presets).
    pub const fn from_bg(preset: BgPreset) -> Option<Self> {
        match preset {
            BgPreset::Spot => Some(Self::Spot),
            BgPreset::Aurora => Some(Self::Aurora),
            BgPreset::Star => Some(Self::Star),
            BgPreset::None => Some(Self::None),
            BgPreset::Yun | BgPreset::Shan | BgPreset::Xing => Option::None,
        }
    }

    /// Default stage dim step (50%).
    pub const fn default_dim(self) -> u8 {
        DEFAULT_DIM_STAGE
    }

    /// Allowed dim steps for the stage slot (35 / 50 / 62).
    pub const fn dim_steps(self) -> &'static [u8] {
        &STAGE_DIM_STEPS
    }
}

impl Default for StagePreset {
    fn default() -> Self {
        Self::Spot
    }
}

impl fmt::Display for StagePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<StagePreset> for BgPreset {
    fn from(preset: StagePreset) -> Self {
        preset.to_bg()
    }
}

/// Unified preset id across both slots. `BgPreset::None` is shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BgPreset {
    Yun,
    Shan,
    Xing,
    Spot,
    Aurora,
    Star,
    None,
}

/// Static description of one preset; handy for settings chips and labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresetSpec {
    pub preset: BgPreset,
    /// Stable config id: yun / shan / xing / spot / aurora / star / none.
    pub id: &'static str,
    /// Slot this preset belongs to (`None` for the shared "none").
    pub slot: Option<PresetSlot>,
    pub name_zh: &'static str,
    pub name_en: &'static str,
    /// Default dim step for this preset's slot (0 for none).
    pub default_dim: u8,
    /// Allowed dim steps for this preset's slot (empty for none).
    pub dim_steps: &'static [u8],
}

impl PresetSpec {
    pub fn is_none(&self) -> bool {
        self.preset.is_none()
    }

    /// Display label: Chinese when `zh` is true, English otherwise.
    pub fn name(&self, zh: bool) -> &'static str {
        if zh {
            self.name_zh
        } else {
            self.name_en
        }
    }
}

impl BgPreset {
    /// Left-to-right slash order: normal presets, stage presets, then `none`.
    pub const ALL: [Self; 7] = [
        Self::Yun,
        Self::Shan,
        Self::Xing,
        Self::Spot,
        Self::Aurora,
        Self::Star,
        Self::None,
    ];
    /// Normal slot choices in UI order (yun / shan / xing / none).
    pub const NORMAL: [Self; 4] = [Self::Yun, Self::Shan, Self::Xing, Self::None];
    /// Stage slot choices in UI order (spot / aurora / star / none).
    pub const STAGE: [Self; 4] = [Self::Spot, Self::Aurora, Self::Star, Self::None];
    /// The six drawable presets (no `none`).
    pub const NON_NONE: [Self; 6] = [
        Self::Yun,
        Self::Shan,
        Self::Xing,
        Self::Spot,
        Self::Aurora,
        Self::Star,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yun => "yun",
            Self::Shan => "shan",
            Self::Xing => "xing",
            Self::Spot => "spot",
            Self::Aurora => "aurora",
            Self::Star => "star",
            Self::None => "none",
        }
    }

    pub const fn id(self) -> &'static str {
        self.as_str()
    }

    /// Parse any preset id (yun/shan/xing/spot/aurora/star/none), trimmed and
    /// ASCII case-insensitive.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "yun" => Some(Self::Yun),
            "shan" => Some(Self::Shan),
            "xing" => Some(Self::Xing),
            "spot" => Some(Self::Spot),
            "aurora" => Some(Self::Aurora),
            "star" => Some(Self::Star),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    /// Parse a config string for a concrete slot; ids from the other slot are
    /// rejected (so `background_stage = "yun"` fails validation).
    pub fn parse_for_slot(slot: PresetSlot, text: &str) -> Option<Self> {
        match slot {
            PresetSlot::Normal => NormalPreset::parse(text).map(NormalPreset::to_bg),
            PresetSlot::Stage => StagePreset::parse(text).map(StagePreset::to_bg),
        }
    }

    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    /// Slot of a drawable preset; the shared `none` has no slot.
    pub const fn slot(self) -> Option<PresetSlot> {
        match self {
            Self::Yun | Self::Shan | Self::Xing => Some(PresetSlot::Normal),
            Self::Spot | Self::Aurora | Self::Star => Some(PresetSlot::Stage),
            Self::None => Option::None,
        }
    }

    pub const fn name_zh(self) -> &'static str {
        match self {
            Self::Yun => "云纹",
            Self::Shan => "远山",
            Self::Xing => "星图",
            Self::Spot => "追光",
            Self::Aurora => "极光",
            Self::Star => "星海",
            Self::None => "无",
        }
    }

    pub const fn name_en(self) -> &'static str {
        match self {
            Self::Yun => "Clouds",
            Self::Shan => "Far Hills",
            Self::Xing => "Star Map",
            Self::Spot => "Spotlight",
            Self::Aurora => "Aurora",
            Self::Star => "Sea of Stars",
            Self::None => "None",
        }
    }

    /// Display label: Chinese when `zh` is true, English otherwise.
    pub fn display_name(self, zh: bool) -> &'static str {
        if zh {
            self.name_zh()
        } else {
            self.name_en()
        }
    }

    /// Static descriptor for UI chips / config validation.
    pub fn spec(self) -> PresetSpec {
        let (slot, default_dim, dim_steps) = match self {
            Self::Yun | Self::Shan | Self::Xing => {
                (Some(PresetSlot::Normal), DEFAULT_DIM_NORMAL, &NORMAL_DIM_STEPS[..])
            }
            Self::Spot | Self::Aurora | Self::Star => {
                (Some(PresetSlot::Stage), DEFAULT_DIM_STAGE, &STAGE_DIM_STEPS[..])
            }
            Self::None => (None, 0, &[][..]),
        };
        PresetSpec {
            preset: self,
            id: self.as_str(),
            slot,
            name_zh: self.name_zh(),
            name_en: self.name_en(),
            default_dim,
            dim_steps,
        }
    }

    /// All seven descriptors in [`BgPreset::ALL`] order.
    pub fn all_specs() -> [PresetSpec; 7] {
        [
            Self::Yun.spec(),
            Self::Shan.spec(),
            Self::Xing.spec(),
            Self::Spot.spec(),
            Self::Aurora.spec(),
            Self::Star.spec(),
            Self::None.spec(),
        ]
    }

    /// Four descriptors for one slot in config / UI order.
    pub fn specs_for_slot(slot: PresetSlot) -> [PresetSpec; 4] {
        match slot {
            PresetSlot::Normal => [
                Self::Yun.spec(),
                Self::Shan.spec(),
                Self::Xing.spec(),
                Self::None.spec(),
            ],
            PresetSlot::Stage => [
                Self::Spot.spec(),
                Self::Aurora.spec(),
                Self::Star.spec(),
                Self::None.spec(),
            ],
        }
    }

    /// `"yun | shan | xing | spot | aurora | star | none"` for error messages.
    pub fn ids() -> String {
        Self::ALL
            .iter()
            .map(|preset| preset.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// `"yun | shan | xing | spot | aurora | star"` (without `none`).
    pub fn non_none_ids() -> String {
        Self::NON_NONE
            .iter()
            .map(|preset| preset.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// Slot-specific default dim step; `0` for `none`.
    pub fn default_dim(self) -> u8 {
        self.spec().default_dim
    }

    /// Slot-specific dim steps; empty for `none`.
    pub fn dim_steps(self) -> &'static [u8] {
        self.spec().dim_steps
    }

    /// Normal-slot view (`None` if this is a stage preset).
    pub const fn normal(self) -> Option<NormalPreset> {
        NormalPreset::from_bg(self)
    }

    /// Stage-slot view (`None` if this is a normal preset).
    pub const fn stage(self) -> Option<StagePreset> {
        StagePreset::from_bg(self)
    }
}

impl fmt::Display for BgPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Dim steps for the normal slot (percent).
pub const NORMAL_DIM_STEPS: [u8; 3] = [25, 35, 45];
/// Dim steps for the stage slot (percent).
pub const STAGE_DIM_STEPS: [u8; 3] = [35, 50, 62];
/// Default dim for the normal slot.
pub const DEFAULT_DIM_NORMAL: u8 = 35;
/// Default dim for the stage slot.
pub const DEFAULT_DIM_STAGE: u8 = 50;
/// Default normal preset.
pub const DEFAULT_NORMAL_PRESET: NormalPreset = NormalPreset::Yun;
/// Default stage preset.
pub const DEFAULT_STAGE_PRESET: StagePreset = StagePreset::Spot;

/// Allowed dim steps for a slot.
pub const fn dim_steps_for_slot(slot: PresetSlot) -> &'static [u8] {
    match slot {
        PresetSlot::Normal => &NORMAL_DIM_STEPS,
        PresetSlot::Stage => &STAGE_DIM_STEPS,
    }
}

/// Default dim for a slot.
pub const fn default_dim_for_slot(slot: PresetSlot) -> u8 {
    match slot {
        PresetSlot::Normal => DEFAULT_DIM_NORMAL,
        PresetSlot::Stage => DEFAULT_DIM_STAGE,
    }
}

/// Snap an arbitrary dim percentage to the nearest allowed step of the slot.
pub fn nearest_dim(slot: PresetSlot, dim_pct: u8) -> u8 {
    let steps = dim_steps_for_slot(slot);
    let mut best = steps[0];
    let mut best_distance = u16::MAX;
    for &step in steps {
        let distance = (step as u16).abs_diff(dim_pct as u16);
        if distance < best_distance {
            best_distance = distance;
            best = step;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Cache constants
// ---------------------------------------------------------------------------

/// Bump when cached preset rendering changes in a way that invalidates files.
pub const PRESET_CACHE_VERSION: u32 = 1;
/// Maximum number of `bgpreset-*.png` files kept in the cache directory.
pub const MAX_PRESET_CACHE_FILES: usize = 48;
/// Maximum number of token-fingerprint variants kept for one
/// preset/dim/size/theme-name combination.
pub const MAX_PRESET_VARIANTS_PER_KEY: usize = 6;
/// Largest width/height accepted (guards absurd canvases; UI uses <= 1600x1000).
pub const MAX_PRESET_SIDE: u32 = 4096;
/// Cache file prefix; distinct from the imported-image `bg-` prefix so
/// `background::prune_cache` never touches preset files and vice versa.
pub const PRESET_CACHE_PREFIX: &str = "bgpreset-";

// ---------------------------------------------------------------------------
// Colour helpers, palette
// ---------------------------------------------------------------------------

type Rgb = [f32; 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Paper,
    Dark,
    Amber,
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    flavor: Flavor,
    base: Rgb,
    scrim: Rgb,
    accent: Rgb,
    accent2: Rgb,
    accent3: Rgb,
    low: Rgb,
    high: Rgb,
    muted: Rgb,
    dim_target: Rgb,
}

#[inline]
fn hex_rgb(hex: u32) -> Rgb {
    [
        ((hex >> 16) & 0xff) as f32,
        ((hex >> 8) & 0xff) as f32,
        (hex & 0xff) as f32,
    ]
}

#[inline]
fn to_rgb(value: [u8; 3]) -> Rgb {
    [value[0] as f32, value[1] as f32, value[2] as f32]
}

#[inline]
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn token_or(theme: &ThemeTokens, id: TokenId, fallback_hex: u32) -> Rgb {
    theme
        .hex(id)
        .map(to_rgb)
        .unwrap_or_else(|| hex_rgb(fallback_hex))
}

fn build_palette(theme: &ThemeTokens, theme_name: &str) -> Palette {
    let given = theme_name.trim();
    let name = if given.is_empty() {
        theme.name().trim()
    } else {
        given
    };
    let lower = name.to_ascii_lowercase();
    let base_raw = theme
        .hex(TokenId::BgBase)
        .or_else(|| theme.hex(TokenId::BgScrim));
    let flavor = if lower == "amber" || theme.name().eq_ignore_ascii_case("amber") {
        Flavor::Amber
    } else if lower == "paper"
        || theme.name().eq_ignore_ascii_case("paper")
        || theme.base().as_str() == "light"
    {
        Flavor::Paper
    } else {
        Flavor::Dark
    };
    match flavor {
        Flavor::Paper => Palette {
            flavor,
            base: base_raw.map(to_rgb).unwrap_or_else(|| hex_rgb(0xFBF1C7)),
            scrim: token_or(theme, TokenId::BgScrim, 0xEBDBB2),
            accent: token_or(theme, TokenId::AccentPrimary, 0xA53500),
            accent2: token_or(theme, TokenId::AccentSecondary, 0x076678),
            accent3: token_or(theme, TokenId::AccentTertiary, 0x8F3F71),
            low: token_or(theme, TokenId::SpectrumLow, 0x7A9A6A),
            high: token_or(theme, TokenId::SpectrumHigh, 0xA53500),
            muted: token_or(theme, TokenId::TextMuted, 0x51483F),
            // Warm dark ink roof for dim blending so paper dims visibly.
            dim_target: hex_rgb(0x30281C),
        },
        Flavor::Dark => Palette {
            flavor,
            base: base_raw.map(to_rgb).unwrap_or_else(|| hex_rgb(0x1A1B26)),
            scrim: token_or(theme, TokenId::BgScrim, 0x16161E),
            accent: token_or(theme, TokenId::AccentPrimary, 0x7AA2F7),
            accent2: token_or(theme, TokenId::AccentSecondary, 0x7DCFFF),
            accent3: token_or(theme, TokenId::AccentTertiary, 0xBB9AF7),
            low: token_or(theme, TokenId::SpectrumLow, 0x3D59A1),
            high: token_or(theme, TokenId::SpectrumHigh, 0xBB9AF7),
            muted: token_or(theme, TokenId::TextMuted, 0x9AA5CE),
            dim_target: hex_rgb(0x04050A),
        },
        Flavor::Amber => {
            let base = base_raw.map(to_rgb).unwrap_or_else(|| hex_rgb(0x100D08));
            let a1 = token_or(theme, TokenId::AccentPrimary, 0xFFB454);
            let a3 = token_or(theme, TokenId::AccentTertiary, 0xFFD28A);
            Palette {
                flavor,
                base,
                scrim: token_or(theme, TokenId::BgScrim, 0x0A0805),
                accent: a1,
                // Everything stays on the amber hue: no cyan/violet accents.
                accent2: mix(a1, a3, 0.55),
                accent3: a3,
                low: mix(base, a1, 0.35),
                high: a3,
                muted: token_or(theme, TokenId::TextMuted, 0xB39364),
                dim_target: hex_rgb(0x070503),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic RNG (xorshift64*)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform float in `[0, 1)`.
    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }
}

// ---------------------------------------------------------------------------
// Drawing canvas (reference space 1500 x 1000, mapped to the pixel canvas)
// ---------------------------------------------------------------------------

const REF_W: f32 = 1500.0;
const REF_H: f32 = 1000.0;

fn eval_alpha_stops(stops: &[(f32, f32)], t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for pair in stops.windows(2) {
        let (t0, v0) = pair[0];
        let (t1, v1) = pair[1];
        if t <= t1 {
            let k = if (t1 - t0).abs() < 1e-6 {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            return v0 + (v1 - v0) * k;
        }
    }
    stops[stops.len() - 1].1
}

fn eval_color_stops(stops: &[(f32, Rgb)], t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for pair in stops.windows(2) {
        let (t0, v0) = pair[0];
        let (t1, v1) = pair[1];
        if t <= t1 {
            let k = if (t1 - t0).abs() < 1e-6 {
                0.0
            } else {
                (t - t0) / (t1 - t0)
            };
            return mix(v0, v1, k);
        }
    }
    stops[stops.len() - 1].1
}

fn cubic_value(t: f32, p0: f32, p1: f32, p2: f32, p3: f32) -> f32 {
    let mt = 1.0 - t;
    mt * mt * mt * p0 + 3.0 * mt * mt * t * p1 + 3.0 * mt * t * t * p2 + t * t * t * p3
}

fn cubic_point(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    (
        cubic_value(t, p0.0, p1.0, p2.0, p3.0),
        cubic_value(t, p0.1, p1.1, p2.1, p3.1),
    )
}

type CubicSeg = ((f32, f32), (f32, f32), (f32, f32), (f32, f32));

fn chained_cubic_points(curves: &[CubicSeg], steps: usize) -> Vec<(f32, f32)> {
    let steps = steps.max(1);
    let mut out = Vec::with_capacity(curves.len() * (steps + 1));
    for (index, &(p0, p1, p2, p3)) in curves.iter().enumerate() {
        let start = if index == 0 { 0 } else { 1 };
        for i in start..=steps {
            out.push(cubic_point(p0, p1, p2, p3, i as f32 / steps as f32));
        }
    }
    out
}

fn solve_cubic_x(x_target: f32, x0: f32, x1: f32, x2: f32, x3: f32) -> f32 {
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    for _ in 0..16 {
        let mid = 0.5 * (lo + hi);
        if cubic_value(mid, x0, x1, x2, x3) < x_target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<Rgb>,
}

impl Canvas {
    fn new(w: usize, h: usize, bg: Rgb) -> Self {
        Self {
            w,
            h,
            px: vec![bg; w * h],
        }
    }

    #[inline]
    fn sx(&self, x_ref: f32) -> f32 {
        x_ref * self.w as f32 / REF_W
    }

    #[inline]
    fn sy(&self, y_ref: f32) -> f32 {
        y_ref * self.h as f32 / REF_H
    }

    #[inline]
    fn px_scale(&self) -> f32 {
        0.5 * (self.w as f32 / REF_W + self.h as f32 / REF_H)
    }

    #[inline]
    fn blend(&mut self, x: usize, y: usize, color: Rgb, alpha: f32) {
        if alpha <= 0.0 {
            return;
        }
        let a = alpha.min(1.0);
        let p = &mut self.px[y * self.w + x];
        p[0] += (color[0] - p[0]) * a;
        p[1] += (color[1] - p[1]) * a;
        p[2] += (color[2] - p[2]) * a;
    }

    fn fill_vertical(&mut self, stops: &[(f32, Rgb)]) {
        let w = self.w;
        let h = self.h;
        for y in 0..h {
            let t = if h > 1 { y as f32 / (h - 1) as f32 } else { 0.0 };
            let color = eval_color_stops(stops, t);
            let row = &mut self.px[y * w..y * w + w];
            for p in row.iter_mut() {
                *p = color;
            }
        }
    }

    /// SVG-style `linearGradient` from (0,0) to (x2,y2) in unit coordinates.
    fn fill_diagonal(&mut self, stops: &[(f32, Rgb)], x2: f32, y2: f32) {
        let denom = (x2 * x2 + y2 * y2).max(1e-6);
        let w = self.w;
        let h = self.h;
        for y in 0..h {
            let v = (y as f32 + 0.5) / h as f32;
            let row = &mut self.px[y * w..y * w + w];
            for (x, slot) in row.iter_mut().enumerate() {
                let u = (x as f32 + 0.5) / w as f32;
                let t = ((u * x2 + v * y2) / denom).clamp(0.0, 1.0);
                *slot = eval_color_stops(stops, t);
            }
        }
    }

    /// Radial-gradient ellipse: full `alpha` at the centre fading linearly to 0
    /// at the rim (`power` shapes the falloff; 1.0 = linear).
    fn soft_ellipse(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        color: Rgb,
        alpha: f32,
        power: f32,
    ) {
        if rx <= 0.0 || ry <= 0.0 || alpha <= 0.0 {
            return;
        }
        let scx = self.sx(cx);
        let scy = self.sy(cy);
        let srx = self.sx(rx).max(0.01);
        let sry = self.sy(ry).max(0.01);
        let x0 = ((scx - srx - 1.0).floor() as isize).clamp(0, self.w as isize) as usize;
        let x1 = ((scx + srx + 1.0).ceil() as isize).clamp(0, self.w as isize) as usize;
        let y0 = ((scy - sry - 1.0).floor() as isize).clamp(0, self.h as isize) as usize;
        let y1 = ((scy + sry + 1.0).ceil() as isize).clamp(0, self.h as isize) as usize;
        let linear = (power - 1.0).abs() < 1e-4;
        for y in y0..y1 {
            let dy = ((y as f32 + 0.5) - scy) / sry;
            for x in x0..x1 {
                let dx = ((x as f32 + 0.5) - scx) / srx;
                let d2 = dx * dx + dy * dy;
                if d2 >= 1.0 {
                    continue;
                }
                let f = 1.0 - d2.sqrt();
                let a = if linear { f } else { f.powf(power) };
                self.blend(x, y, color, alpha * a);
            }
        }
    }

    /// Anti-aliased filled ellipse (hard edge).
    fn ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, color: Rgb, alpha: f32) {
        if rx <= 0.0 || ry <= 0.0 || alpha <= 0.0 {
            return;
        }
        let scx = self.sx(cx);
        let scy = self.sy(cy);
        let srx = self.sx(rx).max(0.01);
        let sry = self.sy(ry).max(0.01);
        let rpx = (srx * sry).sqrt().max(0.05);
        let x0 = ((scx - srx - 1.0).floor() as isize).clamp(0, self.w as isize) as usize;
        let x1 = ((scx + srx + 1.0).ceil() as isize).clamp(0, self.w as isize) as usize;
        let y0 = ((scy - sry - 1.0).floor() as isize).clamp(0, self.h as isize) as usize;
        let y1 = ((scy + sry + 1.0).ceil() as isize).clamp(0, self.h as isize) as usize;
        for y in y0..y1 {
            let dy = ((y as f32 + 0.5) - scy) / sry;
            for x in x0..x1 {
                let dx = ((x as f32 + 0.5) - scx) / srx;
                let d = (dx * dx + dy * dy).sqrt();
                let cov = (0.5 - (d - 1.0) * rpx).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, color, alpha * cov);
                }
            }
        }
    }

    fn fill_box(
        &mut self,
        px0: f32,
        px1: f32,
        py0: f32,
        py1: f32,
        color: Rgb,
        alpha: f32,
    ) {
        if px1 <= px0 || py1 <= py0 || alpha <= 0.0 {
            return;
        }
        let x0 = ((px0.floor() as isize) - 1).clamp(0, self.w as isize) as usize;
        let x1 = ((px1.ceil() as isize) + 1).clamp(0, self.w as isize) as usize;
        let y0 = ((py0.floor() as isize) - 1).clamp(0, self.h as isize) as usize;
        let y1 = ((py1.ceil() as isize) + 1).clamp(0, self.h as isize) as usize;
        for yy in y0..y1 {
            let overlap_y = (((yy + 1) as f32).min(py1) - (yy as f32).max(py0)).clamp(0.0, 1.0);
            if overlap_y <= 0.0 {
                continue;
            }
            for xx in x0..x1 {
                let overlap_x =
                    (((xx + 1) as f32).min(px1) - (xx as f32).max(px0)).clamp(0.0, 1.0);
                if overlap_x > 0.0 {
                    self.blend(xx, yy, color, alpha * overlap_x * overlap_y);
                }
            }
        }
    }

    /// Rectangle in reference coordinates with pixel-accurate edges.
    fn rect(&mut self, x: f32, y: f32, width: f32, height: f32, color: Rgb, alpha: f32) {
        self.fill_box(
            self.sx(x),
            self.sx(x + width),
            self.sy(y),
            self.sy(y + height),
            color,
            alpha,
        );
    }

    /// Anti-aliased line segment with round caps; `width_ref` in reference units.
    fn stroke_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        width_ref: f32,
        color: Rgb,
        alpha: f32,
    ) {
        if alpha <= 0.0 {
            return;
        }
        let ax = self.sx(x0);
        let ay = self.sy(y0);
        let bx = self.sx(x1);
        let by = self.sy(y1);
        let radius = (width_ref * self.px_scale() * 0.5).max(0.5);
        let dx = bx - ax;
        let dy = by - ay;
        let len2 = dx * dx + dy * dy;
        let x0i = ((ax.min(bx) - radius - 1.0).floor() as isize).clamp(0, self.w as isize) as usize;
        let x1i = ((ax.max(bx) + radius + 1.0).ceil() as isize).clamp(0, self.w as isize) as usize;
        let y0i = ((ay.min(by) - radius - 1.0).floor() as isize).clamp(0, self.h as isize) as usize;
        let y1i = ((ay.max(by) + radius + 1.0).ceil() as isize).clamp(0, self.h as isize) as usize;
        for y in y0i..y1i {
            let py = y as f32 + 0.5;
            for x in x0i..x1i {
                let px = x as f32 + 0.5;
                let t = if len2 > 1e-9 {
                    (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let qx = ax + dx * t;
                let qy = ay + dy * t;
                let dist = ((px - qx) * (px - qx) + (py - qy) * (py - qy)).sqrt();
                let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, color, alpha * cov);
                }
            }
        }
    }

    /// Polyline drawn as one union of segment coverage: overlapping joints and
    /// round caps are blended once, so semi-transparent strokes never bead.
    fn stroke_polyline(&mut self, pts: &[(f32, f32)], width_ref: f32, color: Rgb, alpha: f32) {
        if pts.len() < 2 || alpha <= 0.0 {
            return;
        }
        let radius = (width_ref * self.px_scale() * 0.5).max(0.5);
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for &(x, y) in pts {
            let px = self.sx(x);
            let py = self.sy(y);
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        let x0 = ((min_x - radius - 1.0).floor() as isize).clamp(0, self.w as isize) as usize;
        let x1 = ((max_x + radius + 1.0).ceil() as isize).clamp(0, self.w as isize) as usize;
        let y0 = ((min_y - radius - 1.0).floor() as isize).clamp(0, self.h as isize) as usize;
        let y1 = ((max_y + radius + 1.0).ceil() as isize).clamp(0, self.h as isize) as usize;
        let bw = x1.saturating_sub(x0);
        let bh = y1.saturating_sub(y0);
        if bw == 0 || bh == 0 {
            return;
        }
        let mut cover = vec![0.0f32; bw * bh];
        for pair in pts.windows(2) {
            let ax = self.sx(pair[0].0);
            let ay = self.sy(pair[0].1);
            let bx = self.sx(pair[1].0);
            let by = self.sy(pair[1].1);
            let dx = bx - ax;
            let dy = by - ay;
            let len2 = dx * dx + dy * dy;
            let sx0 = ((ax.min(bx) - radius - 1.0).floor() as isize).clamp(x0 as isize, x1 as isize);
            let sx1 = ((ax.max(bx) + radius + 1.0).ceil() as isize).clamp(x0 as isize, x1 as isize);
            let sy0 = ((ay.min(by) - radius - 1.0).floor() as isize).clamp(y0 as isize, y1 as isize);
            let sy1 = ((ay.max(by) + radius + 1.0).ceil() as isize).clamp(y0 as isize, y1 as isize);
            for y in sy0 as usize..sy1 as usize {
                let py = y as f32 + 0.5;
                let row = (y - y0) * bw;
                for x in sx0 as usize..sx1 as usize {
                    let px = x as f32 + 0.5;
                    let t = if len2 > 1e-9 {
                        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let qx = ax + dx * t;
                    let qy = ay + dy * t;
                    let dist = ((px - qx) * (px - qx) + (py - qy) * (py - qy)).sqrt();
                    let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
                    let slot = &mut cover[row + (x - x0)];
                    if cov > *slot {
                        *slot = cov;
                    }
                }
            }
        }
        for (local_y, row) in cover.chunks_exact(bw).enumerate() {
            for (local_x, &cov) in row.iter().enumerate() {
                if cov > 0.0 {
                    self.blend(x0 + local_x, y0 + local_y, color, alpha * cov);
                }
            }
        }
    }

    /// Fill everything below a per-column ridge (`ys[x]` in reference y).
    fn fill_ridge(&mut self, ys: &[f32], color: Rgb, alpha: f32) {
        let w = self.w;
        let h = self.h;
        for x in 0..w {
            let y_ref = ys.get(x).copied().unwrap_or(REF_H);
            let yf = self.sy(y_ref);
            let start = (yf.floor() as isize).clamp(0, h as isize) as usize;
            for y in start..h {
                let cov = if y == start && yf > start as f32 {
                    ((start as f32 + 1.0) - yf).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if cov > 0.0 {
                    self.blend(x, y, color, alpha * cov);
                }
            }
        }
    }

    /// Apply the baked dim (monotone per channel: never lightens) and convert
    /// to opaque RGBA.
    fn into_rgba(self, dim_target: Rgb, t: f32) -> RgbaImage {
        let t = t.clamp(0.0, 1.0);
        let mut img = RgbaImage::new(self.w as u32, self.h as u32);
        for (index, p) in self.px.iter().enumerate() {
            let mut out = [0u8; 4];
            for (ch, target) in dim_target.iter().enumerate() {
                let base = p[ch].clamp(0.0, 255.0);
                let mixed = base + (target - base) * t;
                let value = base.min(mixed).clamp(0.0, 255.0);
                out[ch] = value.round() as u8;
            }
            out[3] = 255;
            let x = (index % self.w) as u32;
            let y = (index / self.w) as u32;
            img.put_pixel(x, y, image::Rgba(out));
        }
        img
    }
}

// ---------------------------------------------------------------------------
// Blurred light layer (aurora ribbons, milky-way band)
// ---------------------------------------------------------------------------

struct LightLayer {
    w: usize,
    h: usize,
    r: Vec<f32>,
    g: Vec<f32>,
    b: Vec<f32>,
    a: Vec<f32>,
}

impl LightLayer {
    fn new(w: usize, h: usize) -> Self {
        let n = w * h;
        Self {
            w,
            h,
            r: vec![0.0; n],
            g: vec![0.0; n],
            b: vec![0.0; n],
            a: vec![0.0; n],
        }
    }

    #[inline]
    fn add(&mut self, x: usize, y: usize, color: Rgb, weight: f32) {
        if weight <= 0.0 {
            return;
        }
        let i = y * self.w + x;
        self.r[i] += color[0] * weight;
        self.g[i] += color[1] * weight;
        self.b[i] += color[2] * weight;
        self.a[i] += weight;
    }

    /// Separable box blur applied `passes` times (O(w*h) per plane, small radius).
    fn blur(&mut self, radius: usize, passes: usize) {
        if radius == 0 || self.w == 0 || self.h == 0 {
            return;
        }
        let mut tmp = vec![0.0f32; self.w * self.h];
        for _ in 0..passes.max(1) {
            box_blur_plane(&mut self.r, &mut tmp, self.w, self.h, radius);
            box_blur_plane(&mut self.g, &mut tmp, self.w, self.h, radius);
            box_blur_plane(&mut self.b, &mut tmp, self.w, self.h, radius);
            box_blur_plane(&mut self.a, &mut tmp, self.w, self.h, radius);
        }
    }

    /// Composite premultiplied light over the canvas ("over" with premultiplied
    /// colour, coverage clamped to 1 where overlapping light summed above 1).
    fn composite(&self, canvas: &mut Canvas, gain: f32) {
        let w = canvas.w.min(self.w);
        let h = canvas.h.min(self.h);
        for y in 0..h {
            for x in 0..w {
                let i = y * self.w + x;
                let a = self.a[i] * gain;
                if a <= 0.0008 {
                    continue;
                }
                let cov = a.min(1.0);
                let inv = 1.0 / a;
                let color = [self.r[i] * inv, self.g[i] * inv, self.b[i] * inv];
                canvas.blend(x, y, color, cov);
            }
        }
    }
}

fn box_blur_plane(buf: &mut [f32], tmp: &mut [f32], w: usize, h: usize, radius: usize) {
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let win = (2 * radius + 1) as f32;
    let r = radius as isize;
    let w_i = w as isize;
    let h_i = h as isize;
    // Horizontal pass: buf -> tmp
    for y in 0..h {
        let base = y * w;
        let mut sum = 0.0f32;
        for k in -r..=r {
            let xi = k.clamp(0, w_i - 1) as usize;
            sum += buf[base + xi];
        }
        for x in 0..w {
            tmp[base + x] = sum / win;
            let add = (x as isize + r + 1).clamp(0, w_i - 1) as usize;
            let sub = (x as isize - r).clamp(0, w_i - 1) as usize;
            sum += buf[base + add] - buf[base + sub];
        }
    }
    // Vertical pass: tmp -> buf
    for x in 0..w {
        let mut sum = 0.0f32;
        for k in -r..=r {
            let yi = k.clamp(0, h_i - 1) as usize;
            sum += tmp[yi * w + x];
        }
        for y in 0..h {
            buf[y * w + x] = sum / win;
            let add = (y as isize + r + 1).clamp(0, h_i - 1) as usize;
            let sub = (y as isize - r).clamp(0, h_i - 1) as usize;
            sum += tmp[add * w + x] - tmp[sub * w + x];
        }
    }
}

// ---------------------------------------------------------------------------
// Preset 1: yun 云纹 (normal slot)
// ---------------------------------------------------------------------------

struct YunStyle {
    stops: [(f32, Rgb); 3],
    grid: Rgb,
    grid_a: f32,
    fiber: Rgb,
    fiber_a: f32,
    cloud1: Rgb,
    cloud2: Rgb,
    curl_alpha: [f32; 7],
    band1_a: f32,
    band2_a: f32,
}

/// (cx, cy, r, turn, ink slot 0/1, stroke width) for the seven ink curls.
const CURL_GEOMETRY: [(f32, f32, f32, f32, usize, f32); 7] = [
    (205.0, 215.0, 92.0, 1.5, 0, 9.0),
    (330.0, 250.0, 56.0, 1.3, 1, 7.0),
    (1270.0, 295.0, 98.0, 1.42, 0, 9.0),
    (1140.0, 345.0, 54.0, 1.25, 1, 7.0),
    (755.0, 865.0, 88.0, 1.45, 0, 8.0),
    (1385.0, 825.0, 66.0, 1.3, 1, 7.0),
    (515.0, 770.0, 52.0, 1.3, 1, 6.0),
];

fn yun_style(pal: &Palette) -> YunStyle {
    match pal.flavor {
        Flavor::Paper => YunStyle {
            stops: [
                (0.0, hex_rgb(0xFCF4DB)),
                (0.55, hex_rgb(0xF9EED2)),
                (1.0, hex_rgb(0xF3E4BE)),
            ],
            grid: hex_rgb(0xD9C8A2),
            grid_a: 0.50,
            fiber: hex_rgb(0xE3D1A9),
            fiber_a: 0.60,
            cloud1: mix(hex_rgb(0xB7A27C), pal.muted, 0.15),
            cloud2: mix(hex_rgb(0xC7B590), pal.muted, 0.10),
            curl_alpha: [0.36, 0.32, 0.32, 0.30, 0.28, 0.26, 0.24],
            band1_a: 0.32,
            band2_a: 0.28,
        },
        Flavor::Dark => YunStyle {
            stops: [
                (0.0, mix(pal.base, pal.accent2, 0.12)),
                (0.55, mix(pal.base, pal.accent2, 0.06)),
                (1.0, mix(pal.base, pal.accent3, 0.10)),
            ],
            grid: mix(pal.accent2, pal.base, 0.76),
            grid_a: 0.42,
            fiber: pal.accent2,
            fiber_a: 0.20,
            cloud1: pal.accent,
            cloud2: pal.accent2,
            curl_alpha: [0.20, 0.18, 0.18, 0.16, 0.14, 0.13, 0.12],
            band1_a: 0.20,
            band2_a: 0.16,
        },
        Flavor::Amber => YunStyle {
            stops: [
                (0.0, mix(pal.base, pal.accent, 0.10)),
                (0.55, mix(pal.base, pal.accent, 0.05)),
                (1.0, mix(pal.base, pal.accent2, 0.08)),
            ],
            grid: mix(pal.accent, pal.base, 0.74),
            grid_a: 0.40,
            fiber: pal.accent,
            fiber_a: 0.16,
            cloud1: pal.accent,
            cloud2: pal.accent3,
            curl_alpha: [0.18, 0.15, 0.16, 0.14, 0.12, 0.11, 0.10],
            band1_a: 0.16,
            band2_a: 0.12,
        },
    }
}

fn draw_yun(c: &mut Canvas, pal: &Palette) {
    let style = yun_style(pal);
    c.fill_vertical(&style.stops);

    // 125-unit fine grid.
    let mut gx = 0.0f32;
    while gx <= REF_W + 0.5 {
        c.rect(gx - 0.75, 0.0, 1.5, REF_H, style.grid, style.grid_a);
        gx += 125.0;
    }
    let mut gy = 0.0f32;
    while gy <= REF_H + 0.5 {
        c.rect(0.0, gy - 0.75, REF_W, 1.5, style.grid, style.grid_a);
        gy += 125.0;
    }

    // Xuan-paper fibres (80 seeded strokes).
    let mut rng = Rng::new(1401);
    for _ in 0..80 {
        let x = rng.next_f32() * REF_W;
        let y = rng.next_f32() * REF_H;
        let len = 40.0 + rng.next_f32() * 170.0;
        let dy = (rng.next_f32() - 0.5) * 12.0;
        let alpha = style.fiber_a * (0.65 + 0.35 * rng.next_f32());
        c.stroke_segment(x, y, x + len, y + dy, 1.6, style.fiber, alpha);
    }

    // Pale-ink cloud curls.
    for (index, &(cx, cy, r, turn, ink, width)) in CURL_GEOMETRY.iter().enumerate() {
        let color = if ink == 0 {
            style.cloud1
        } else {
            style.cloud2
        };
        draw_cloud_curl(c, cx, cy, r, turn, width, color, style.curl_alpha[index]);
    }

    // Two large cloud bands sweeping across the page.
    let band1 = chained_cubic_points(
        &[
            ((-40.0, 470.0), (180.0, 390.0), (360.0, 520.0), (560.0, 452.0)),
            ((560.0, 452.0), (760.0, 386.0), (900.0, 500.0), (1120.0, 432.0)),
            ((1120.0, 432.0), (1300.0, 378.0), (1440.0, 432.0), (1540.0, 404.0)),
        ],
        18,
    );
    c.stroke_polyline(&band1, 2.4, style.cloud1, style.band1_a);
    let band2 = chained_cubic_points(
        &[
            ((-40.0, 566.0), (220.0, 486.0), (420.0, 602.0), (660.0, 534.0)),
            ((660.0, 534.0), (880.0, 470.0), (1040.0, 582.0), (1280.0, 524.0)),
            ((1280.0, 524.0), (1380.0, 498.0), (1460.0, 508.0), (1540.0, 494.0)),
        ],
        18,
    );
    c.stroke_polyline(&band2, 1.8, style.cloud2, style.band2_a);
}

fn draw_cloud_curl(
    c: &mut Canvas,
    cx: f32,
    cy: f32,
    r: f32,
    turn: f32,
    width_ref: f32,
    color: Rgb,
    alpha: f32,
) {
    let segments = 30;
    let mut pts = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let f = i as f32 / segments as f32;
        let angle = f * turn * std::f32::consts::TAU;
        let radius = r * (1.0 - f * 0.84);
        pts.push((
            cx + angle.cos() * radius * 1.55,
            cy + angle.sin() * radius,
        ));
    }
    c.stroke_polyline(&pts, width_ref, color, alpha);
}

// ---------------------------------------------------------------------------
// Preset 2: shan 远山 (normal slot)
// ---------------------------------------------------------------------------

struct ShanStyle {
    stops: [(f32, Rgb); 3],
    sun_center: (f32, f32),
    sun_halo: Rgb,
    sun_halo_r: f32,
    sun_halo_a: f32,
    sun_disc: Rgb,
    sun_disc_r: f32,
    sun_disc_a: f32,
    hill_y0: [f32; 5],
    hills: [Rgb; 5],
    mist_rect: (f32, f32, f32, f32),
    mist: Rgb,
    mist_a: f32,
    bird: Rgb,
    bird_a: f32,
}

fn shan_style(pal: &Palette) -> ShanStyle {
    match pal.flavor {
        Flavor::Paper => ShanStyle {
            stops: [
                (0.0, hex_rgb(0xFAECD4)),
                (0.5, hex_rgb(0xF5D9B4)),
                (1.0, hex_rgb(0xEDC8A2)),
            ],
            sun_center: (1090.0, 290.0),
            sun_halo: hex_rgb(0xFBE5C2),
            sun_halo_r: 150.0,
            sun_halo_a: 0.45,
            sun_disc: hex_rgb(0xFBE7C8),
            sun_disc_r: 98.0,
            sun_disc_a: 0.95,
            hill_y0: [540.0, 620.0, 700.0, 790.0, 880.0],
            hills: [
                hex_rgb(0xECCBA6),
                hex_rgb(0xE1BB96),
                hex_rgb(0xD4AB88),
                hex_rgb(0xC79C7C),
                hex_rgb(0xB98F72),
            ],
            mist_rect: (0.0, 700.0, REF_W, 110.0),
            mist: hex_rgb(0xFBF1C7),
            mist_a: 0.22,
            bird: mix(hex_rgb(0x8A6A4A), pal.muted, 0.20),
            bird_a: 0.50,
        },
        Flavor::Dark => ShanStyle {
            stops: [
                (0.0, mix(pal.base, hex_rgb(0x241B3A), 0.62)),
                (0.52, mix(pal.base, pal.high, 0.22)),
                (1.0, mix(pal.base, pal.low, 0.42)),
            ],
            sun_center: (1090.0, 300.0),
            sun_halo: mix(pal.high, hex_rgb(0xFFFFFF), 0.20),
            sun_halo_r: 150.0,
            sun_halo_a: 0.16,
            sun_disc: mix(pal.high, hex_rgb(0xFFFFFF), 0.35),
            sun_disc_r: 92.0,
            sun_disc_a: 0.82,
            hill_y0: [560.0, 640.0, 720.0, 800.0, 880.0],
            hills: [
                mix(pal.base, pal.scrim, 0.35),
                mix(pal.base, pal.scrim, 0.55),
                mix(pal.base, pal.scrim, 0.75),
                pal.scrim,
                mix(pal.scrim, hex_rgb(0x000000), 0.35),
            ],
            mist_rect: (0.0, 700.0, REF_W, 100.0),
            mist: mix(pal.high, pal.base, 0.70),
            mist_a: 0.10,
            bird: mix(pal.high, hex_rgb(0xFFFFFF), 0.65),
            bird_a: 0.42,
        },
        Flavor::Amber => ShanStyle {
            stops: [
                (0.0, mix(pal.base, pal.accent2, 0.16)),
                (0.52, mix(pal.base, pal.accent, 0.14)),
                (1.0, mix(pal.base, pal.accent2, 0.22)),
            ],
            sun_center: (1090.0, 300.0),
            sun_halo: mix(pal.accent3, pal.accent, 0.40),
            sun_halo_r: 150.0,
            sun_halo_a: 0.16,
            sun_disc: mix(pal.accent3, hex_rgb(0xFFFFFF), 0.35),
            sun_disc_r: 92.0,
            sun_disc_a: 0.82,
            hill_y0: [560.0, 640.0, 720.0, 800.0, 880.0],
            hills: [
                mix(pal.base, pal.accent, 0.20),
                mix(pal.base, pal.accent, 0.12),
                mix(pal.base, pal.scrim, 0.50),
                pal.scrim,
                mix(pal.scrim, hex_rgb(0x000000), 0.40),
            ],
            mist_rect: (0.0, 700.0, REF_W, 100.0),
            mist: mix(pal.accent3, pal.base, 0.70),
            mist_a: 0.08,
            bird: mix(pal.accent3, hex_rgb(0xFFFFFF), 0.20),
            bird_a: 0.42,
        },
    }
}

fn draw_shan(c: &mut Canvas, pal: &Palette) {
    let style = shan_style(pal);
    c.fill_vertical(&style.stops);

    // Pale sun with halo.
    c.ellipse(
        style.sun_center.0,
        style.sun_center.1,
        style.sun_halo_r,
        style.sun_halo_r,
        style.sun_halo,
        style.sun_halo_a,
    );
    c.ellipse(
        style.sun_center.0,
        style.sun_center.1,
        style.sun_disc_r,
        style.sun_disc_r,
        style.sun_disc,
        style.sun_disc_a,
    );

    // Five mountain layers back to front.
    let mut ys = vec![0.0f32; c.w];
    for layer in 0..5 {
        fill_hill_profile(c.w, &mut ys, style.hill_y0[layer], layer);
        c.fill_ridge(&ys, style.hills[layer], 1.0);
    }

    // Thin mist band across the waist of the hills.
    c.rect(
        style.mist_rect.0,
        style.mist_rect.1,
        style.mist_rect.2,
        style.mist_rect.3,
        style.mist,
        style.mist_a,
    );

    draw_birds(c, style.bird, style.bird_a);
}

fn fill_hill_profile(w: usize, ys: &mut [f32], y0: f32, layer: usize) {
    let i = layer as f32;
    for (x, slot) in ys.iter_mut().enumerate() {
        let u = (x as f32 + 0.5) / w as f32;
        *slot = (y0 - 30.0)
            + (u * (2.1 + i * 0.55) * PI + i * 1.7).sin() * (34.0 - i * 3.0)
            - (u * PI).sin() * (56.0 - i * 8.0);
    }
}

fn draw_birds(c: &mut Canvas, color: Rgb, alpha: f32) {
    for &(x, y) in &[(400.0f32, 244.0f32), (512.0, 206.0)] {
        let mut pts = Vec::with_capacity(17);
        // Two joined wing arcs: quadratic beziers sampled at 8 steps each.
        for i in 0..=8 {
            let t = i as f32 / 8.0;
            let mt = 1.0 - t;
            pts.push((
                mt * mt * x + 2.0 * mt * t * (x + 14.0) + t * t * (x + 28.0),
                mt * mt * y + 2.0 * mt * t * (y - 12.0) + t * t * y,
            ));
        }
        for i in 1..=8 {
            let t = i as f32 / 8.0;
            let mt = 1.0 - t;
            let x0 = x + 28.0;
            let x1 = x + 56.0;
            let cx = x + 42.0;
            pts.push((
                mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1,
                mt * mt * y + 2.0 * mt * t * (y - 12.0) + t * t * y,
            ));
        }
        c.stroke_polyline(&pts, 3.0, color, alpha);
    }
}

// ---------------------------------------------------------------------------
// Preset 3: xing 星图 (normal slot)
// ---------------------------------------------------------------------------

const CONSTELLATIONS: [&[(f32, f32)]; 5] = [
    &[
        (150.0, 150.0),
        (250.0, 205.0),
        (350.0, 160.0),
        (455.0, 255.0),
        (540.0, 200.0),
    ],
    &[
        (960.0, 120.0),
        (1070.0, 190.0),
        (1180.0, 140.0),
        (1270.0, 235.0),
        (1140.0, 290.0),
    ],
    &[(280.0, 620.0), (380.0, 705.0), (495.0, 665.0), (565.0, 780.0)],
    &[
        (1040.0, 610.0),
        (1145.0, 675.0),
        (1255.0, 635.0),
        (1330.0, 740.0),
        (1210.0, 815.0),
    ],
    &[
        (690.0, 400.0),
        (785.0, 470.0),
        (880.0, 420.0),
        (975.0, 495.0),
        (1060.0, 440.0),
    ],
];

struct XingStyle {
    top: Rgb,
    bottom: Rgb,
    nebula: Rgb,
    nebula_a: f32,
    line: Rgb,
    line_a: f32,
    star: Rgb,
    star_r_base: f32,
    star_r_gain: f32,
    star_a_base: f32,
    star_a_gain: f32,
}

fn xing_style(pal: &Palette) -> XingStyle {
    match pal.flavor {
        Flavor::Paper => XingStyle {
            top: hex_rgb(0xEEF1FA),
            bottom: hex_rgb(0xDCE3F3),
            nebula: hex_rgb(0xC5CEF0),
            nebula_a: 0.55,
            line: hex_rgb(0x6E7BA8),
            line_a: 0.50,
            star: hex_rgb(0x4C5A8C),
            star_r_base: 1.2,
            star_r_gain: 2.6,
            star_a_base: 0.28,
            star_a_gain: 0.40,
        },
        Flavor::Dark => XingStyle {
            top: hex_rgb(0x070B20),
            bottom: hex_rgb(0x121C40),
            nebula: pal.accent3,
            nebula_a: 0.42,
            line: pal.accent2,
            line_a: 0.42,
            star: hex_rgb(0xE4ECFF),
            star_r_base: 1.2,
            star_r_gain: 2.6,
            star_a_base: 0.35,
            star_a_gain: 0.55,
        },
        Flavor::Amber => XingStyle {
            top: mix(pal.base, hex_rgb(0x000000), 0.35),
            bottom: mix(pal.base, pal.accent, 0.12),
            nebula: pal.accent,
            nebula_a: 0.22,
            line: pal.accent,
            line_a: 0.45,
            star: pal.accent3,
            star_r_base: 1.2,
            star_r_gain: 2.6,
            star_a_base: 0.30,
            star_a_gain: 0.50,
        },
    }
}

fn draw_xing(c: &mut Canvas, pal: &Palette) {
    let style = xing_style(pal);
    c.fill_diagonal(&[(0.0, style.top), (1.0, style.bottom)], 0.3, 1.0);

    // Two soft nebula pools.
    c.soft_ellipse(330.0, 250.0, 430.0, 260.0, style.nebula, style.nebula_a, 1.0);
    c.soft_ellipse(
        1180.0,
        700.0,
        470.0,
        300.0,
        style.nebula,
        style.nebula_a,
        1.0,
    );

    // Five constellations: polylines + glowing nodes.
    for poly in CONSTELLATIONS {
        c.stroke_polyline(poly, 2.2, style.line, style.line_a);
        for &(x, y) in poly {
            c.ellipse(x, y, 12.0, 12.0, style.star, 0.14);
            c.ellipse(x, y, 5.2, 5.2, style.star, 0.90);
        }
    }

    // 150 seeded stars.
    let mut rng = Rng::new(77);
    for _ in 0..150 {
        let x = rng.next_f32() * REF_W;
        let y = rng.next_f32() * REF_H;
        let r = style.star_r_base + rng.next_f32() * style.star_r_gain;
        let a = style.star_a_base + rng.next_f32() * style.star_a_gain;
        c.ellipse(x, y, r, r, style.star, a);
    }
}

// ---------------------------------------------------------------------------
// Preset 4: spot 追光 (stage slot)
// ---------------------------------------------------------------------------

struct SpotStyle {
    stops: [(f32, Rgb); 3],
    curtain_odd: Rgb,
    curtain_even: Rgb,
    curtain_a: f32,
    beam_top: Rgb,
    beam_mid: Rgb,
    beam_alphas: [(f32, f32); 3],
    floor_outer: Rgb,
    floor_outer_a: f32,
    floor_inner: Rgb,
    floor_inner_a: f32,
    mote: Rgb,
    mote_a: f32,
}

fn spot_style(pal: &Palette) -> SpotStyle {
    match pal.flavor {
        Flavor::Paper => SpotStyle {
            stops: [
                (0.0, hex_rgb(0xEBD9BC)),
                (0.6, hex_rgb(0xE5CFAC)),
                (1.0, hex_rgb(0xDCC39C)),
            ],
            curtain_odd: hex_rgb(0xD6BF97),
            curtain_even: hex_rgb(0xE9D6B4),
            curtain_a: 0.55,
            beam_top: hex_rgb(0xFFFDF2),
            beam_mid: hex_rgb(0xFFF6E0),
            beam_alphas: [(0.0, 0.85), (0.6, 0.38), (1.0, 0.04)],
            floor_outer: hex_rgb(0xFFF8E4),
            floor_outer_a: 0.55,
            floor_inner: hex_rgb(0xFFFDF2),
            floor_inner_a: 0.60,
            mote: hex_rgb(0xFFF9EA),
            mote_a: 0.35,
        },
        Flavor::Dark => SpotStyle {
            stops: [
                (0.0, mix(pal.scrim, hex_rgb(0x000000), 0.25)),
                (0.55, mix(pal.base, hex_rgb(0x000000), 0.35)),
                (1.0, mix(pal.base, pal.accent, 0.10)),
            ],
            curtain_odd: mix(pal.scrim, pal.accent, 0.10),
            curtain_even: mix(pal.scrim, hex_rgb(0x000000), 0.30),
            curtain_a: 0.70,
            beam_top: mix(pal.accent, hex_rgb(0xFFFFFF), 0.60),
            beam_mid: mix(pal.accent, hex_rgb(0xFFFFFF), 0.30),
            beam_alphas: [(0.0, 0.34), (0.65, 0.13), (1.0, 0.015)],
            floor_outer: mix(pal.accent, pal.base, 0.70),
            floor_outer_a: 0.16,
            floor_inner: mix(pal.accent, hex_rgb(0xFFFFFF), 0.40),
            floor_inner_a: 0.14,
            mote: mix(pal.accent, hex_rgb(0xFFFFFF), 0.50),
            mote_a: 0.22,
        },
        Flavor::Amber => SpotStyle {
            stops: [
                (0.0, mix(pal.scrim, hex_rgb(0x000000), 0.30)),
                (0.55, mix(pal.base, hex_rgb(0x000000), 0.40)),
                (1.0, mix(pal.base, pal.accent, 0.12)),
            ],
            curtain_odd: mix(pal.scrim, pal.accent, 0.16),
            curtain_even: mix(pal.scrim, hex_rgb(0x000000), 0.35),
            curtain_a: 0.68,
            beam_top: mix(pal.accent, hex_rgb(0xFFFFFF), 0.55),
            beam_mid: mix(pal.accent, hex_rgb(0xFFFFFF), 0.30),
            beam_alphas: [(0.0, 0.34), (0.65, 0.13), (1.0, 0.015)],
            floor_outer: mix(pal.accent, pal.base, 0.65),
            floor_outer_a: 0.18,
            floor_inner: mix(pal.accent, hex_rgb(0xFFFFFF), 0.35),
            floor_inner_a: 0.16,
            mote: mix(pal.accent, hex_rgb(0xFFFFFF), 0.50),
            mote_a: 0.24,
        },
    }
}

fn draw_spot(c: &mut Canvas, pal: &Palette) {
    let style = spot_style(pal);
    c.fill_vertical(&style.stops);

    // 12 curved curtain folds.
    draw_curtains(c, style.curtain_odd, style.curtain_even, style.curtain_a);
    // Top spotlight cone widening to the stage floor.
    draw_beam(c, style.beam_top, style.beam_mid, &style.beam_alphas);
    // Floor light pools.
    c.ellipse(750.0, 900.0, 520.0, 92.0, style.floor_outer, style.floor_outer_a);
    c.ellipse(750.0, 900.0, 330.0, 56.0, style.floor_inner, style.floor_inner_a);

    // Floating dust motes inside the beam.
    let mut rng = Rng::new(33);
    for _ in 0..26 {
        let x = 400.0 + rng.next_f32() * 700.0;
        let y = 120.0 + rng.next_f32() * 700.0;
        let r = 2.0 + rng.next_f32() * 3.0;
        let a = style.mote_a + rng.next_f32() * 0.35;
        c.ellipse(x, y, r, r, style.mote, a);
    }
}

fn draw_curtains(c: &mut Canvas, odd: Rgb, even: Rgb, alpha: f32) {
    let w = c.w;
    let h = c.h;
    if w == 0 || h == 0 {
        return;
    }
    // Solve the fold's vertical cubic once per pixel row (shared by all folds;
    // their y control points are identical: 0, 300, 650, 1000).
    let mut row_t = vec![0.0f32; h];
    for (y, slot) in row_t.iter_mut().enumerate() {
        let target = ((y as f32 + 0.5) * REF_H / h as f32).clamp(0.0, 1000.0);
        let mut lo = 0.0f32;
        let mut hi = 1.0f32;
        for _ in 0..14 {
            let mid = 0.5 * (lo + hi);
            if cubic_value(mid, 0.0, 300.0, 650.0, 1000.0) < target {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        *slot = 0.5 * (lo + hi);
    }
    for i in 0..12 {
        let x = i as f32 * 128.0 - 20.0;
        let color = if i % 2 == 1 { odd } else { even };
        for y in 0..h {
            let t = row_t[y];
            // Right boundary cubic (top -> bottom).
            let right_ref = cubic_value(t, x + 74.0, x + 96.0, x + 40.0, x + 66.0);
            // Left boundary cubic parameterised bottom -> top, so s = 1 - t.
            let left_ref = cubic_value(1.0 - t, x - 14.0, x + 10.0, x - 26.0, x);
            let px_l = c.sx(left_ref);
            let px_r = c.sx(right_ref);
            let x0 = ((px_l.floor() as isize) - 1).clamp(0, w as isize) as usize;
            let x1 = ((px_r.ceil() as isize) + 1).clamp(0, w as isize) as usize;
            for xx in x0..x1 {
                let cov = (((xx + 1) as f32).min(px_r) - (xx as f32).max(px_l)).clamp(0.0, 1.0);
                if cov > 0.0 {
                    c.blend(xx, y, color, alpha * cov);
                }
            }
        }
    }
}

fn draw_beam(c: &mut Canvas, top_color: Rgb, mid_color: Rgb, alphas: &[(f32, f32)]) {
    let w = c.w;
    let h = c.h;
    if w == 0 || h == 0 {
        return;
    }
    // Polygon: (700,-40)-(800,-40) at the rig, widening to (210,1000)-(1290,1000).
    for y in 0..h {
        let y_ref = (y as f32 + 0.5) * REF_H / h as f32;
        let v = ((y_ref + 40.0) / 1040.0).clamp(0.0, 1.0);
        let left_ref = 700.0 + (210.0 - 700.0) * v;
        let right_ref = 800.0 + (1290.0 - 800.0) * v;
        let px_l = c.sx(left_ref);
        let px_r = c.sx(right_ref);
        let color = mix(top_color, mid_color, (v / 0.65).clamp(0.0, 1.0));
        let a = eval_alpha_stops(alphas, v);
        if a <= 0.0 {
            continue;
        }
        let x0 = ((px_l.floor() as isize) - 1).clamp(0, w as isize) as usize;
        let x1 = ((px_r.ceil() as isize) + 1).clamp(0, w as isize) as usize;
        for x in x0..x1 {
            let cov = (((x + 1) as f32).min(px_r) - (x as f32).max(px_l)).clamp(0.0, 1.0);
            if cov > 0.0 {
                c.blend(x, y, color, a * cov);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Preset 5: aurora 极光 (stage slot)
// ---------------------------------------------------------------------------

struct AuroraStyle {
    stops: [(f32, Rgb); 3],
    star: Rgb,
    star_count: usize,
    star_a_base: f32,
    star_a_gain: f32,
    star_r_max: f32,
    /// (colour A, colour B, strength, y0, thickness) for the four ribbons.
    ribbons: [(Rgb, Rgb, f32, f32, f32); 4],
    horizon: Rgb,
    horizon_a: f32,
}

fn aurora_style(pal: &Palette) -> AuroraStyle {
    match pal.flavor {
        Flavor::Paper => AuroraStyle {
            stops: [
                (0.0, hex_rgb(0xEEF5F2)),
                (0.55, hex_rgb(0xE0ECF2)),
                (1.0, hex_rgb(0xD6E4EE)),
            ],
            star: hex_rgb(0xFFFFFF),
            star_count: 60,
            star_a_base: 0.35,
            star_a_gain: 0.35,
            star_r_max: 2.5,
            ribbons: [
                (hex_rgb(0x8FDCC6), hex_rgb(0x8FC4E6), 0.62, 180.0, 120.0),
                (hex_rgb(0x9AD6D2), hex_rgb(0xA9B4EE), 0.55, 330.0, 106.0),
                (hex_rgb(0xA9B8F0), hex_rgb(0xCDBBF0), 0.50, 470.0, 92.0),
                (hex_rgb(0x8FD8C0), hex_rgb(0xA8C8EC), 0.36, 620.0, 78.0),
            ],
            horizon: hex_rgb(0xB9D8D2),
            horizon_a: 0.85,
        },
        Flavor::Dark => AuroraStyle {
            stops: [
                (0.0, hex_rgb(0x050A1A)),
                (0.55, hex_rgb(0x0A1330)),
                (1.0, hex_rgb(0x060D1E)),
            ],
            star: hex_rgb(0xE8F1FF),
            star_count: 80,
            star_a_base: 0.30,
            star_a_gain: 0.60,
            star_r_max: 2.9,
            ribbons: [
                (
                    mix(hex_rgb(0x2FE0B0), pal.accent2, 0.22),
                    mix(hex_rgb(0x2B8FE6), pal.accent3, 0.22),
                    0.50,
                    180.0,
                    120.0,
                ),
                (
                    mix(hex_rgb(0x38D6C8), pal.accent2, 0.22),
                    mix(hex_rgb(0x6E6BFF), pal.accent3, 0.22),
                    0.42,
                    330.0,
                    106.0,
                ),
                (
                    mix(hex_rgb(0x6E8CFF), pal.accent2, 0.25),
                    mix(hex_rgb(0xA78BFA), pal.accent3, 0.25),
                    0.36,
                    470.0,
                    92.0,
                ),
                (
                    mix(hex_rgb(0x2BD4A0), pal.accent2, 0.22),
                    mix(hex_rgb(0x3B82F6), pal.accent3, 0.22),
                    0.26,
                    620.0,
                    78.0,
                ),
            ],
            horizon: hex_rgb(0x030A14),
            horizon_a: 0.92,
        },
        Flavor::Amber => AuroraStyle {
            stops: [
                (0.0, mix(pal.base, hex_rgb(0x000000), 0.25)),
                (0.55, mix(pal.base, pal.accent, 0.08)),
                (1.0, pal.base),
            ],
            star: pal.accent3,
            star_count: 80,
            star_a_base: 0.25,
            star_a_gain: 0.50,
            star_r_max: 2.9,
            ribbons: [
                (pal.accent, pal.accent3, 0.50, 180.0, 120.0),
                (pal.accent2, pal.accent3, 0.42, 330.0, 106.0),
                (pal.accent, pal.accent2, 0.36, 470.0, 92.0),
                (
                    mix(pal.accent, hex_rgb(0x000000), 0.25),
                    pal.accent,
                    0.26,
                    620.0,
                    78.0,
                ),
            ],
            horizon: mix(pal.base, hex_rgb(0x000000), 0.35),
            horizon_a: 0.94,
        },
    }
}

fn ribbon_horizontal_color(col_a: Rgb, col_b: Rgb, u: f32) -> (Rgb, f32) {
    if u < 0.22 {
        (col_a, (u / 0.22).clamp(0.0, 1.0))
    } else if u < 0.55 {
        let k = (u - 0.22) / 0.33;
        (mix(col_a, col_b, k), 1.0)
    } else if u < 0.82 {
        let k = (u - 0.55) / 0.27;
        (mix(col_b, col_a, k), 1.0 - 0.2 * k)
    } else {
        let k = ((u - 0.82) / 0.18).clamp(0.0, 1.0);
        (col_b, 0.8 * (1.0 - k))
    }
}

fn ribbon_top_y(x_ref: f32, y0: f32) -> f32 {
    if x_ref <= 800.0 {
        let t = solve_cubic_x(x_ref, -80.0, 260.0, 520.0, 800.0);
        cubic_value(t, y0, y0 - 150.0, y0 + 130.0, y0 - 40.0)
    } else {
        let t = solve_cubic_x(x_ref, 800.0, 1080.0, 1280.0, 1580.0);
        cubic_value(t, y0 - 40.0, y0 - 210.0, y0 + 120.0, y0 - 30.0)
    }
}

fn ridge_from_points(w: usize, pts: &[(f32, f32)]) -> Vec<f32> {
    let mut ys = vec![REF_H; w];
    if pts.len() < 2 || w == 0 {
        return ys;
    }
    let mut j = 0usize;
    for (col, slot) in ys.iter_mut().enumerate() {
        let x = (col as f32 + 0.5) * REF_W / w as f32;
        while j + 2 < pts.len() && pts[j + 1].0 < x {
            j += 1;
        }
        let (x0, y0) = pts[j];
        let (x1, y1) = pts[j + 1];
        let k = if (x1 - x0).abs() > 1e-6 {
            ((x - x0) / (x1 - x0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        *slot = y0 + (y1 - y0) * k;
    }
    ys
}

fn draw_aurora(c: &mut Canvas, pal: &Palette) {
    let style = aurora_style(pal);
    c.fill_vertical(&style.stops);

    // Stars in the upper sky.
    let mut rng = Rng::new(44);
    for _ in 0..style.star_count {
        let x = rng.next_f32() * REF_W;
        let y = rng.next_f32() * 560.0;
        let r = 1.0 + rng.next_f32() * style.star_r_max;
        let a = style.star_a_base + rng.next_f32() * style.star_a_gain;
        c.ellipse(x, y, r, r, style.star, a);
    }

    // Four soft ribbons drawn into a light layer, then box-blurred twice to
    // approximate the prototype's Gaussian blur without a huge kernel.
    let w = c.w;
    let h = c.h;
    let mut layer = LightLayer::new(w, h);
    for &(col_a, col_b, strength, y0, thick) in &style.ribbons {
        for px in 0..w {
            let x_ref = (px as f32 + 0.5) * REF_W / w as f32;
            let u = ((x_ref + 80.0) / 1660.0).clamp(0.0, 1.0);
            let (color, fade) = ribbon_horizontal_color(col_a, col_b, u);
            let horizontal = strength * fade;
            if horizontal <= 0.001 {
                continue;
            }
            let y_top = ribbon_top_y(x_ref, y0);
            let thickness = thick * (0.82 + 0.28 * (u * PI).sin().max(0.0));
            let y_bot = y_top + thickness;
            let py0 = (c.sy(y_top).floor() as isize).clamp(0, h as isize) as usize;
            let py1 = (c.sy(y_bot).ceil() as isize).clamp(0, h as isize) as usize;
            for py in py0..py1 {
                let y_ref = (py as f32 + 0.5) * REF_H / h as f32;
                let v = (y_ref - y_top) / thickness;
                if !(0.0..=1.0).contains(&v) {
                    continue;
                }
                let profile = (v * PI).sin().max(0.0).powf(0.85);
                layer.add(px, py, color, horizontal * profile * 1.35);
            }
        }
    }
    let blur_radius = ((h as f32) * 0.026).round().clamp(1.0, 80.0) as usize;
    layer.blur(blur_radius, 2);
    layer.composite(c, 1.0);

    // Horizon silhouette.
    let mut pts = chained_cubic_points(
        &[
            ((0.0, 880.0), (180.0, 850.0), (320.0, 905.0), (520.0, 872.0)),
            ((520.0, 872.0), (720.0, 840.0), (900.0, 900.0), (1100.0, 868.0)),
            ((1100.0, 868.0), (1280.0, 840.0), (1400.0, 884.0), (1500.0, 860.0)),
        ],
        20,
    );
    if let Some(first) = pts.first_mut() {
        first.0 = 0.0;
    }
    if let Some(last) = pts.last_mut() {
        last.0 = REF_W;
    }
    let ys = ridge_from_points(w, &pts);
    c.fill_ridge(&ys, style.horizon, style.horizon_a);
}

// ---------------------------------------------------------------------------
// Preset 6: star 星海 (stage slot)
// ---------------------------------------------------------------------------

struct StarStyle {
    top: Rgb,
    bottom: Rgb,
    nebula1: Rgb,
    nebula1_a: f32,
    nebula2: Rgb,
    nebula2_a: f32,
    galaxy: Rgb,
    galaxy_a: f32,
    star_cols: [Rgb; 4],
    star_r_base: f32,
    star_r_gain: f32,
    star_a_base: f32,
    star_a_gain: f32,
    big_glow: Rgb,
    big_core: Rgb,
    big_arm: Rgb,
}

const BIG_STARS: [(f32, f32); 6] = [
    (280.0, 180.0),
    (760.0, 240.0),
    (1180.0, 150.0),
    (520.0, 620.0),
    (980.0, 760.0),
    (1330.0, 540.0),
];

fn star_style(pal: &Palette) -> StarStyle {
    match pal.flavor {
        Flavor::Paper => StarStyle {
            top: hex_rgb(0xEAEFFB),
            bottom: hex_rgb(0xD4DFF4),
            nebula1: hex_rgb(0xBDC8F0),
            nebula1_a: 0.70,
            nebula2: hex_rgb(0xC6D8F2),
            nebula2_a: 0.70,
            galaxy: hex_rgb(0xFFFFFF),
            galaxy_a: 0.50,
            star_cols: [
                hex_rgb(0x4F5F95),
                hex_rgb(0x6B78A8),
                hex_rgb(0x8A7FA8),
                hex_rgb(0x5B6B9E),
            ],
            star_r_base: 1.2,
            star_r_gain: 2.2,
            star_a_base: 0.30,
            star_a_gain: 0.45,
            big_glow: hex_rgb(0xFFFFFF),
            big_core: hex_rgb(0x5B6B9E),
            big_arm: hex_rgb(0x6B78A8),
        },
        Flavor::Dark => StarStyle {
            top: hex_rgb(0x040822),
            bottom: hex_rgb(0x0B1A46),
            nebula1: mix(hex_rgb(0x5B4BD6), pal.accent3, 0.30),
            nebula1_a: 0.60,
            nebula2: mix(hex_rgb(0x1C7BB5), pal.accent2, 0.30),
            nebula2_a: 0.55,
            galaxy: mix(hex_rgb(0x8FA8FF), pal.accent2, 0.30),
            galaxy_a: 0.15,
            star_cols: [
                hex_rgb(0xFFFFFF),
                hex_rgb(0xCFE0FF),
                hex_rgb(0xFFE8C8),
                hex_rgb(0xD8C8FF),
            ],
            star_r_base: 0.9,
            star_r_gain: 2.2,
            star_a_base: 0.35,
            star_a_gain: 0.60,
            big_glow: hex_rgb(0xCFE0FF),
            big_core: hex_rgb(0xFFFFFF),
            big_arm: hex_rgb(0xFFFFFF),
        },
        Flavor::Amber => StarStyle {
            top: mix(pal.base, hex_rgb(0x000000), 0.30),
            bottom: mix(pal.base, pal.accent, 0.14),
            nebula1: mix(pal.accent, pal.base, 0.35),
            nebula1_a: 0.45,
            nebula2: mix(pal.accent2, pal.base, 0.40),
            nebula2_a: 0.45,
            galaxy: pal.accent,
            galaxy_a: 0.13,
            star_cols: [
                pal.accent3,
                hex_rgb(0xFFF2DA),
                pal.accent,
                pal.accent2,
            ],
            star_r_base: 0.9,
            star_r_gain: 2.0,
            star_a_base: 0.30,
            star_a_gain: 0.55,
            big_glow: pal.accent3,
            big_core: hex_rgb(0xFFF2DA),
            big_arm: pal.accent3,
        },
    }
}

fn draw_star(c: &mut Canvas, pal: &Palette) {
    let style = star_style(pal);
    c.fill_diagonal(&[(0.0, style.top), (1.0, style.bottom)], 0.2, 1.0);

    // Nebula clusters.
    c.soft_ellipse(
        330.0,
        320.0,
        360.0,
        230.0,
        style.nebula1,
        style.nebula1_a,
        1.0,
    );
    c.soft_ellipse(
        1130.0,
        650.0,
        420.0,
        260.0,
        style.nebula2,
        style.nebula2_a,
        1.0,
    );

    // Diagonal milky-way band: rotated ellipse into a blurred light layer.
    let w = c.w;
    let h = c.h;
    let mut layer = LightLayer::new(w, h);
    {
        let scx = c.sx(760.0);
        let scy = c.sy(520.0);
        let srx = c.sx(760.0).max(0.01);
        let sry = c.sy(120.0).max(0.01);
        let rpx = (srx * sry).sqrt().max(0.05);
        let angle = (-18.0f32).to_radians();
        let (sin_a, cos_a) = angle.sin_cos();
        for y in 0..h {
            let py = y as f32 + 0.5;
            for x in 0..w {
                let dx = ((x as f32 + 0.5) - scx) / srx;
                let dy = (py - scy) / sry;
                let xr = dx * cos_a - dy * sin_a;
                let yr = dx * sin_a + dy * cos_a;
                let d = (xr * xr + yr * yr).sqrt();
                let cov = (0.5 - (d - 1.0) * rpx).clamp(0.0, 1.0);
                if cov > 0.0 {
                    layer.add(x, y, style.galaxy, style.galaxy_a * cov);
                }
            }
        }
    }
    let blur_radius = ((h as f32) * 0.030).round().clamp(1.0, 80.0) as usize;
    layer.blur(blur_radius, 2);
    layer.composite(c, 1.0);

    // 190 seeded stars.
    let mut rng = Rng::new(909);
    for _ in 0..190 {
        let x = rng.next_f32() * REF_W;
        let y = rng.next_f32() * REF_H;
        let r = style.star_r_base + rng.next_f32() * style.star_r_gain;
        let color_index = (rng.next_u64() as usize) % style.star_cols.len();
        let a = style.star_a_base + rng.next_f32() * style.star_a_gain;
        c.ellipse(x, y, r, r, style.star_cols[color_index], a);
    }

    // Six bright cross stars.
    for &(bx, by) in &BIG_STARS {
        c.ellipse(bx, by, 16.0, 16.0, style.big_glow, 0.16);
        c.ellipse(bx, by, 5.0, 5.0, style.big_core, 1.0);
        c.stroke_segment(bx - 20.0, by, bx + 20.0, by, 1.6, style.big_arm, 0.50);
        c.stroke_segment(bx, by - 20.0, bx, by + 20.0, 1.6, style.big_arm, 0.50);
    }
}

// ---------------------------------------------------------------------------
// Public render API
// ---------------------------------------------------------------------------

/// Render one preset to an opaque RGBA raster with theme colours and dim baked in.
///
/// - `BgPreset::None` (or a zero width/height) returns a 1x1 fully transparent
///   placeholder: callers must check `preset.is_none()` and skip the image
///   layer entirely (paint plain `bg.base`).
/// - Dimensions beyond [`MAX_PRESET_SIDE`] are clamped to that side length.
/// - `dim_pct` is clamped to 0..=100 and blended towards a dark target
///   (dark themes `#04050A`, amber warm near-black, paper warm ink at 60%
///   strength). Higher dim never brightens a pixel.
/// - Output is deterministic for identical inputs.
pub fn render_preset(
    theme: &ThemeTokens,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> RgbaImage {
    if preset.is_none() || width == 0 || height == 0 {
        let mut img = RgbaImage::new(1, 1);
        img.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
        return img;
    }
    let w = width.min(MAX_PRESET_SIDE) as usize;
    let h = height.min(MAX_PRESET_SIDE) as usize;
    let pal = build_palette(theme, theme_name);
    let mut canvas = Canvas::new(w, h, pal.base);
    match preset {
        BgPreset::Yun => draw_yun(&mut canvas, &pal),
        BgPreset::Shan => draw_shan(&mut canvas, &pal),
        BgPreset::Xing => draw_xing(&mut canvas, &pal),
        BgPreset::Spot => draw_spot(&mut canvas, &pal),
        BgPreset::Aurora => draw_aurora(&mut canvas, &pal),
        BgPreset::Star => draw_star(&mut canvas, &pal),
        BgPreset::None => unreachable!(),
    }
    let dim = dim_pct.min(100) as f32 / 100.0;
    let t = match pal.flavor {
        Flavor::Paper => dim * 0.60,
        Flavor::Dark | Flavor::Amber => dim,
    };
    canvas.into_rgba(pal.dim_target, t)
}

/// Encode an RGBA raster as PNG bytes.
pub fn encode_preset_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image.clone())
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| format!("cannot encode background preset PNG: {error}"))?;
    Ok(cursor.into_inner())
}

/// Convenience: render + encode in one call.
pub fn preset_png_bytes(
    theme: &ThemeTokens,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    encode_preset_png(&render_preset(
        theme, theme_name, preset, dim_pct, width, height,
    ))
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PNG_IEND: &[u8; 12] = b"\x00\x00\x00\x00IEND\xaeB\x60\x82";

fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Tokens for a theme name without touching the filesystem: built-in themes
/// resolve directly; unknown/custom names fall back to the midnight palette
/// (callers that loaded a custom theme should use [`ensure_preset_cached_with_theme`]).
pub fn theme_tokens_for_name(theme_name: &str) -> ThemeTokens {
    let trimmed = theme_name.trim();
    if let Some(tokens) = builtin(trimmed) {
        return tokens;
    }
    let mut fallback = builtin("midnight")
        .unwrap_or_else(|| ThemeTokens::new("midnight", crate::theme::ThemeBase::Dark));
    if !trimmed.is_empty() {
        fallback.set_name(trimmed);
    }
    fallback
}

/// FNV fingerprint of the cache version, theme name and all theme tokens, so a
/// token override (custom theme) invalidates the cached PNG.
pub fn theme_fingerprint(theme: &ThemeTokens, theme_name: &str) -> u64 {
    let mut hash = fnv(FNV_OFFSET, &PRESET_CACHE_VERSION.to_le_bytes());
    hash = fnv(hash, theme_name.as_bytes());
    hash = fnv(hash, &[0]);
    for (id, color) in theme.iter() {
        hash = fnv(hash, id.as_str().as_bytes());
        match color.hex {
            Some(rgb) => {
                hash = fnv(hash, &[1]);
                hash = fnv(hash, &rgb);
            }
            None => {
                hash = fnv(hash, &[0, 0, 0, 0]);
            }
        }
    }
    hash
}

fn sanitize_theme_slug(theme_name: &str) -> String {
    let mut out = String::new();
    for ch in theme_name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' {
            out.push(ch);
        }
        if out.len() >= 16 {
            break;
        }
    }
    if out.is_empty() {
        out.push_str("theme");
    }
    out
}

/// Clamp requested pixel dimensions to the supported range
/// (`1..=MAX_PRESET_SIDE`). Cache-path builders and cache writers both use
/// this so >MAX requests map to the same clamped cache entry.
fn clamp_preset_dims(width: u32, height: u32) -> (u32, u32) {
    (width.min(MAX_PRESET_SIDE), height.min(MAX_PRESET_SIDE))
}

fn cache_filename(
    theme_name: &str,
    theme: &ThemeTokens,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> String {
    let (width, height) = clamp_preset_dims(width, height);
    let dim = dim_pct.min(100);
    let fingerprint = theme_fingerprint(theme, theme_name);
    format!(
        "{PRESET_CACHE_PREFIX}{}-{dim:03}-{width}x{height}-{}-{fingerprint:016x}.png",
        preset.as_str(),
        sanitize_theme_slug(theme_name)
    )
}

/// Cache path for built-in/theme-name tokens (pure; see
/// [`preset_cache_path_with_theme`]). Dimensions beyond [`MAX_PRESET_SIDE`]
/// are clamped to that side length, matching [`ensure_preset_cached`].
pub fn preset_cache_path(
    cache_dir: &Path,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> PathBuf {
    let theme = theme_tokens_for_name(theme_name);
    preset_cache_path_with_theme(
        cache_dir,
        &theme,
        theme_name,
        preset,
        dim_pct,
        width,
        height,
    )
}

/// Cache path for explicitly supplied theme tokens (pure). Dimensions beyond
/// [`MAX_PRESET_SIDE`] are clamped to that side length, matching
/// [`ensure_preset_cached_with_theme`].
pub fn preset_cache_path_with_theme(
    cache_dir: &Path,
    theme: &ThemeTokens,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> PathBuf {
    cache_dir.join(cache_filename(
        theme_name,
        theme,
        preset,
        dim_pct.min(100),
        width,
        height,
    ))
}

fn valid_preset_png(bytes: &[u8], width: u32, height: u32) -> bool {
    if bytes.len() < 45 || &bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return false;
    }
    if !bytes.ends_with(PNG_IEND) {
        return false;
    }
    let stored_w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let stored_h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    stored_w == width && stored_h == height
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_preset_atomic(cache_dir: &Path, file_name: &str, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(cache_dir).map_err(|error| {
        format!(
            "cannot create background preset cache directory {}: {error}",
            cache_dir.display()
        )
    })?;
    let pid = std::process::id();
    let mut last_exists = false;
    for _ in 0..8 {
        let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = cache_dir.join(format!(".{file_name}.tmp-{pid}-{counter}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                let write_result = file.write_all(bytes).and_then(|_| file.flush());
                if let Err(error) = write_result {
                    drop(file);
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!(
                        "cannot write background preset cache file {}: {error}",
                        tmp_path.display()
                    ));
                }
                drop(file);
                let target = cache_dir.join(file_name);
                if let Err(error) = fs::rename(&tmp_path, &target) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!(
                        "cannot commit background preset cache file {}: {error}",
                        target.display()
                    ));
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_exists = true;
            }
            Err(error) => {
                return Err(format!(
                    "cannot create background preset cache file in {}: {error}",
                    cache_dir.display()
                ));
            }
        }
    }
    Err(format!(
        "cannot create a unique temporary file in {}{}",
        cache_dir.display(),
        if last_exists { " (name collision)" } else { "" }
    ))
}

fn prune_preset_cache(cache_dir: &Path, keep_name: &str) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(String, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(PRESET_CACHE_PREFIX) || !name.ends_with(".png") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        files.push((name, mtime));
    }
    // Stale token-fingerprint variants of the same preset/dim/size/theme-name:
    // sort newest first and keep `keep_name` plus the newest
    // MAX_PRESET_VARIANTS_PER_KEY - 1 others, dropping the oldest variants.
    let mut removed_variants: Vec<String> = Vec::new();
    if let Some(cut) = keep_name.rfind('-') {
        let prefix = &keep_name[..=cut];
        let mut same: Vec<_> = files
            .iter()
            .filter(|(name, _)| name.starts_with(prefix) && name != keep_name)
            .cloned()
            .collect();
        same.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut kept_others = MAX_PRESET_VARIANTS_PER_KEY.saturating_sub(1);
        for (name, _) in same {
            if kept_others > 0 {
                kept_others -= 1;
            } else if fs::remove_file(cache_dir.join(&name)).is_ok() {
                removed_variants.push(name);
            }
        }
    }
    if !removed_variants.is_empty() {
        files.retain(|(name, _)| !removed_variants.iter().any(|removed| removed == name));
    }
    // Global cap: keep the most recently modified files (never drop `keep`).
    // Sort newest first, keep `keep_name` plus the newest
    // MAX_PRESET_CACHE_FILES - 1 others, and remove the oldest tail.
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut kept_others = MAX_PRESET_CACHE_FILES.saturating_sub(1);
    for (name, _) in files {
        if name == keep_name {
            continue;
        }
        if kept_others > 0 {
            kept_others -= 1;
        } else {
            let _ = fs::remove_file(cache_dir.join(&name));
        }
    }
}

/// Ensure the PNG for one preset exists in `cache_dir`, returning its path.
///
/// - `preset == BgPreset::None` returns `Err` (there is no image to cache;
///   callers should hide the layer instead of calling this).
/// - Zero width/height returns `Err`. Dimensions beyond [`MAX_PRESET_SIDE`]
///   are clamped to that side length (matching [`render_preset`] and
///   [`preset_cache_path`]), so >MAX requests share the clamped cache entry.
/// - Cache key = theme name + token fingerprint + preset id + dim + `WxH`
///   (using the clamped `WxH`).
/// - A valid cached PNG of the right dimensions is reused untouched; a corrupt
///   or wrong-size file is removed and regenerated.
/// - New files are written to a temp file in `cache_dir` and atomically
///   renamed; write failures return `Err` and never panic.
/// - Unknown theme names fall back to the midnight tokens; use
///   [`ensure_preset_cached_with_theme`] when a custom token set was loaded.
pub fn ensure_preset_cached(
    cache_dir: &Path,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> Result<PathBuf, String> {
    let theme = theme_tokens_for_name(theme_name);
    ensure_preset_cached_with_theme(
        cache_dir, &theme, theme_name, preset, dim_pct, width, height,
    )
}

/// Parse a preset id string (`yun/shan/xing/spot/aurora/star`, `none` and
/// unknown values are errors) and ensure it is cached. Mirrors the
/// `preset_id` variant of the W5 contract.
pub fn ensure_preset_cached_by_id(
    cache_dir: &Path,
    theme_name: &str,
    preset_id: &str,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> Result<PathBuf, String> {
    let preset = BgPreset::parse(preset_id).ok_or_else(|| {
        format!(
            "unknown background preset {preset_id:?} (expected one of {})",
            BgPreset::ids()
        )
    })?;
    ensure_preset_cached(cache_dir, theme_name, preset, dim_pct, width, height)
}

/// Like [`ensure_preset_cached`] but renders with the supplied theme tokens
/// (custom user themes / live token previews). The cache key still includes
/// `theme_name` and a fingerprint of every token, so overrides never collide.
pub fn ensure_preset_cached_with_theme(
    cache_dir: &Path,
    theme: &ThemeTokens,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    width: u32,
    height: u32,
) -> Result<PathBuf, String> {
    if preset.is_none() {
        return Err("background preset is none; there is no image to cache".to_string());
    }
    if width == 0 || height == 0 {
        return Err(format!(
            "background preset size {width}x{height} is invalid (width and height must be >= 1)"
        ));
    }
    let (width, height) = clamp_preset_dims(width, height);
    let dim = dim_pct.min(100);
    let file_name = cache_filename(theme_name, theme, preset, dim, width, height);
    let path = cache_dir.join(&file_name);

    if let Ok(bytes) = fs::read(&path) {
        if valid_preset_png(&bytes, width, height) {
            prune_preset_cache(cache_dir, &file_name);
            return Ok(path);
        }
        // Corrupt or stale cache entry: drop it and rebuild below.
        let _ = fs::remove_file(&path);
    }

    let image = render_preset(theme, theme_name, preset, dim, width, height);
    let bytes = encode_preset_png(&image)?;
    write_preset_atomic(cache_dir, &file_name, &bytes)?;
    prune_preset_cache(cache_dir, &file_name);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{builtin, TokenId};
    use std::collections::BTreeSet;
    use std::fs;

    fn theme(name: &str) -> ThemeTokens {
        builtin(name).unwrap_or_else(|| theme_tokens_for_name(name))
    }

    fn mean_luma(img: &RgbaImage) -> f64 {
        let mut sum = 0.0f64;
        for p in img.pixels() {
            sum += 0.2126 * p.0[0] as f64 + 0.7152 * p.0[1] as f64 + 0.0722 * p.0[2] as f64;
        }
        sum / (img.width().max(1) as f64 * img.height().max(1) as f64)
    }

    fn count_preset_files(cache: &Path) -> usize {
        fs::read_dir(cache)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        name.starts_with(PRESET_CACHE_PREFIX) && name.ends_with(".png")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn ids_names_all_lists_and_slot_parsing() {
        let normal_ids: Vec<&str> = NormalPreset::ALL.iter().map(|p| p.as_str()).collect();
        assert_eq!(normal_ids, ["yun", "shan", "xing", "none"]);
        let stage_ids: Vec<&str> = StagePreset::ALL.iter().map(|p| p.as_str()).collect();
        assert_eq!(stage_ids, ["spot", "aurora", "star", "none"]);
        let all_ids: Vec<&str> = BgPreset::ALL.iter().map(|p| p.as_str()).collect();
        assert_eq!(
            all_ids,
            ["yun", "shan", "xing", "spot", "aurora", "star", "none"]
        );
        assert_eq!(BgPreset::NON_NONE.len(), 6);
        assert_eq!(BgPreset::NON_NONE.iter().filter(|p| p.is_none()).count(), 0);
        assert_eq!(
            BgPreset::NORMAL,
            [BgPreset::Yun, BgPreset::Shan, BgPreset::Xing, BgPreset::None]
        );
        assert_eq!(
            BgPreset::STAGE,
            [BgPreset::Spot, BgPreset::Aurora, BgPreset::Star, BgPreset::None]
        );

        for preset in BgPreset::ALL {
            assert_eq!(BgPreset::parse(preset.as_str()), Some(preset));
            assert_eq!(
                BgPreset::parse(&format!("  {}  ", preset.as_str().to_ascii_uppercase())),
                Some(preset)
            );
            assert_eq!(preset.spec().id, preset.as_str());
            assert_eq!(preset.spec().name(true), preset.name_zh());
            assert_eq!(preset.spec().name(false), preset.name_en());
            assert!(!preset.name_zh().is_empty() && !preset.name_en().is_empty());
            match preset.slot() {
                Some(PresetSlot::Normal) => {
                    assert_eq!(NormalPreset::from_bg(preset), preset.normal());
                    assert!(preset.normal().is_some());
                    assert!(preset.stage().is_none());
                    assert_eq!(StagePreset::from_bg(preset), None);
                    assert_eq!(
                        BgPreset::parse_for_slot(PresetSlot::Normal, preset.as_str()),
                        Some(preset)
                    );
                }
                Some(PresetSlot::Stage) => {
                    assert!(preset.stage().is_some());
                    assert!(preset.normal().is_none());
                    assert_eq!(NormalPreset::from_bg(preset), None);
                    assert_eq!(
                        BgPreset::parse_for_slot(PresetSlot::Stage, preset.as_str()),
                        Some(preset)
                    );
                }
                None => {
                    assert!(preset.is_none());
                    assert_eq!(preset, BgPreset::None);
                }
            }
        }
        assert_eq!(BgPreset::parse("nope"), None);
        assert_eq!(BgPreset::parse(""), None);

        // Slot-specific parsing rejects the other slot's ids.
        assert_eq!(
            BgPreset::parse_for_slot(PresetSlot::Normal, "yun"),
            Some(BgPreset::Yun)
        );
        assert_eq!(BgPreset::parse_for_slot(PresetSlot::Normal, "spot"), None);
        assert_eq!(
            BgPreset::parse_for_slot(PresetSlot::Stage, "aurora"),
            Some(BgPreset::Aurora)
        );
        assert_eq!(BgPreset::parse_for_slot(PresetSlot::Stage, "xing"), None);
        assert_eq!(NormalPreset::parse("spot"), None);
        assert_eq!(StagePreset::parse("yun"), None);
        assert!((NormalPreset::None).is_none());
        assert!(NormalPreset::parse("none").unwrap().is_none());
        assert!((StagePreset::None).is_none());
        assert!(StagePreset::parse("none").unwrap().is_none());
        assert_eq!(NormalPreset::parse(" none ").unwrap().as_str(), "none");
        assert_eq!(StagePreset::parse(" NONE ").unwrap().as_str(), "none");

        // Defaults and conversions.
        assert_eq!(NormalPreset::default(), NormalPreset::Yun);
        assert_eq!(StagePreset::default(), StagePreset::Spot);
        assert_eq!(DEFAULT_NORMAL_PRESET, NormalPreset::Yun);
        assert_eq!(DEFAULT_STAGE_PRESET, StagePreset::Spot);
        assert_eq!(BgPreset::from(NormalPreset::Shan), BgPreset::Shan);
        assert_eq!(BgPreset::from(StagePreset::Star), BgPreset::Star);
        assert_eq!(NormalPreset::Yun.to_string(), "yun");
        assert_eq!(StagePreset::Spot.to_string(), "spot");
        assert_eq!(BgPreset::Aurora.to_string(), "aurora");
        assert_eq!(BgPreset::Yun.display_name(true), "云纹");
        assert_eq!(BgPreset::Star.display_name(false), "Sea of Stars");
        assert_eq!(NormalPreset::Yun.default_dim(), 35);
        assert_eq!(StagePreset::Aurora.default_dim(), 50);
        assert_eq!(NormalPreset::Yun.dim_steps(), &[25u8, 35, 45]);
        assert_eq!(StagePreset::Aurora.dim_steps(), &[35u8, 50, 62]);

        // Specs, id lists and dim helpers.
        let specs = BgPreset::all_specs();
        assert_eq!(specs.len(), 7);
        for (i, spec) in specs.iter().enumerate() {
            assert_eq!(spec.preset, BgPreset::ALL[i]);
        }
        assert_eq!(specs[0].name_zh, "云纹");
        assert_eq!(specs[3].name_zh, "追光");
        assert_eq!(specs[6].name_zh, "无");
        assert_eq!(specs[0].slot, Some(PresetSlot::Normal));
        assert_eq!(specs[0].default_dim, 35);
        assert_eq!(specs[0].dim_steps.to_vec(), vec![25, 35, 45]);
        assert_eq!(specs[3].slot, Some(PresetSlot::Stage));
        assert_eq!(specs[3].default_dim, 50);
        assert_eq!(specs[3].dim_steps.to_vec(), vec![35, 50, 62]);
        assert_eq!(specs[6].slot, None);
        assert_eq!(specs[6].default_dim, 0);
        assert!(specs[6].dim_steps.is_empty());
        assert!(specs[6].is_none());
        assert_eq!(
            BgPreset::specs_for_slot(PresetSlot::Normal).map(|s| s.id),
            ["yun", "shan", "xing", "none"]
        );
        assert_eq!(
            BgPreset::specs_for_slot(PresetSlot::Stage).map(|s| s.id),
            ["spot", "aurora", "star", "none"]
        );
        assert_eq!(BgPreset::ids(), "yun | shan | xing | spot | aurora | star | none");
        assert_eq!(BgPreset::non_none_ids(), "yun | shan | xing | spot | aurora | star");
        assert_eq!(dim_steps_for_slot(PresetSlot::Normal), &[25u8, 35, 45]);
        assert_eq!(dim_steps_for_slot(PresetSlot::Stage), &[35u8, 50, 62]);
        assert_eq!(default_dim_for_slot(PresetSlot::Normal), 35);
        assert_eq!(default_dim_for_slot(PresetSlot::Stage), 50);
        assert_eq!(nearest_dim(PresetSlot::Normal, 20), 25);
        assert_eq!(nearest_dim(PresetSlot::Normal, 41), 45);
        assert_eq!(nearest_dim(PresetSlot::Normal, 35), 35);
        assert_eq!(nearest_dim(PresetSlot::Stage, 10), 35);
        assert_eq!(nearest_dim(PresetSlot::Stage, 55), 50);
        assert_eq!(nearest_dim(PresetSlot::Stage, 62), 62);
        assert_eq!(nearest_dim(PresetSlot::Stage, 99), 62);
    }

    #[test]
    fn render_is_deterministic_sized_and_opaque() {
        let paper = theme("paper");
        for preset in BgPreset::NON_NONE {
            let a = render_preset(&paper, "paper", preset, 35, 96, 48);
            let b = render_preset(&paper, "paper", preset, 35, 96, 48);
            assert_eq!((a.width(), a.height()), (96, 48), "{} size", preset);
            assert_eq!(a.as_raw(), b.as_raw(), "{} render must be deterministic", preset);
            assert!(
                a.pixels().all(|p| p.0[3] == 255),
                "{} must be fully opaque",
                preset
            );
            let distinct: BTreeSet<[u8; 4]> = a.pixels().map(|p| p.0).collect();
            assert!(
                distinct.len() > 8,
                "{} should draw visible structure, got {} colours",
                preset,
                distinct.len()
            );
            let bytes_a = encode_preset_png(&a).unwrap();
            let bytes_b = encode_preset_png(&b).unwrap();
            assert_eq!(bytes_a, bytes_b, "{} PNG bytes deterministic", preset);
            assert_eq!(
                bytes_a,
                preset_png_bytes(&paper, "paper", preset, 35, 96, 48).unwrap()
            );
            assert!(valid_preset_png(&bytes_a, 96, 48));
            let decoded = image::load_from_memory(&bytes_a).unwrap().to_rgba8();
            assert_eq!((decoded.width(), decoded.height()), (96, 48));
            assert_eq!(decoded.as_raw(), a.as_raw());
        }
        // Larger canvas (also exercises blur radii) keeps exact dimensions.
        let midnight = theme("midnight");
        let big = render_preset(&midnight, "midnight", BgPreset::Star, 50, 320, 180);
        assert_eq!((big.width(), big.height()), (320, 180));
        let big_again = render_preset(&midnight, "midnight", BgPreset::Star, 50, 320, 180);
        assert_eq!(big.as_raw(), big_again.as_raw());
        let aurora = render_preset(&midnight, "midnight", BgPreset::Aurora, 50, 320, 180);
        assert_eq!((aurora.width(), aurora.height()), (320, 180));
    }

    #[test]
    fn none_preset_is_transparent_and_not_cached() {
        let paper = theme("paper");
        let img = render_preset(&paper, "paper", BgPreset::None, 35, 96, 48);
        assert_eq!((img.width(), img.height()), (1, 1));
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 0, 0]);
        for dim in [0u8, 25, 50, 100] {
            let other = render_preset(&theme("midnight"), "midnight", BgPreset::None, dim, 200, 100);
            assert_eq!(other.as_raw(), img.as_raw());
        }
        // Zero dimensions degrade to the same transparent placeholder.
        let zero = render_preset(&paper, "paper", BgPreset::Yun, 35, 0, 48);
        assert_eq!(
            (zero.width(), zero.height(), zero.get_pixel(0, 0).0[3]),
            (1, 1, 0)
        );

        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        assert!(ensure_preset_cached(&cache, "paper", BgPreset::None, 35, 32, 16).is_err());
        assert!(ensure_preset_cached_by_id(&cache, "paper", "none", 35, 32, 16).is_err());
        assert!(!cache.exists(), "nothing is written for the none preset");
    }

    #[test]
    fn themes_presets_and_dim_produce_distinct_monotone_outputs() {
        // Four built-in themes -> four distinct images for the same preset.
        let yun_by_theme: Vec<(RgbaImage, f64)> = ["paper", "midnight", "glass", "amber"]
            .iter()
            .map(|name| {
                let img = render_preset(&theme(name), name, BgPreset::Yun, 35, 96, 48);
                let luma = mean_luma(&img);
                (img, luma)
            })
            .collect();
        for i in 0..yun_by_theme.len() {
            for j in (i + 1)..yun_by_theme.len() {
                assert_ne!(
                    yun_by_theme[i].0.as_raw(),
                    yun_by_theme[j].0.as_raw(),
                    "theme pair {i}/{j} must differ"
                );
            }
        }
        let paper_luma = yun_by_theme[0].1;
        let midnight_luma = yun_by_theme[1].1;
        let glass_luma = yun_by_theme[2].1;
        let amber_luma = yun_by_theme[3].1;
        assert!(paper_luma > 180.0, "paper yun must be light, got {paper_luma}");
        assert!(midnight_luma < 120.0, "midnight yun must be dark, got {midnight_luma}");
        assert!(glass_luma < 120.0, "glass yun must be dark, got {glass_luma}");
        assert!(amber_luma < 120.0, "amber yun must be dark, got {amber_luma}");

        // Six presets -> pairwise distinct images per theme.
        for name in ["paper", "midnight", "amber"] {
            let th = theme(name);
            let mut seen: Vec<Vec<u8>> = Vec::new();
            for preset in BgPreset::NON_NONE {
                let img = render_preset(&th, name, preset, 35, 96, 48);
                let raw = img.as_raw().clone();
                for (idx, prev) in seen.iter().enumerate() {
                    assert_ne!(
                        &raw, prev,
                        "{name}: preset {preset} collides with {:?}",
                        BgPreset::NON_NONE[idx]
                    );
                }
                seen.push(raw);
            }
        }

        // Amber stays monochrome: every pixel has r >= g >= b in all presets.
        let amber = theme("amber");
        for preset in BgPreset::NON_NONE {
            let img = render_preset(&amber, "amber", preset, 50, 96, 48);
            for p in img.pixels() {
                let [r, g, b, _] = p.0;
                assert!(
                    r >= g && g >= b,
                    "amber {preset} pixel {r},{g},{b} leaves the amber hue"
                );
            }
        }

        // Dim steps: different outputs, darker as dim grows (normal + stage slots).
        for preset in [BgPreset::Yun, BgPreset::Shan, BgPreset::Xing] {
            let th = theme("paper");
            let lumas: Vec<f64> = NORMAL_DIM_STEPS
                .iter()
                .map(|&d| mean_luma(&render_preset(&th, "paper", preset, d, 96, 48)))
                .collect();
            assert!(
                lumas[0] > lumas[1] && lumas[1] > lumas[2],
                "paper {preset} dims must darken: {lumas:?}"
            );
            let imgs: Vec<Vec<u8>> = NORMAL_DIM_STEPS
                .iter()
                .map(|&d| render_preset(&th, "paper", preset, d, 96, 48).into_raw())
                .collect();
            assert!(imgs[0] != imgs[1] && imgs[1] != imgs[2] && imgs[0] != imgs[2]);
        }
        for preset in [BgPreset::Spot, BgPreset::Aurora, BgPreset::Star] {
            let th = theme("midnight");
            let lumas: Vec<f64> = STAGE_DIM_STEPS
                .iter()
                .map(|&d| mean_luma(&render_preset(&th, "midnight", preset, d, 96, 48)))
                .collect();
            assert!(
                lumas[0] > lumas[1] && lumas[1] > lumas[2],
                "midnight {preset} dims must darken: {lumas:?}"
            );
        }

        // Custom token override changes the output for the same theme name.
        let mut custom = theme("midnight");
        custom.override_rgb(TokenId::AccentSecondary, [0xFF, 0x00, 0x00]);
        let a = render_preset(&theme("midnight"), "midnight", BgPreset::Yun, 35, 96, 48);
        let b = render_preset(&custom, "midnight", BgPreset::Yun, 35, 96, 48);
        assert_ne!(a.as_raw(), b.as_raw());
    }

    #[test]
    fn cache_hits_reuse_files_and_invalidate_on_key_change() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("backgrounds").join(".kitty");
        let expected = preset_cache_path(&cache, "paper", BgPreset::Yun, 35, 96, 48);
        let first = ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 96, 48).unwrap();
        assert_eq!(first, expected);
        assert!(first.is_file());
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("bgpreset-yun-035-96x48-paper-"), "{name}");
        assert!(name.ends_with(".png"));
        let bytes = fs::read(&first).unwrap();
        assert!(valid_preset_png(&bytes, 96, 48));
        let rendered = preset_png_bytes(&theme("paper"), "paper", BgPreset::Yun, 35, 96, 48).unwrap();
        assert_eq!(bytes, rendered, "cached bytes match deterministic render");

        // Proof of cache hit without relying on mtime: replace the cache file
        // with a valid PNG of the same size but different pixels; a hit must
        // return it untouched (no regeneration).
        let decoy = preset_png_bytes(&theme("paper"), "paper", BgPreset::Yun, 0, 96, 48).unwrap();
        assert_ne!(decoy, bytes);
        fs::write(&first, &decoy).unwrap();
        let second = ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 96, 48).unwrap();
        assert_eq!(second, first);
        assert_eq!(
            fs::read(&second).unwrap(),
            decoy,
            "valid cache entry is reused, not rebuilt"
        );

        // Corrupt cache entry is detected, removed and rebuilt.
        fs::write(&first, b"not a png").unwrap();
        let rebuilt = ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 96, 48).unwrap();
        assert_eq!(rebuilt, first);
        let rebuilt_bytes = fs::read(&rebuilt).unwrap();
        assert!(valid_preset_png(&rebuilt_bytes, 96, 48));
        assert_eq!(rebuilt_bytes, rendered);
        // Truncated PNG (missing IEND) also counts as corrupt.
        fs::write(&first, &rendered[..rendered.len() - 4]).unwrap();
        let fixed = ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 96, 48).unwrap();
        assert_eq!(fs::read(&fixed).unwrap(), rendered);

        // Key components: dim, size, theme and preset all select distinct files.
        let base = first.clone();
        let dim_other = ensure_preset_cached(&cache, "paper", BgPreset::Yun, 45, 96, 48).unwrap();
        let size_other = ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 64, 32).unwrap();
        let theme_other = ensure_preset_cached(&cache, "midnight", BgPreset::Yun, 35, 96, 48).unwrap();
        let preset_other = ensure_preset_cached(&cache, "paper", BgPreset::Shan, 35, 96, 48).unwrap();
        for other in [&dim_other, &size_other, &theme_other, &preset_other] {
            assert_ne!(other, &base);
            assert!(other.is_file());
        }
        // Slot-specific ids both resolve through the id entry point.
        assert_eq!(
            ensure_preset_cached_by_id(&cache, "paper", "shan", 35, 96, 48).unwrap(),
            preset_other
        );
        assert_eq!(
            ensure_preset_cached_by_id(&cache, "midnight", "star", 50, 64, 32).unwrap(),
            ensure_preset_cached(&cache, "midnight", BgPreset::Star, 50, 64, 32).unwrap()
        );
        assert!(ensure_preset_cached_by_id(&cache, "paper", "nope", 35, 96, 48).is_err());

        // Token fingerprint: same name, overridden tokens -> new cache entry.
        let mut custom = theme("midnight");
        custom.override_rgb(TokenId::AccentSecondary, [0xFF, 0x00, 0x00]);
        let custom_path = ensure_preset_cached_with_theme(
            &cache,
            &custom,
            "midnight",
            BgPreset::Yun,
            35,
            96,
            48,
        )
        .unwrap();
        assert_ne!(custom_path, theme_other);
        assert!(custom_path.is_file());
        let custom_bytes = fs::read(&custom_path).unwrap();
        assert_eq!(
            custom_bytes,
            preset_png_bytes(&custom, "midnight", BgPreset::Yun, 35, 96, 48).unwrap()
        );
        assert_ne!(custom_bytes, fs::read(&theme_other).unwrap());

        // Theme names are sanitised into safe file names (non-ASCII -> "theme").
        let unicode = ensure_preset_cached(&cache, "主题", BgPreset::Yun, 35, 32, 16).unwrap();
        let unicode_name = unicode.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            unicode_name.starts_with("bgpreset-yun-035-32x16-theme-"),
            "{unicode_name}"
        );
        let weird = ensure_preset_cached(&cache, "../weird 主题 name", BgPreset::Yun, 35, 32, 16).unwrap();
        let weird_name = weird.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            weird_name.starts_with("bgpreset-yun-035-32x16-weirdname-"),
            "{weird_name}"
        );
        assert!(!weird_name.contains('/') && !weird_name.contains(' '));
        assert_eq!(weird.parent().unwrap(), cache.as_path());
    }

    #[test]
    fn cache_write_failures_and_bad_sizes_return_err_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the cache directory should be -> create_dir_all fails.
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"file").unwrap();
        let err = ensure_preset_cached(&blocker, "paper", BgPreset::Yun, 35, 32, 16).unwrap_err();
        assert!(
            err.contains("cache directory") || err.contains("cannot"),
            "unexpected error: {err}"
        );
        assert!(blocker.is_file(), "existing file must not be clobbered");

        // Nested path under a file also fails cleanly.
        let nested = blocker.join("child");
        assert!(ensure_preset_cached(&nested, "paper", BgPreset::Yun, 35, 32, 16).is_err());

        // Zero sizes are rejected before any allocation.
        let cache = dir.path().join("cache");
        assert!(ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 0, 16).is_err());
        assert!(ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, 16, 0).is_err());
        assert!(!cache.exists());

        // Sizes beyond MAX_PRESET_SIDE are clamped, not rejected: cache path and
        // ensured PNG both use the clamped side length.
        let clamped_path =
            preset_cache_path(&cache, "paper", BgPreset::Yun, 35, MAX_PRESET_SIDE + 1, 16);
        assert_eq!(
            clamped_path,
            preset_cache_path(&cache, "paper", BgPreset::Yun, 35, MAX_PRESET_SIDE, 16)
        );
        let clamped =
            ensure_preset_cached(&cache, "paper", BgPreset::Yun, 35, MAX_PRESET_SIDE + 1, 16)
                .unwrap();
        assert_eq!(clamped, clamped_path);
        assert!(valid_preset_png(
            &fs::read(&clamped).unwrap(),
            MAX_PRESET_SIDE,
            16
        ));

        // Small sizes are fine and produce a real PNG.
        let tiny = ensure_preset_cached(&cache, "paper", BgPreset::Xing, 35, 8, 8).unwrap();
        assert!(valid_preset_png(&fs::read(&tiny).unwrap(), 8, 8));

        // A read-only cache directory (when the filesystem enforces it) must Err, not panic.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let readonly = dir.path().join("readonly");
            fs::create_dir_all(&readonly).unwrap();
            let mut perms = fs::metadata(&readonly).unwrap().permissions();
            perms.set_mode(0o500);
            fs::set_permissions(&readonly, perms).unwrap();
            let result = ensure_preset_cached(&readonly, "paper", BgPreset::Shan, 35, 16, 8);
            // Running as root bypasses permission bits; only assert the non-panic contract then.
            if fs::write(readonly.join(".probe"), b"x").is_err() {
                assert!(result.is_err(), "read-only cache dir must return Err");
            }
            let _ = fs::set_permissions(&readonly, fs::Permissions::from_mode(0o700));
        }
    }

    #[test]
    fn cache_prune_keeps_keep_file_and_bounds_total_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let base_time =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let total = MAX_PRESET_CACHE_FILES + 10;
        let mut paths: Vec<PathBuf> = Vec::new();
        for i in 0..total {
            let name = format!("t{i:02}");
            let path = ensure_preset_cached(&cache, &name, BgPreset::Yun, 35, 16, 8).unwrap();
            assert!(path.is_file());
            // Pin distinct increasing mtimes so pruning order is deterministic
            // even on filesystems with coarse timestamp resolution.
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            let stamp = base_time + std::time::Duration::from_secs(i as u64);
            file.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(stamp)
                    .set_modified(stamp),
            )
            .unwrap();
            paths.push(path);
        }
        let last = paths.last().unwrap().clone();
        assert!(last.is_file(), "the just-requested preset is never pruned");
        let count = count_preset_files(&cache);
        assert!(
            count <= MAX_PRESET_CACHE_FILES,
            "cache bounded: {count} > {MAX_PRESET_CACHE_FILES}"
        );
        assert!(count > 0);
        // Pruning drops the oldest files and keeps the newest ones.
        let pruned = total - MAX_PRESET_CACHE_FILES;
        for old in &paths[..pruned] {
            assert!(
                !old.exists(),
                "oldest cache file should be pruned: {}",
                old.display()
            );
        }
        for kept in &paths[pruned..] {
            assert!(
                kept.exists(),
                "newest cache file should be kept: {}",
                kept.display()
            );
        }

        // Imported-image cache files (`bg-*.png`) are never touched by preset pruning.
        let imported = cache.join("bg-0000000000000001-0000000000000002.png");
        fs::write(&imported, b"keep me").unwrap();
        let kept = ensure_preset_cached(&cache, "paper", BgPreset::Shan, 35, 16, 8).unwrap();
        assert!(kept.is_file());
        assert!(imported.is_file());
        assert!(count_preset_files(&cache) <= MAX_PRESET_CACHE_FILES);

        // Stale token variants of the same preset/dim/size/theme-name are capped.
        let group_cache = dir.path().join("group");
        let mut paths = Vec::new();
        for i in 0..(MAX_PRESET_VARIANTS_PER_KEY + 2) {
            let mut tokens = theme("midnight");
            tokens.override_rgb(TokenId::AccentSecondary, [i as u8 * 10 + 1, 2, 3]);
            paths.push(
                ensure_preset_cached_with_theme(
                    &group_cache,
                    &tokens,
                    "midnight",
                    BgPreset::Yun,
                    35,
                    16,
                    8,
                )
                .unwrap(),
            );
        }
        let group_count = count_preset_files(&group_cache);
        assert!(
            group_count <= MAX_PRESET_VARIANTS_PER_KEY,
            "variant cap: {group_count}"
        );
        assert!(paths.last().unwrap().is_file());
    }

    #[test]
    fn token_lookup_falls_back_to_midnight_and_fingerprint_is_stable() {
        assert_eq!(theme_tokens_for_name("paper").name(), "paper");
        assert_eq!(theme_tokens_for_name("midnight").name(), "midnight");
        assert_eq!(theme_tokens_for_name("amber").name(), "amber");
        assert_eq!(theme_tokens_for_name("glass").name(), "glass");
        let custom = theme_tokens_for_name("my-custom-theme");
        assert_eq!(custom.name(), "my-custom-theme");
        assert_eq!(
            custom.hex(TokenId::BgBase),
            theme("midnight").hex(TokenId::BgBase)
        );
        assert_eq!(theme_tokens_for_name("").name(), "midnight");

        let fp_paper = theme_fingerprint(&theme("paper"), "paper");
        assert_eq!(fp_paper, theme_fingerprint(&theme("paper"), "paper"));
        assert_ne!(fp_paper, theme_fingerprint(&theme("midnight"), "midnight"));
        assert_ne!(fp_paper, theme_fingerprint(&theme("paper"), "paper2"));
        let mut changed = theme("paper");
        changed.override_rgb(TokenId::AccentPrimary, [1, 2, 3]);
        assert_ne!(fp_paper, theme_fingerprint(&changed, "paper"));
    }
}
