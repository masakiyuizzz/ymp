//! Theme system: semantic colour tokens (design 3.4 / 3.5 / 8.1 / 8.2) plus the
//! legacy 8-colour Theme still consumed by the current UI.
//!
//! - 35 semantic tokens (the tables in design 3.4.1 / 3.4.2 and the 10.2 quick
//!   list; the 3.4 prose says "34", the tables list 35).
//! - Every token carries a 24-bit value, an ANSI-256 fallback index and an
//!   ANSI-16 semantic fallback (design 3.4.3).
//! - Built-in themes: midnight, paper, glass, amber.
//! - User themes: ~/.config/ym/ymp/themes/<name>.toml (a user file wins over a
//!   built-in of the same name); unknown keys warn with line numbers, missing
//!   tokens fall back to the built-in theme of the same base, bad values are
//!   reported and the caller falls back (theme loading never exits).
#![allow(dead_code)]

use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use ratatui::style::Color;
use toml_edit::{DocumentMut, ImDocument, Item, TableLike};

// ---------------------------------------------------------------------------
// Legacy 8-colour theme (kept source-compatible with ui.rs / app.rs)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Theme {
    pub accent: Color,
    pub accent2: Color,
    /// secondary text: artist, album, stats
    pub muted: Color,
    /// tertiary text: numbers, durations, hints - still has to be readable
    pub dim: Color,
    /// rules, progress track, subtle fills
    pub faint: Color,
    /// outer frame
    pub border: Color,
    pub text: Color,
    pub sel_bg: Color,
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            accent: Color::Rgb(0xE9, 0xB4, 0x6A),
            accent2: Color::Rgb(0x7F, 0xD1, 0xC4),
            muted: Color::Rgb(0xBE, 0xC8, 0xD7),
            dim: Color::Rgb(0x93, 0x9E, 0xB0),
            faint: Color::Rgb(0x4E, 0x57, 0x66),
            border: Color::Rgb(0x7C, 0x87, 0x99),
            text: Color::Reset,
            sel_bg: Color::Rgb(0x27, 0x2C, 0x38),
        }
    }

    pub fn light() -> Self {
        Self {
            accent: Color::Rgb(0xA8, 0x62, 0x00),
            accent2: Color::Rgb(0x0E, 0x7A, 0x8C),
            muted: Color::Rgb(0x3F, 0x47, 0x53),
            dim: Color::Rgb(0x5C, 0x64, 0x71),
            faint: Color::Rgb(0xC2, 0xC8, 0xD1),
            border: Color::Rgb(0x9A, 0xA2, 0xAE),
            text: Color::Reset,
            sel_bg: Color::Rgb(0xE8, 0xEA, 0xEF),
        }
    }

    pub fn from_light(light: bool) -> Self {
        if light {
            Self::light()
        } else {
            Self::dark()
        }
    }

    /// Bridge for the new UI: derive the legacy 8 colours from tokens.
    pub fn from_tokens(tokens: &ThemeTokens, depth: ColorDepth) -> Self {
        let c = |id: TokenId| tokens.ratatui(id, depth).unwrap_or(Color::Reset);
        Self {
            accent: c(TokenId::AccentPrimary),
            accent2: c(TokenId::AccentSecondary),
            muted: c(TokenId::TextSecondary),
            dim: c(TokenId::TextMuted),
            faint: c(TokenId::BorderSubtle),
            border: c(TokenId::BorderStrong),
            text: c(TokenId::TextPrimary),
            sel_bg: c(TokenId::BgSelection),
        }
    }
}

// ---------------------------------------------------------------------------
// Colour depth
// ---------------------------------------------------------------------------

/// Colour capability of the output (design 3.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    /// 24-bit hex.
    Truecolor,
    /// xterm 256-colour index.
    Ansi256,
    /// ANSI 16 semantic colours.
    Ansi16,
    /// No colour at all (NO_COLOR / plain text).
    None,
}

impl ColorDepth {
    /// Depth from environment variables only. NO_COLOR is deliberately not
    /// handled here: the CLI / TUI render layer owns that decision.
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let term = lookup("TERM").unwrap_or_default().to_ascii_lowercase();
        let colorterm = lookup("COLORTERM").unwrap_or_default().to_ascii_lowercase();
        if term == "dumb" {
            return Self::Ansi16;
        }
        if colorterm.contains("truecolor") || colorterm.contains("24bit") {
            return Self::Truecolor;
        }
        if term.contains("direct") {
            return Self::Truecolor;
        }
        if term.contains("256color") {
            return Self::Ansi256;
        }
        Self::Ansi16
    }

    pub fn from_env() -> Self {
        Self::from_env_lookup(|name| std::env::var(name).ok())
    }
}

/// ANSI 16-colour fallback (design 3.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ansi16 {
    Default,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightMagenta,
    BrightCyan,
    BrightWhite,
}

impl Ansi16 {
    /// SGR parameter for foreground / background use.
    pub fn code(self, fg: bool) -> u8 {
        let base: u8 = if fg { 30 } else { 40 };
        match self {
            Self::Default => base + 9,
            Self::Black => base,
            Self::Red => base + 1,
            Self::Green => base + 2,
            Self::Yellow => base + 3,
            Self::Blue => base + 4,
            Self::Magenta => base + 5,
            Self::Cyan => base + 6,
            Self::White => base + 7,
            Self::BrightBlack => base + 60,
            Self::BrightRed => base + 61,
            Self::BrightGreen => base + 62,
            Self::BrightYellow => base + 63,
            Self::BrightBlue => base + 64,
            Self::BrightMagenta => base + 65,
            Self::BrightCyan => base + 66,
            Self::BrightWhite => base + 67,
        }
    }
}

/// One token colour: 24-bit value (None = do not draw), 256 index and the
/// ANSI-16 semantic fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenColor {
    pub hex: Option<[u8; 3]>,
    pub ansi256: u8,
    pub ansi16: Ansi16,
}

impl TokenColor {
    pub const fn new(hex: [u8; 3], ansi256: u8, ansi16: Ansi16) -> Self {
        Self {
            hex: Some(hex),
            ansi256,
            ansi16,
        }
    }

    /// Hex given as a 0xRRGGBB integer plus the documented 256 index.
    pub const fn rgb(rgb: u32, ansi256: u8, ansi16: Ansi16) -> Self {
        Self {
            hex: Some([
                ((rgb >> 16) & 0xff) as u8,
                ((rgb >> 8) & 0xff) as u8,
                (rgb & 0xff) as u8,
            ]),
            ansi256,
            ansi16,
        }
    }

    /// "none": the token is not painted at all (used for bg.base).
    pub const fn none(ansi16: Ansi16) -> Self {
        Self {
            hex: None,
            ansi256: 0,
            ansi16,
        }
    }

    pub fn is_none(&self) -> bool {
        self.hex.is_none()
    }

    /// ratatui colour for a depth; None means "do not paint".
    pub fn to_ratatui(self, depth: ColorDepth) -> Option<Color> {
        match (depth, self.hex) {
            (ColorDepth::None, _) | (_, None) => None,
            (ColorDepth::Truecolor, Some([r, g, b])) => Some(Color::Rgb(r, g, b)),
            (ColorDepth::Ansi256, Some(_)) => Some(Color::Indexed(self.ansi256)),
            (ColorDepth::Ansi16, Some(_)) => Some(match self.ansi16 {
                Ansi16::Default => Color::Reset,
                Ansi16::Black => Color::Black,
                Ansi16::Red => Color::Red,
                Ansi16::Green => Color::Green,
                Ansi16::Yellow => Color::Yellow,
                Ansi16::Blue => Color::Blue,
                Ansi16::Magenta => Color::Magenta,
                Ansi16::Cyan => Color::Cyan,
                Ansi16::White => Color::Gray,
                Ansi16::BrightBlack => Color::DarkGray,
                Ansi16::BrightRed => Color::LightRed,
                Ansi16::BrightGreen => Color::LightGreen,
                Ansi16::BrightYellow => Color::LightYellow,
                Ansi16::BrightBlue => Color::LightBlue,
                Ansi16::BrightMagenta => Color::LightMagenta,
                Ansi16::BrightCyan => Color::LightCyan,
                Ansi16::BrightWhite => Color::White,
            }),
        }
    }

    /// SGR sequence for CLI rendering; None means "emit no colour".
    pub fn sgr(self, depth: ColorDepth, fg: bool) -> Option<String> {
        match (depth, self.hex) {
            (ColorDepth::None, _) | (_, None) => None,
            (ColorDepth::Truecolor, Some([r, g, b])) => Some(format!(
                "\x1b[{};2;{r};{g};{b}m",
                if fg { 38 } else { 48 }
            )),
            (ColorDepth::Ansi256, Some(_)) => Some(format!(
                "\x1b[{};5;{}m",
                if fg { 38 } else { 48 },
                self.ansi256
            )),
            (ColorDepth::Ansi16, Some(_)) => Some(format!("\x1b[{}m", self.ansi16.code(fg))),
        }
    }
}

/// Nearest xterm-256 index for an RGB triple (used for theme overrides that
/// the design does not tabulate).
pub fn nearest_ansi256(rgb: [u8; 3]) -> u8 {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    const SYSTEM: [[u8; 3]; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    let dist = |a: [u8; 3], b: [u8; 3]| -> i64 {
        let dr = a[0] as i64 - b[0] as i64;
        let dg = a[1] as i64 - b[1] as i64;
        let db = a[2] as i64 - b[2] as i64;
        dr * dr + dg * dg + db * db
    };
    let mut best = 0u8;
    let mut best_d = i64::MAX;
    for (index, candidate) in SYSTEM.iter().enumerate() {
        let d = dist(rgb, *candidate);
        if d < best_d {
            best_d = d;
            best = index as u8;
        }
    }
    for (ri, r) in CUBE.iter().enumerate() {
        for (gi, g) in CUBE.iter().enumerate() {
            for (bi, b) in CUBE.iter().enumerate() {
                let d = dist(rgb, [*r, *g, *b]);
                if d < best_d {
                    best_d = d;
                    best = 16 + (ri * 36 + gi * 6 + bi) as u8;
                }
            }
        }
    }
    for i in 0..24u8 {
        let level = 8 + 10 * i;
        let d = dist(rgb, [level, level, level]);
        if d < best_d {
            best_d = d;
            best = 232 + i;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Token identity
// ---------------------------------------------------------------------------

/// Semantic colour token (design 3.4 / 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TokenId {
    BgBase,
    BgSurface,
    BgElevated,
    BgScrim,
    BgSelection,
    TextPrimary,
    TextSecondary,
    TextMuted,
    TextInverse,
    AccentPrimary,
    AccentSecondary,
    AccentTertiary,
    StatePlaying,
    StateSelected,
    StateFocus,
    StateDanger,
    StateWarning,
    StateSuccess,
    StateInfo,
    BorderSubtle,
    BorderStrong,
    BorderFocus,
    SpectrumLow,
    SpectrumMid,
    SpectrumHigh,
    SpectrumPeak,
    LyricsCurrent,
    LyricsPast,
    LyricsFuture,
    ProgressPlayed,
    ProgressTrack,
    ProgressHead,
    ProgressTick,
    HintKey,
    HintLabel,
}

/// Number of semantic tokens.
pub const TOKEN_COUNT: usize = 35;

impl TokenId {
    pub const ALL: [TokenId; TOKEN_COUNT] = [
        TokenId::BgBase,
        TokenId::BgSurface,
        TokenId::BgElevated,
        TokenId::BgScrim,
        TokenId::BgSelection,
        TokenId::TextPrimary,
        TokenId::TextSecondary,
        TokenId::TextMuted,
        TokenId::TextInverse,
        TokenId::AccentPrimary,
        TokenId::AccentSecondary,
        TokenId::AccentTertiary,
        TokenId::StatePlaying,
        TokenId::StateSelected,
        TokenId::StateFocus,
        TokenId::StateDanger,
        TokenId::StateWarning,
        TokenId::StateSuccess,
        TokenId::StateInfo,
        TokenId::BorderSubtle,
        TokenId::BorderStrong,
        TokenId::BorderFocus,
        TokenId::SpectrumLow,
        TokenId::SpectrumMid,
        TokenId::SpectrumHigh,
        TokenId::SpectrumPeak,
        TokenId::LyricsCurrent,
        TokenId::LyricsPast,
        TokenId::LyricsFuture,
        TokenId::ProgressPlayed,
        TokenId::ProgressTrack,
        TokenId::ProgressHead,
        TokenId::ProgressTick,
        TokenId::HintKey,
        TokenId::HintLabel,
    ];

    /// Dotted token name, e.g. "bg.surface".
    pub fn as_str(self) -> &'static str {
        match self {
            TokenId::BgBase => "bg.base",
            TokenId::BgSurface => "bg.surface",
            TokenId::BgElevated => "bg.elevated",
            TokenId::BgScrim => "bg.scrim",
            TokenId::BgSelection => "bg.selection",
            TokenId::TextPrimary => "text.primary",
            TokenId::TextSecondary => "text.secondary",
            TokenId::TextMuted => "text.muted",
            TokenId::TextInverse => "text.inverse",
            TokenId::AccentPrimary => "accent.primary",
            TokenId::AccentSecondary => "accent.secondary",
            TokenId::AccentTertiary => "accent.tertiary",
            TokenId::StatePlaying => "state.playing",
            TokenId::StateSelected => "state.selected",
            TokenId::StateFocus => "state.focus",
            TokenId::StateDanger => "state.danger",
            TokenId::StateWarning => "state.warning",
            TokenId::StateSuccess => "state.success",
            TokenId::StateInfo => "state.info",
            TokenId::BorderSubtle => "border.subtle",
            TokenId::BorderStrong => "border.strong",
            TokenId::BorderFocus => "border.focus",
            TokenId::SpectrumLow => "spectrum.low",
            TokenId::SpectrumMid => "spectrum.mid",
            TokenId::SpectrumHigh => "spectrum.high",
            TokenId::SpectrumPeak => "spectrum.peak",
            TokenId::LyricsCurrent => "lyrics.current",
            TokenId::LyricsPast => "lyrics.past",
            TokenId::LyricsFuture => "lyrics.future",
            TokenId::ProgressPlayed => "progress.played",
            TokenId::ProgressTrack => "progress.track",
            TokenId::ProgressHead => "progress.head",
            TokenId::ProgressTick => "progress.tick",
            TokenId::HintKey => "hint.key",
            TokenId::HintLabel => "hint.label",
        }
    }

    /// TOML group (bg, text, ...).
    pub fn group(self) -> &'static str {
        match self {
            TokenId::BgBase
            | TokenId::BgSurface
            | TokenId::BgElevated
            | TokenId::BgScrim
            | TokenId::BgSelection => "bg",
            TokenId::TextPrimary
            | TokenId::TextSecondary
            | TokenId::TextMuted
            | TokenId::TextInverse => "text",
            TokenId::AccentPrimary
            | TokenId::AccentSecondary
            | TokenId::AccentTertiary => "accent",
            TokenId::StatePlaying
            | TokenId::StateSelected
            | TokenId::StateFocus
            | TokenId::StateDanger
            | TokenId::StateWarning
            | TokenId::StateSuccess
            | TokenId::StateInfo => "state",
            TokenId::BorderSubtle
            | TokenId::BorderStrong
            | TokenId::BorderFocus => "border",
            TokenId::SpectrumLow
            | TokenId::SpectrumMid
            | TokenId::SpectrumHigh
            | TokenId::SpectrumPeak => "spectrum",
            TokenId::LyricsCurrent
            | TokenId::LyricsPast
            | TokenId::LyricsFuture => "lyrics",
            TokenId::ProgressPlayed
            | TokenId::ProgressTrack
            | TokenId::ProgressHead
            | TokenId::ProgressTick => "progress",
            TokenId::HintKey | TokenId::HintLabel => "hint",
        }
    }

    /// Key inside the group table.
    pub fn key(self) -> &'static str {
        match self {
            TokenId::BgBase => "base",
            TokenId::BgSurface => "surface",
            TokenId::BgElevated => "elevated",
            TokenId::BgScrim => "scrim",
            TokenId::BgSelection => "selection",
            TokenId::TextPrimary => "primary",
            TokenId::TextSecondary => "secondary",
            TokenId::TextMuted => "muted",
            TokenId::TextInverse => "inverse",
            TokenId::AccentPrimary => "primary",
            TokenId::AccentSecondary => "secondary",
            TokenId::AccentTertiary => "tertiary",
            TokenId::StatePlaying => "playing",
            TokenId::StateSelected => "selected",
            TokenId::StateFocus => "focus",
            TokenId::StateDanger => "danger",
            TokenId::StateWarning => "warning",
            TokenId::StateSuccess => "success",
            TokenId::StateInfo => "info",
            TokenId::BorderSubtle => "subtle",
            TokenId::BorderStrong => "strong",
            TokenId::BorderFocus => "focus",
            TokenId::SpectrumLow => "low",
            TokenId::SpectrumMid => "mid",
            TokenId::SpectrumHigh => "high",
            TokenId::SpectrumPeak => "peak",
            TokenId::LyricsCurrent => "current",
            TokenId::LyricsPast => "past",
            TokenId::LyricsFuture => "future",
            TokenId::ProgressPlayed => "played",
            TokenId::ProgressTrack => "track",
            TokenId::ProgressHead => "head",
            TokenId::ProgressTick => "tick",
            TokenId::HintKey => "key",
            TokenId::HintLabel => "label",
        }
    }

    /// Index into a ThemeTokens colour array.
    pub fn index(self) -> usize {
        match self {
            TokenId::BgBase => 0,
            TokenId::BgSurface => 1,
            TokenId::BgElevated => 2,
            TokenId::BgScrim => 3,
            TokenId::BgSelection => 4,
            TokenId::TextPrimary => 5,
            TokenId::TextSecondary => 6,
            TokenId::TextMuted => 7,
            TokenId::TextInverse => 8,
            TokenId::AccentPrimary => 9,
            TokenId::AccentSecondary => 10,
            TokenId::AccentTertiary => 11,
            TokenId::StatePlaying => 12,
            TokenId::StateSelected => 13,
            TokenId::StateFocus => 14,
            TokenId::StateDanger => 15,
            TokenId::StateWarning => 16,
            TokenId::StateSuccess => 17,
            TokenId::StateInfo => 18,
            TokenId::BorderSubtle => 19,
            TokenId::BorderStrong => 20,
            TokenId::BorderFocus => 21,
            TokenId::SpectrumLow => 22,
            TokenId::SpectrumMid => 23,
            TokenId::SpectrumHigh => 24,
            TokenId::SpectrumPeak => 25,
            TokenId::LyricsCurrent => 26,
            TokenId::LyricsPast => 27,
            TokenId::LyricsFuture => 28,
            TokenId::ProgressPlayed => 29,
            TokenId::ProgressTrack => 30,
            TokenId::ProgressHead => 31,
            TokenId::ProgressTick => 32,
            TokenId::HintKey => 33,
            TokenId::HintLabel => 34,
        }
    }

    pub fn parse(name: &str) -> Option<TokenId> {
        let wanted = name.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|id| id.as_str() == wanted)
    }
}

/// Declared light/dark attribute of a theme (design 1.3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeBase {
    Dark,
    Light,
}

impl ThemeBase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }

    /// Built-in theme used to fill tokens a user theme does not override.
    pub fn builtin(self) -> ThemeTokens {
        match self {
            Self::Dark => builtin_midnight(),
            Self::Light => builtin_paper(),
        }
    }

    fn builtin_for_terminal(terminal_is_light: bool) -> ThemeTokens {
        if terminal_is_light {
            builtin_paper()
        } else {
            builtin_midnight()
        }
    }
}

impl fmt::Display for ThemeBase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Token set
// ---------------------------------------------------------------------------

/// A complete set of semantic tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct ThemeTokens {
    name: String,
    base: ThemeBase,
    colors: [TokenColor; TOKEN_COUNT],
}

impl ThemeTokens {
    pub fn new(name: impl Into<String>, base: ThemeBase) -> Self {
        Self {
            name: name.into(),
            base,
            colors: [TokenColor::none(Ansi16::Default); TOKEN_COUNT],
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn base(&self) -> ThemeBase {
        self.base
    }

    pub fn set_name(&mut self, name: impl Into<String>) {
        self.name = name.into();
    }

    pub fn set_base(&mut self, base: ThemeBase) {
        self.base = base;
    }

    pub fn get(&self, id: TokenId) -> TokenColor {
        self.colors[id.index()]
    }

    pub fn set(&mut self, id: TokenId, color: TokenColor) {
        self.colors[id.index()] = color;
    }

    /// Override with a hex value; the 256 index is recomputed and the ANSI-16
    /// semantic fallback of the inherited token is kept.
    pub fn override_rgb(&mut self, id: TokenId, rgb: [u8; 3]) {
        let inherited = self.get(id);
        self.set(
            id,
            TokenColor {
                hex: Some(rgb),
                ansi256: nearest_ansi256(rgb),
                ansi16: inherited.ansi16,
            },
        );
    }

    /// Override with "none" (token not painted).
    pub fn override_none(&mut self, id: TokenId) {
        let inherited = self.get(id);
        self.set(
            id,
            TokenColor {
                hex: None,
                ansi256: inherited.ansi256,
                ansi16: inherited.ansi16,
            },
        );
    }

    pub fn hex(&self, id: TokenId) -> Option<[u8; 3]> {
        self.get(id).hex
    }

    /// ratatui colour for a token at a given depth (None = do not paint).
    pub fn ratatui(&self, id: TokenId, depth: ColorDepth) -> Option<Color> {
        self.get(id).to_ratatui(depth)
    }

    /// SGR sequence for CLI rendering (None = emit no colour).
    pub fn sgr(&self, id: TokenId, depth: ColorDepth, fg: bool) -> Option<String> {
        self.get(id).sgr(depth, fg)
    }

    pub fn iter(&self) -> impl Iterator<Item = (TokenId, TokenColor)> + '_ {
        TokenId::ALL.iter().copied().map(|id| (id, self.get(id)))
    }
}

// ---------------------------------------------------------------------------
// Built-in themes (design 3.4.1, 3.4.2, 3.5, 8.2)
// ---------------------------------------------------------------------------

/// Names of the built-in themes.
pub const BUILTIN_THEMES: [&str; 4] = ["midnight", "paper", "glass", "amber"];

/// Default theme name for v0.0.3 (warm paper, matching [`crate::config::Config`]).
pub const DEFAULT_THEME: &str = "paper";

/// Built-in theme by name.
pub fn builtin(name: &str) -> Option<ThemeTokens> {
    match name {
        "midnight" => Some(builtin_midnight()),
        "paper" => Some(builtin_paper()),
        "glass" => Some(builtin_glass()),
        "amber" => Some(builtin_amber()),
        _ => None,
    }
}

fn builtin_midnight() -> ThemeTokens {
    use Ansi16::*;
    let mut t = ThemeTokens::new("midnight", ThemeBase::Dark);
    t.set(TokenId::BgBase, TokenColor::rgb(0x1A1B26, 234, Default));
    t.set(TokenId::BgSurface, TokenColor::rgb(0x1F2335, 235, Default));
    t.set(TokenId::BgElevated, TokenColor::rgb(0x292E42, 236, Default));
    t.set(TokenId::BgScrim, TokenColor::rgb(0x16161E, 234, Default));
    t.set(TokenId::BgSelection, TokenColor::rgb(0x2B3247, 237, Default));
    t.set(TokenId::TextPrimary, TokenColor::rgb(0xC0CAF5, 153, White));
    t.set(TokenId::TextSecondary, TokenColor::rgb(0xA9B1D6, 146, White));
    t.set(TokenId::TextMuted, TokenColor::rgb(0x9AA5CE, 110, BrightBlack));
    t.set(TokenId::TextInverse, TokenColor::rgb(0x16161E, 234, Black));
    t.set(TokenId::AccentPrimary, TokenColor::rgb(0x7AA2F7, 111, Blue));
    t.set(TokenId::AccentSecondary, TokenColor::rgb(0x7DCFFF, 117, Cyan));
    t.set(TokenId::AccentTertiary, TokenColor::rgb(0xBB9AF7, 141, Magenta));
    t.set(TokenId::StatePlaying, TokenColor::rgb(0x7DCFFF, 117, Cyan));
    t.set(TokenId::StateSelected, TokenColor::rgb(0x2B3247, 237, Default));
    t.set(TokenId::StateFocus, TokenColor::rgb(0x7AA2F7, 111, Blue));
    t.set(TokenId::StateDanger, TokenColor::rgb(0xF7768E, 210, Red));
    t.set(TokenId::StateWarning, TokenColor::rgb(0xE0AF68, 179, Yellow));
    t.set(TokenId::StateSuccess, TokenColor::rgb(0x9ECE6A, 149, Green));
    t.set(TokenId::StateInfo, TokenColor::rgb(0x7AA2F7, 111, Blue));
    t.set(TokenId::BorderSubtle, TokenColor::rgb(0x454C6C, 240, BrightBlack));
    t.set(TokenId::BorderStrong, TokenColor::rgb(0x747DA6, 103, BrightBlack));
    t.set(TokenId::BorderFocus, TokenColor::rgb(0x7AA2F7, 111, Blue));
    t.set(TokenId::SpectrumLow, TokenColor::rgb(0x3D59A1, 61, BrightBlack));
    t.set(TokenId::SpectrumMid, TokenColor::rgb(0x7AA2F7, 111, Cyan));
    t.set(TokenId::SpectrumHigh, TokenColor::rgb(0xBB9AF7, 141, Blue));
    t.set(TokenId::SpectrumPeak, TokenColor::rgb(0xC0CAF5, 153, White));
    t.set(TokenId::LyricsCurrent, TokenColor::rgb(0xFFFFFF, 15, White));
    t.set(TokenId::LyricsPast, TokenColor::rgb(0x7A82A6, 103, BrightBlack));
    t.set(TokenId::LyricsFuture, TokenColor::rgb(0xA9B1D6, 146, White));
    t.set(TokenId::ProgressPlayed, TokenColor::rgb(0x7AA2F7, 111, Blue));
    t.set(TokenId::ProgressTrack, TokenColor::rgb(0x454C6C, 240, BrightBlack));
    t.set(TokenId::ProgressHead, TokenColor::rgb(0x7DCFFF, 117, Cyan));
    t.set(TokenId::ProgressTick, TokenColor::rgb(0x747DA6, 103, BrightBlack));
    t.set(TokenId::HintKey, TokenColor::rgb(0x7DCFFF, 117, Cyan));
    t.set(TokenId::HintLabel, TokenColor::rgb(0x9AA5CE, 110, BrightBlack));
    t
}

fn builtin_paper() -> ThemeTokens {
    use Ansi16::*;
    let mut t = ThemeTokens::new("paper", ThemeBase::Light);
    // Paint the warm paper base explicitly so the default theme stays readable
    // on dark terminals (glass remains the transparent-terminal theme).
    t.set(TokenId::BgBase, TokenColor::rgb(0xFBF1C7, 230, Default));
    t.set(TokenId::BgSurface, TokenColor::rgb(0xFBF1C7, 230, Default));
    t.set(TokenId::BgElevated, TokenColor::rgb(0xF2E5BC, 223, Default));
    t.set(TokenId::BgScrim, TokenColor::rgb(0xEBDBB2, 187, Default));
    t.set(TokenId::BgSelection, TokenColor::rgb(0xE9DAB5, 187, Default));
    t.set(TokenId::TextPrimary, TokenColor::rgb(0x282828, 235, Black));
    t.set(TokenId::TextSecondary, TokenColor::rgb(0x3C3836, 237, Black));
    t.set(TokenId::TextMuted, TokenColor::rgb(0x51483F, 238, BrightBlack));
    t.set(TokenId::TextInverse, TokenColor::rgb(0xFBF1C7, 230, White));
    t.set(TokenId::AccentPrimary, TokenColor::rgb(0xA53500, 130, Yellow));
    t.set(TokenId::AccentSecondary, TokenColor::rgb(0x076678, 24, Cyan));
    t.set(TokenId::AccentTertiary, TokenColor::rgb(0x8F3F71, 95, Magenta));
    t.set(TokenId::StatePlaying, TokenColor::rgb(0x9D0006, 124, Red));
    t.set(TokenId::StateSelected, TokenColor::rgb(0xE9DAB5, 187, Default));
    t.set(TokenId::StateFocus, TokenColor::rgb(0xA53500, 130, Yellow));
    t.set(TokenId::StateDanger, TokenColor::rgb(0x9D0006, 124, Red));
    t.set(TokenId::StateWarning, TokenColor::rgb(0x8A5200, 94, Yellow));
    t.set(TokenId::StateSuccess, TokenColor::rgb(0x2F6B4A, 239, Green));
    t.set(TokenId::StateInfo, TokenColor::rgb(0x076678, 24, Cyan));
    t.set(TokenId::BorderSubtle, TokenColor::rgb(0xBDAE93, 144, BrightBlack));
    t.set(TokenId::BorderStrong, TokenColor::rgb(0x7C6F64, 242, BrightBlack));
    t.set(TokenId::BorderFocus, TokenColor::rgb(0xA53500, 130, Yellow));
    t.set(TokenId::SpectrumLow, TokenColor::rgb(0x7A9A6A, 101, BrightBlack));
    t.set(TokenId::SpectrumMid, TokenColor::rgb(0x076678, 24, Cyan));
    t.set(TokenId::SpectrumHigh, TokenColor::rgb(0xA53500, 130, Yellow));
    t.set(TokenId::SpectrumPeak, TokenColor::rgb(0x282828, 235, Black));
    t.set(TokenId::LyricsCurrent, TokenColor::rgb(0x1D2021, 234, Black));
    t.set(TokenId::LyricsPast, TokenColor::rgb(0x7C6F64, 242, BrightBlack));
    t.set(TokenId::LyricsFuture, TokenColor::rgb(0x3C3836, 237, Black));
    t.set(TokenId::ProgressPlayed, TokenColor::rgb(0xA53500, 130, Yellow));
    t.set(TokenId::ProgressTrack, TokenColor::rgb(0xBDAE93, 144, BrightBlack));
    t.set(TokenId::ProgressHead, TokenColor::rgb(0xA53500, 130, Yellow));
    t.set(TokenId::ProgressTick, TokenColor::rgb(0xA89984, 138, BrightBlack));
    t.set(TokenId::HintKey, TokenColor::rgb(0x076678, 24, Cyan));
    t.set(TokenId::HintLabel, TokenColor::rgb(0x51483F, 238, BrightBlack));
    t
}

fn builtin_glass() -> ThemeTokens {
    // Transparent-friendly (bg.base = none): Rosé Pine inspired rose / foam / iris.
    use Ansi16::*;
    let mut t = ThemeTokens::new("glass", ThemeBase::Dark);
    t.set(TokenId::BgBase, TokenColor::none(Default));
    t.set(TokenId::BgSurface, TokenColor::rgb(0x1F1D2E, 235, Default));
    t.set(TokenId::BgElevated, TokenColor::rgb(0x26233A, 236, Default));
    t.set(TokenId::BgScrim, TokenColor::rgb(0x191724, 234, Default));
    t.set(TokenId::BgSelection, TokenColor::rgb(0x39364D, 237, Default));
    t.set(TokenId::TextPrimary, TokenColor::rgb(0xE0DEF4, 189, White));
    t.set(TokenId::TextSecondary, TokenColor::rgb(0xBEBAD8, 146, White));
    t.set(TokenId::TextMuted, TokenColor::rgb(0xAAA5C4, 146, BrightBlack));
    t.set(TokenId::TextInverse, TokenColor::rgb(0x191724, 234, Black));
    t.set(TokenId::AccentPrimary, TokenColor::rgb(0xEBBCBA, 181, Magenta));
    t.set(TokenId::AccentSecondary, TokenColor::rgb(0xC4A7E7, 182, Magenta));
    t.set(TokenId::AccentTertiary, TokenColor::rgb(0x9CCFD8, 152, Cyan));
    t.set(TokenId::StatePlaying, TokenColor::rgb(0xF6C177, 216, Yellow));
    t.set(TokenId::StateSelected, TokenColor::rgb(0x39364D, 237, Default));
    t.set(TokenId::StateFocus, TokenColor::rgb(0xEBBCBA, 181, Magenta));
    t.set(TokenId::StateDanger, TokenColor::rgb(0xF28FA8, 211, Red));
    t.set(TokenId::StateWarning, TokenColor::rgb(0xF6C177, 216, Yellow));
    t.set(TokenId::StateSuccess, TokenColor::rgb(0xA9D4A0, 151, Green));
    t.set(TokenId::StateInfo, TokenColor::rgb(0x9CCFD8, 152, Cyan));
    t.set(TokenId::BorderSubtle, TokenColor::rgb(0x4A4760, 239, BrightBlack));
    t.set(TokenId::BorderStrong, TokenColor::rgb(0x74708C, 243, BrightBlack));
    t.set(TokenId::BorderFocus, TokenColor::rgb(0xEBBCBA, 181, Magenta));
    t.set(TokenId::SpectrumLow, TokenColor::rgb(0x6E6A86, 60, BrightBlack));
    t.set(TokenId::SpectrumMid, TokenColor::rgb(0xC4A7E7, 182, Magenta));
    t.set(TokenId::SpectrumHigh, TokenColor::rgb(0xEBBCBA, 181, Magenta));
    t.set(TokenId::SpectrumPeak, TokenColor::rgb(0xF6F2FF, 15, White));
    t.set(TokenId::LyricsCurrent, TokenColor::rgb(0xFFFFFF, 15, White));
    t.set(TokenId::LyricsPast, TokenColor::rgb(0x908CAA, 103, BrightBlack));
    t.set(TokenId::LyricsFuture, TokenColor::rgb(0xE0DEF4, 189, White));
    t.set(TokenId::ProgressPlayed, TokenColor::rgb(0xEBBCBA, 181, Magenta));
    t.set(TokenId::ProgressTrack, TokenColor::rgb(0x4A4760, 239, BrightBlack));
    t.set(TokenId::ProgressHead, TokenColor::rgb(0xF6C177, 216, Yellow));
    t.set(TokenId::ProgressTick, TokenColor::rgb(0x74708C, 243, BrightBlack));
    t.set(TokenId::HintKey, TokenColor::rgb(0xC4A7E7, 182, Magenta));
    t.set(TokenId::HintLabel, TokenColor::rgb(0xB0ACC9, 146, BrightBlack));
    t
}

fn builtin_amber() -> ThemeTokens {
    // Warm amber CRT monochrome.
    use Ansi16::*;
    let mut t = ThemeTokens::new("amber", ThemeBase::Dark);
    t.set(TokenId::BgBase, TokenColor::rgb(0x100D08, 232, Default));
    t.set(TokenId::BgSurface, TokenColor::rgb(0x1A150D, 233, Default));
    t.set(TokenId::BgElevated, TokenColor::rgb(0x241D12, 234, Default));
    t.set(TokenId::BgScrim, TokenColor::rgb(0x0A0805, 232, Default));
    t.set(TokenId::BgSelection, TokenColor::rgb(0x3A2E1A, 236, Default));
    t.set(TokenId::TextPrimary, TokenColor::rgb(0xFFE3B3, 223, White));
    t.set(TokenId::TextSecondary, TokenColor::rgb(0xD9B47C, 180, White));
    t.set(TokenId::TextMuted, TokenColor::rgb(0xB39364, 137, BrightBlack));
    t.set(TokenId::TextInverse, TokenColor::rgb(0x1A1308, 233, Black));
    t.set(TokenId::AccentPrimary, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::AccentSecondary, TokenColor::rgb(0xF0A35A, 215, Yellow));
    t.set(TokenId::AccentTertiary, TokenColor::rgb(0xFFD28A, 222, Yellow));
    t.set(TokenId::StatePlaying, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::StateSelected, TokenColor::rgb(0x3A2E1A, 236, Default));
    t.set(TokenId::StateFocus, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::StateDanger, TokenColor::rgb(0xFF7A6B, 209, Red));
    t.set(TokenId::StateWarning, TokenColor::rgb(0xFFD166, 221, Yellow));
    t.set(TokenId::StateSuccess, TokenColor::rgb(0xD6B878, 180, Green));
    t.set(TokenId::StateInfo, TokenColor::rgb(0xF5B56B, 215, Blue));
    t.set(TokenId::BorderSubtle, TokenColor::rgb(0x5A472A, 238, BrightBlack));
    t.set(TokenId::BorderStrong, TokenColor::rgb(0x8A6A3C, 95, BrightBlack));
    t.set(TokenId::BorderFocus, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::SpectrumLow, TokenColor::rgb(0x9A6B30, 95, BrightBlack));
    t.set(TokenId::SpectrumMid, TokenColor::rgb(0xD69A48, 173, Yellow));
    t.set(TokenId::SpectrumHigh, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::SpectrumPeak, TokenColor::rgb(0xFFE3B3, 223, White));
    t.set(TokenId::LyricsCurrent, TokenColor::rgb(0xFFF2DA, 230, White));
    t.set(TokenId::LyricsPast, TokenColor::rgb(0xA88658, 137, BrightBlack));
    t.set(TokenId::LyricsFuture, TokenColor::rgb(0xD9B47C, 180, White));
    t.set(TokenId::ProgressPlayed, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::ProgressTrack, TokenColor::rgb(0x5A472A, 238, BrightBlack));
    t.set(TokenId::ProgressHead, TokenColor::rgb(0xFFB454, 215, Yellow));
    t.set(TokenId::ProgressTick, TokenColor::rgb(0x6B5230, 239, BrightBlack));
    t.set(TokenId::HintKey, TokenColor::rgb(0xF0A35A, 215, Yellow));
    t.set(TokenId::HintLabel, TokenColor::rgb(0xC4A273, 179, BrightBlack));
    t
}

// ---------------------------------------------------------------------------
// Theme files (design 3.5)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Theme background image
// ---------------------------------------------------------------------------

/// How the background image is fitted into the terminal canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackgroundFit {
    /// Fill the canvas, cropping the overflow (default).
    Cover,
    /// Fit inside the canvas, keeping transparency around it.
    Contain,
    /// Stretch to the canvas dimensions (aspect ratio may change).
    Stretch,
    /// Draw at the source pixel size, centred.
    Center,
}

impl BackgroundFit {
    pub const ALL: [Self; 4] = [Self::Cover, Self::Contain, Self::Stretch, Self::Center];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Contain => "contain",
            Self::Stretch => "stretch",
            Self::Center => "center",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "cover" => Some(Self::Cover),
            "contain" => Some(Self::Contain),
            "stretch" => Some(Self::Stretch),
            "center" => Some(Self::Center),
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

impl Default for BackgroundFit {
    fn default() -> Self {
        Self::Cover
    }
}

impl fmt::Display for BackgroundFit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Background section of a user theme file (raw strings, before path
/// resolution). `x`/`y` are -100..=100 percent offsets where 0 is centred,
/// -100 aligns the leading edge and +100 the trailing edge.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundSpec {
    pub image: String,
    pub fit: BackgroundFit,
    pub scale: f32,
    pub x: f32,
    pub y: f32,
    /// Optional darkening applied while transcoding (0.0 = original).
    pub dim: f32,
}

impl BackgroundSpec {
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            fit: BackgroundFit::Cover,
            scale: 1.0,
            x: 0.0,
            y: 0.0,
            dim: 0.0,
        }
    }
}

/// Background with its image path resolved and validated against the disk.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedBackground {
    pub path: PathBuf,
    pub fit: BackgroundFit,
    pub scale: f32,
    pub x: f32,
    pub y: f32,
    pub dim: f32,
}

fn position_offsets(position: &str) -> Option<(f32, f32)> {
    match position.trim() {
        "center" => Some((0.0, 0.0)),
        "top" => Some((0.0, -100.0)),
        "bottom" => Some((0.0, 100.0)),
        "left" => Some((-100.0, 0.0)),
        "right" => Some((100.0, 0.0)),
        "top-left" => Some((-100.0, -100.0)),
        "top-right" => Some((100.0, -100.0)),
        "bottom-left" => Some((-100.0, 100.0)),
        "bottom-right" => Some((100.0, 100.0)),
        "custom" => Some((0.0, 0.0)),
        _ => None,
    }
}

pub const BACKGROUND_POSITIONS: &str =
    "center | top | bottom | left | right | top-left | top-right | bottom-left | bottom-right | custom";
pub const BACKGROUND_SCALE_MIN: f32 = 0.1;
pub const BACKGROUND_SCALE_MAX: f32 = 10.0;
pub const BACKGROUND_DIM_MIN: f32 = 0.0;
pub const BACKGROUND_DIM_MAX: f32 = 1.0;

/// Expand a leading `~/` (or a bare `~`) against `home`. Relative and
/// absolute paths are returned unchanged.
pub fn expand_home_path(raw: &str, home: Option<&Path>) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        if let Some(home) = home {
            return home.to_path_buf();
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Resolve `background_image`:
/// - absolute paths and `~/` are used directly;
/// - relative paths are looked up in `backgrounds_dir` first, then relative to
///   the current directory; if neither exists the `backgrounds_dir` candidate
///   is returned so the warning names the place the user should drop the file.
pub fn resolve_background_path(image: &str, backgrounds_dir: &Path, home: Option<&Path>) -> PathBuf {
    let expanded = expand_home_path(image, home);
    if expanded.is_absolute() {
        return expanded;
    }
    let candidate = backgrounds_dir.join(&expanded);
    if candidate.is_file() {
        return candidate;
    }
    if expanded.is_file() {
        return expanded;
    }
    candidate
}

/// Resolve and check a background spec. A missing image is an ordinary error
/// string (the caller warns once and disables the background; it never exits).
pub fn resolve_background(
    spec: &BackgroundSpec,
    backgrounds_dir: &Path,
    home: Option<&Path>,
) -> Result<ResolvedBackground, String> {
    let path = resolve_background_path(&spec.image, backgrounds_dir, home);
    if !path.is_file() {
        return Err(format!(
            "background image {:?} not found (resolved to {}); background image disabled",
            spec.image,
            path.display()
        ));
    }
    Ok(ResolvedBackground {
        path,
        fit: spec.fit,
        scale: spec.scale,
        x: spec.x,
        y: spec.y,
        dim: spec.dim,
    })
}

/// Non-fatal problem in a theme file (unknown key, ignored alpha, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeWarning {
    pub file: String,
    pub line: usize,
    pub key: String,
    pub message: String,
}

impl fmt::Display for ThemeWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: warning: {}: {}",
            self.file, self.line, self.key, self.message
        )
    }
}

/// Fatal problem in a theme file (bad TOML, bad value, bad base).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeError {
    pub file: String,
    pub line: usize,
    pub key: Option<String>,
    pub message: String,
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(key) => write!(f, "{}:{}: {}: {}", self.file, self.line, key, self.message),
            None => write!(f, "{}:{}: {}", self.file, self.line, self.message),
        }
    }
}

impl std::error::Error for ThemeError {}

/// Parsed theme file: metadata plus the tokens it overrides.
#[derive(Debug, Clone, PartialEq)]
pub struct ThemeFile {
    pub name: String,
    pub base: ThemeBase,
    pub author: Option<String>,
    pub overrides: Vec<(TokenId, TokenColor)>,
    pub warnings: Vec<ThemeWarning>,
    /// Optional background image configuration (top-level background_* keys).
    pub background: Option<BackgroundSpec>,
}

impl ThemeFile {
    /// Apply the overrides on top of the built-in theme of the same base.
    pub fn apply(&self, name: &str) -> ThemeTokens {
        let mut tokens = self.base.builtin();
        tokens.set_name(name);
        for (id, color) in &self.overrides {
            tokens.set(*id, *color);
        }
        tokens
    }
}

fn line_of(text: &str, span: Option<&Range<usize>>) -> usize {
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

/// Parse a hex / hex-with-alpha / "none" token value. The bool reports whether
/// an alpha channel was present (and therefore ignored).
fn parse_token_value(raw: &str) -> Result<(Option<[u8; 3]>, bool), String> {
    let value = raw.trim();
    if value.eq_ignore_ascii_case("none") {
        return Ok((None, false));
    }
    let allowed = "allowed: \"#RRGGBB\", \"#RRGGBBAA\" or \"none\"";
    let Some(hex) = value.strip_prefix('#') else {
        return Err(format!("invalid value {raw:?}; {allowed}"));
    };
    if !(hex.len() == 6 || hex.len() == 8) || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("invalid value {raw:?}; {allowed}"));
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
    Ok((Some([byte(0), byte(2), byte(4)]), hex.len() == 8))
}

/// Parse a theme file body. Unknown keys warn (with line numbers); bad values
/// and a bad base are errors.
pub fn parse_theme_toml(text: &str, file: &str) -> Result<ThemeFile, ThemeError> {
    let doc: ImDocument<&str> = ImDocument::parse(text).map_err(|e: toml_edit::TomlError| ThemeError {
        file: file.to_string(),
        line: line_of(text, e.span().as_ref()),
        key: None,
        message: format!("invalid TOML: {}", e.message()),
    })?;

    let mut warnings: Vec<ThemeWarning> = Vec::new();
    let mut name = String::new();
    let mut base = ThemeBase::Dark;
    let mut author: Option<String> = None;
    let mut overrides: Vec<(TokenId, TokenColor)> = Vec::new();

    // Background fields (top-level keys).
    let mut bg_image: Option<String> = None;
    let mut bg_image_line = 1usize;
    let mut bg_fit: Option<BackgroundFit> = None;
    let mut bg_scale: Option<f32> = None;
    let mut bg_position: Option<(f32, f32)> = None;
    let mut bg_x: Option<f32> = None;
    let mut bg_y: Option<f32> = None;
    let mut bg_dim: Option<f32> = None;
    let mut bg_other_seen = false;
    let mut bg_first_line = 1usize;

    let root = doc.as_table();
    for (table_name, item) in root.iter() {
        let span = span_of(root, table_name, item);
        let line = line_of(text, span.as_ref());
        if table_name == "meta" {
            let Some(table) = item.as_table_like() else {
                return Err(ThemeError {
                    file: file.to_string(),
                    line,
                    key: Some("meta".to_string()),
                    message: format!("expected table, found {}", item.type_name()),
                });
            };
            for (key, value) in table.iter() {
                let key_span = span_of(table, key, value);
                let key_line = line_of(text, key_span.as_ref());
                let dotted = format!("meta.{key}");
                let text_value = match key {
                    "name" | "base" | "author" => match value.as_str() {
                        Some(v) => Some(v.to_string()),
                        None => {
                            return Err(ThemeError {
                                file: file.to_string(),
                                line: key_line,
                                key: Some(dotted),
                                message: format!(
                                    "expected string, found {}",
                                    value.type_name()
                                ),
                            })
                        }
                    },
                    _ => None,
                };
                match (key, text_value) {
                    ("name", Some(v)) => name = v,
                    ("author", Some(v)) => author = Some(v),
                    ("base", Some(v)) => {
                        base = ThemeBase::parse(&v).ok_or_else(|| ThemeError {
                            file: file.to_string(),
                            line: key_line,
                            key: Some(dotted),
                            message: format!("invalid value {v:?}; allowed: dark | light"),
                        })?
                    }
                    (other, _) => warnings.push(ThemeWarning {
                        file: file.to_string(),
                        line: key_line,
                        key: format!("meta.{other}"),
                        message: "unknown key (ignored)".to_string(),
                    }),
                }
            }
            continue;
        }

        let is_background = matches!(
            table_name,
            "background_image"
                | "background_fit"
                | "background_scale"
                | "background_position"
                | "background_x"
                | "background_y"
                | "background_dim"
        );
        if is_background {
            let err = |message: String| ThemeError {
                file: file.to_string(),
                line,
                key: Some(table_name.to_string()),
                message,
            };
            let number = |label: &str| -> Result<f32, ThemeError> {
                let value = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|v| v as f64))
                    .ok_or_else(|| {
                        err(format!(
                            "expected a number for {label}, found {}",
                            item.type_name()
                        ))
                    })?;
                if !value.is_finite() {
                    return Err(err(format!("invalid value for {label}; must be finite")));
                }
                Ok(value as f32)
            };
            match table_name {
                "background_image" => {
                    let Some(value) = item.as_str() else {
                        return Err(err(format!(
                            "expected a string, found {}",
                            item.type_name()
                        )));
                    };
                    bg_image = Some(value.to_string());
                    bg_image_line = line;
                }
                "background_fit" => {
                    let Some(value) = item.as_str() else {
                        return Err(err(format!(
                            "expected a string, found {}",
                            item.type_name()
                        )));
                    };
                    bg_fit = Some(BackgroundFit::parse(value).ok_or_else(|| {
                        err(format!(
                            "invalid value {value:?}; allowed: cover | contain | stretch | center"
                        ))
                    })?);
                    bg_other_seen = true;
                    if bg_first_line == 1 {
                        bg_first_line = line;
                    }
                }
                "background_scale" => {
                    let value = number("background_scale")?;
                    if !(BACKGROUND_SCALE_MIN..=BACKGROUND_SCALE_MAX).contains(&value) {
                        return Err(err(format!(
                            "invalid value {value}; allowed: {BACKGROUND_SCALE_MIN}..={BACKGROUND_SCALE_MAX}"
                        )));
                    }
                    bg_scale = Some(value);
                    bg_other_seen = true;
                    if bg_first_line == 1 {
                        bg_first_line = line;
                    }
                }
                "background_position" => {
                    let Some(value) = item.as_str() else {
                        return Err(err(format!(
                            "expected a string, found {}",
                            item.type_name()
                        )));
                    };
                    bg_position = Some(position_offsets(value).ok_or_else(|| {
                        err(format!(
                            "invalid value {value:?}; allowed: {BACKGROUND_POSITIONS}"
                        ))
                    })?);
                    bg_other_seen = true;
                    if bg_first_line == 1 {
                        bg_first_line = line;
                    }
                }
                "background_x" | "background_y" => {
                    let value = number(&table_name)?;
                    if !(-100.0..=100.0).contains(&value) {
                        return Err(err(format!(
                            "invalid value {value}; allowed: -100..=100 (percent)"
                        )));
                    }
                    if table_name == "background_x" {
                        bg_x = Some(value);
                    } else {
                        bg_y = Some(value);
                    }
                    bg_other_seen = true;
                    if bg_first_line == 1 {
                        bg_first_line = line;
                    }
                }
                "background_dim" => {
                    let value = number("background_dim")?;
                    if !(BACKGROUND_DIM_MIN..=BACKGROUND_DIM_MAX).contains(&value) {
                        return Err(err(format!(
                            "invalid value {value}; allowed: {BACKGROUND_DIM_MIN}..={BACKGROUND_DIM_MAX}"
                        )));
                    }
                    bg_dim = Some(value);
                    bg_other_seen = true;
                    if bg_first_line == 1 {
                        bg_first_line = line;
                    }
                }
                _ => unreachable!(),
            }
            continue;
        }

        let is_group = TokenId::ALL.iter().any(|id| id.group() == table_name);
        if !is_group {
            warnings.push(ThemeWarning {
                file: file.to_string(),
                line,
                key: table_name.to_string(),
                message: "unknown key (ignored)".to_string(),
            });
            continue;
        }
        let Some(table) = item.as_table_like() else {
            return Err(ThemeError {
                file: file.to_string(),
                line,
                key: Some(table_name.to_string()),
                message: format!("expected table, found {}", item.type_name()),
            });
        };
        for (key, value) in table.iter() {
            let key_span = span_of(table, key, value);
            let key_line = line_of(text, key_span.as_ref());
            let dotted = format!("{table_name}.{key}");
            let Some(id) = TokenId::parse(&dotted) else {
                warnings.push(ThemeWarning {
                    file: file.to_string(),
                    line: key_line,
                    key: dotted,
                    message: "unknown key (ignored)".to_string(),
                });
                continue;
            };
            let Some(raw) = value.as_str() else {
                return Err(ThemeError {
                    file: file.to_string(),
                    line: key_line,
                    key: Some(dotted),
                    message: format!(
                        "expected a colour string, found {}",
                        value.type_name()
                    ),
                });
            };
            let (hex, had_alpha) = parse_token_value(raw).map_err(|message| ThemeError {
                file: file.to_string(),
                line: key_line,
                key: Some(dotted.clone()),
                message,
            })?;
            if had_alpha {
                warnings.push(ThemeWarning {
                    file: file.to_string(),
                    line: key_line,
                    key: dotted.clone(),
                    message: "alpha channel ignored (terminals have no alpha)".to_string(),
                });
            }
            // The ANSI-16 fallback stays semantic: inherit it from the built-in
            // theme of the declared base.
            let inherited = base.builtin().get(id);
            let color = match hex {
                Some(rgb) => TokenColor {
                    hex: Some(rgb),
                    ansi256: nearest_ansi256(rgb),
                    ansi16: inherited.ansi16,
                },
                None => TokenColor {
                    hex: None,
                    ansi256: inherited.ansi256,
                    ansi16: inherited.ansi16,
                },
            };
            overrides.push((id, color));
        }
    }

    let background = match bg_image.as_deref().map(str::trim) {
        Some(image) if !image.is_empty() => {
            let (px, py) = bg_position.unwrap_or((0.0, 0.0));
            Some(BackgroundSpec {
                image: image.to_string(),
                fit: bg_fit.unwrap_or(BackgroundFit::Cover),
                scale: bg_scale.unwrap_or(1.0),
                x: bg_x.unwrap_or(px),
                y: bg_y.unwrap_or(py),
                dim: bg_dim.unwrap_or(0.0),
            })
        }
        _ => {
            if bg_other_seen {
                warnings.push(ThemeWarning {
                    file: file.to_string(),
                    line: if bg_image.is_some() { bg_image_line } else { bg_first_line },
                    key: "background_image".to_string(),
                    message: "background_* keys ignored because background_image is not set"
                        .to_string(),
                });
            }
            None
        }
    };

    Ok(ThemeFile {
        name,
        base,
        author,
        overrides,
        warnings,
        background,
    })
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

/// Where the resolved theme came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeSource {
    /// One of the built-in themes.
    Builtin,
    /// themes/<name>.toml
    UserFile(PathBuf),
    /// The requested theme was missing/invalid; auto selection was used.
    AutoFallback,
}

/// Result of resolve: never fails, warnings explain every fallback.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub tokens: ThemeTokens,
    pub name: String,
    pub source: ThemeSource,
    pub warnings: Vec<String>,
    /// Optional background image configured by the resolved theme file.
    pub background: Option<BackgroundSpec>,
}

impl ResolvedTheme {
    /// True when the caller should tell the user about a fallback.
    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }
}

/// Persist a background configuration into `themes/<theme_name>.toml`.
///
/// Creates the user theme file when missing (with `[meta] base = "dark"|"light"`
/// and the `background_*` keys only; the built-in tokens of that base keep
/// filling every token not overridden). Existing user files keep their token
/// overrides and comments; only the background keys and missing meta base are
/// updated. `spec = None` removes every background_* key.
pub fn write_theme_background(
    themes_dir: &Path,
    theme_name: &str,
    base: ThemeBase,
    spec: Option<&BackgroundSpec>,
    position: &str,
) -> Result<PathBuf, String> {
    if !is_safe_theme_name(theme_name) {
        return Err(format!("invalid theme name {theme_name:?}"));
    }
    let path = themes_dir.join(format!("{theme_name}.toml"));
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let rendered = match existing {
        None => {
            let mut out = format!("# ymp user theme: {theme_name}\n");
            out.push_str(&render_background_keys(spec, position));
            out.push_str(&format!(
                "\n[meta]\nname = \"{}\"\nbase = \"{}\"\n",
                theme_name,
                base.as_str()
            ));
            out
        }
        Some(old) => {
            let mut doc: DocumentMut = old
                .parse()
                .map_err(|e: toml_edit::TomlError| format!("{}: invalid TOML: {}", path.display(), e.message()))?;
            // Keep the meta table at the end and root values before tables by
            // editing the parsed document in place.
            let root = doc.as_table_mut();
            if !root.contains_key("meta") {
                let mut table = toml_edit::Table::new();
                table.set_implicit(false);
                root.insert("meta", Item::Table(table));
            }
            if let Some(meta) = root.get_mut("meta").and_then(|item| item.as_table_mut()) {
                if !meta.contains_key("base") {
                    meta.insert("base", toml_edit::value(base.as_str()));
                }
                if !meta.contains_key("name") {
                    meta.insert("name", toml_edit::value(theme_name));
                }
            }
            const BG_KEYS: [&str; 7] = [
                "background_image",
                "background_fit",
                "background_scale",
                "background_position",
                "background_x",
                "background_y",
                "background_dim",
            ];
            for key in BG_KEYS {
                root.remove(key);
            }
            if let Some(spec) = spec {
                let root = doc.as_table_mut();
                root.insert("background_image", toml_edit::value(spec.image.as_str()));
                root.insert("background_fit", toml_edit::value(spec.fit.as_str()));
                root.insert("background_scale", toml_edit::value(num(spec.scale)));
                let pos = if position.trim().is_empty() { "center" } else { position.trim() };
                root.insert("background_position", toml_edit::value(pos));
                if pos == "custom" {
                    root.insert("background_x", toml_edit::value(num(spec.x)));
                    root.insert("background_y", toml_edit::value(num(spec.y)));
                }
                root.insert("background_dim", toml_edit::value(num(spec.dim)));
            }
            doc.to_string()
        }
    };
    // Validate before writing so a malformed edit never replaces a working file.
    let parsed = parse_theme_toml(&rendered, &path.to_string_lossy())
        .map_err(|e| format!("refusing to write invalid theme file: {e}"))?;
    let expected = spec.cloned().map(|mut s| {
        if position.trim() != "custom" {
            if let Some((x, y)) = position_offsets(position) {
                s.x = x;
                s.y = y;
            }
        }
        s
    });
    if parsed.background != expected {
        return Err(format!(
            "refusing to write theme file: background section did not round-trip ({})",
            path.display()
        ));
    }
    crate::config::write_atomic(&path, rendered.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

fn num(value: f32) -> f64 {
    fmt_float(value).parse::<f64>().unwrap_or(0.0)
}

fn fmt_float(value: f32) -> String {
    let rounded = ((value as f64) * 1000.0).round() / 1000.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        format!("{:.1}", rounded)
    } else {
        format!("{rounded}")
    }
}

fn render_background_keys(spec: Option<&BackgroundSpec>, position: &str) -> String {
    let Some(spec) = spec else {
        return String::new();
    };
    let pos = if position.trim().is_empty() { "center" } else { position.trim() };
    let mut out = String::new();
    let quoted = spec.image.replace('\\', "\\\\").replace('"', "\\\"");
    out.push_str(&format!("background_image = \"{quoted}\"\n"));
    out.push_str(&format!("background_fit = \"{}\"\n", spec.fit.as_str()));
    out.push_str(&format!("background_scale = {}\n", fmt_float(spec.scale)));
    out.push_str(&format!("background_position = \"{pos}\"\n"));
    if pos == "custom" {
        out.push_str(&format!("background_x = {}\n", fmt_float(spec.x)));
        out.push_str(&format!("background_y = {}\n", fmt_float(spec.y)));
    }
    out.push_str(&format!("background_dim = {}\n", fmt_float(spec.dim)));
    out
}

fn is_safe_theme_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn load_named(
    name: &str,
    themes_dir: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Option<(ThemeTokens, ThemeSource, Option<BackgroundSpec>)> {
    if !is_safe_theme_name(name) {
        warnings.push(format!(
            "theme name {name:?} is not a valid theme name; falling back to auto"
        ));
        return None;
    }
    if let Some(dir) = themes_dir {
        let path = dir.join(format!("{name}.toml"));
        if path.is_file() {
            let file_str = path.to_string_lossy().into_owned();
            match std::fs::read_to_string(&path) {
                Ok(text) => match parse_theme_toml(&text, &file_str) {
                    Ok(parsed) => {
                        for warning in &parsed.warnings {
                            warnings.push(warning.to_string());
                        }
                        let background = parsed.background.clone();
                        return Some((parsed.apply(name), ThemeSource::UserFile(path), background));
                    }
                    Err(error) => {
                        warnings.push(format!("{error}; falling back"));
                    }
                },
                Err(error) => {
                    warnings.push(format!("cannot read {file_str}: {error}; falling back"));
                }
            }
        }
    }
    builtin(name).map(|tokens| (tokens, ThemeSource::Builtin, None))
}

/// Resolve the effective theme (design 1.3 / 8.1).
///
/// - theme = "auto" (or empty) picks auto_light / auto_dark from the terminal
///   background.
/// - A named theme is loaded from themes_dir/<name>.toml first (a user file wins
///   over a built-in of the same name), then from the built-ins.
/// - A missing or invalid theme never fails: it warns and falls back to auto.
pub fn resolve(
    theme_name: &str,
    auto_dark: &str,
    auto_light: &str,
    terminal_is_light: bool,
    themes_dir: Option<&Path>,
) -> ResolvedTheme {
    let mut warnings: Vec<String> = Vec::new();
    let requested = theme_name.trim();
    let is_auto = requested.is_empty() || requested.eq_ignore_ascii_case("auto");
    let wanted = if is_auto {
        if terminal_is_light {
            auto_light
        } else {
            auto_dark
        }
    } else {
        requested
    };

    if let Some((tokens, source, background)) = load_named(wanted, themes_dir, &mut warnings) {
        return ResolvedTheme {
            name: wanted.to_string(),
            tokens,
            source,
            warnings,
            background,
        };
    }

    if is_auto {
        warnings.push(format!(
            "auto theme {wanted:?} not found; falling back to the built-in default"
        ));
    } else {
        warnings.push(format!(
            "theme {wanted:?} not found; falling back to auto selection"
        ));
    }
    let fallback = if terminal_is_light { "paper" } else { "midnight" };
    let (tokens, _, background) =
        load_named(fallback, themes_dir, &mut warnings).unwrap_or_else(|| {
            (
                ThemeBase::builtin_for_terminal(terminal_is_light),
                ThemeSource::Builtin,
                None,
            )
        });
    ResolvedTheme {
        name: fallback.to_string(),
        tokens,
        source: ThemeSource::AutoFallback,
        warnings,
        background,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_of(tokens: &ThemeTokens, id: TokenId) -> Option<u32> {
        tokens
            .hex(id)
            .map(|[r, g, b]| ((r as u32) << 16) | ((g as u32) << 8) | b as u32)
    }

    #[test]
    fn token_table_is_complete_and_addressable() {
        assert_eq!(TokenId::ALL.len(), TOKEN_COUNT);
        assert_eq!(TOKEN_COUNT, 35);
        let mut names: Vec<&str> = TokenId::ALL.iter().map(|id| id.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TOKEN_COUNT, "token names must be unique");
        for (index, id) in TokenId::ALL.iter().copied().enumerate() {
            assert_eq!(id.index(), index, "index must match ALL order");
            assert_eq!(TokenId::parse(id.as_str()), Some(id));
            assert_eq!(id.as_str(), format!("{}.{}", id.group(), id.key()));
        }
        assert_eq!(TokenId::parse("bg.nope"), None);
        assert_eq!(TokenId::parse(" text.primary "), Some(TokenId::TextPrimary));
    }

    #[test]
    fn builtin_midnight_matches_the_palette_table() {
        // Tokyo Night inspired: cool blue / cyan on deep navy.
        let t = builtin("midnight").unwrap();
        assert_eq!(t.base(), ThemeBase::Dark);
        for (id, hex) in [
            (TokenId::BgBase, 0x1A1B26),
            (TokenId::BgSurface, 0x1F2335),
            (TokenId::BgElevated, 0x292E42),
            (TokenId::BgScrim, 0x16161E),
            (TokenId::BgSelection, 0x2B3247),
            (TokenId::TextPrimary, 0xC0CAF5),
            (TokenId::TextSecondary, 0xA9B1D6),
            (TokenId::TextMuted, 0x9AA5CE),
            (TokenId::TextInverse, 0x16161E),
            (TokenId::AccentPrimary, 0x7AA2F7),
            (TokenId::AccentSecondary, 0x7DCFFF),
            (TokenId::AccentTertiary, 0xBB9AF7),
            (TokenId::StatePlaying, 0x7DCFFF),
            (TokenId::StateSelected, 0x2B3247),
            (TokenId::StateFocus, 0x7AA2F7),
            (TokenId::StateDanger, 0xF7768E),
            (TokenId::StateWarning, 0xE0AF68),
            (TokenId::StateSuccess, 0x9ECE6A),
            (TokenId::StateInfo, 0x7AA2F7),
            (TokenId::BorderSubtle, 0x454C6C),
            (TokenId::BorderStrong, 0x747DA6),
            (TokenId::BorderFocus, 0x7AA2F7),
            (TokenId::SpectrumLow, 0x3D59A1),
            (TokenId::SpectrumMid, 0x7AA2F7),
            (TokenId::SpectrumHigh, 0xBB9AF7),
            (TokenId::SpectrumPeak, 0xC0CAF5),
            (TokenId::LyricsCurrent, 0xFFFFFF),
            (TokenId::LyricsPast, 0x7A82A6),
            (TokenId::LyricsFuture, 0xA9B1D6),
            (TokenId::ProgressPlayed, 0x7AA2F7),
            (TokenId::ProgressTrack, 0x454C6C),
            (TokenId::ProgressHead, 0x7DCFFF),
            (TokenId::ProgressTick, 0x747DA6),
            (TokenId::HintKey, 0x7DCFFF),
            (TokenId::HintLabel, 0x9AA5CE),
        ] {
            assert_eq!(hex_of(&t, id), Some(hex), "{}", id.as_str());
            let rgb = t.hex(id).unwrap();
            assert_eq!(
                t.get(id).ansi256,
                crate::theme::nearest_ansi256(rgb),
                "{} ansi256 must be the nearest fallback",
                id.as_str()
            );
        }
    }

    #[test]
    fn builtin_paper_matches_the_palette_table() {
        // Gruvbox Light inspired warm paper.
        let t = builtin("paper").unwrap();
        assert_eq!(t.base(), ThemeBase::Light);
        assert_eq!(
            hex_of(&t, TokenId::BgBase),
            Some(0xFBF1C7),
            "paper paints a warm paper bg.base"
        );
        assert_eq!(
            t.ratatui(TokenId::BgBase, ColorDepth::Truecolor),
            Some(Color::Rgb(0xFB, 0xF1, 0xC7))
        );
        assert_eq!(
            t.get(TokenId::BgBase).ansi256,
            crate::theme::nearest_ansi256([0xFB, 0xF1, 0xC7])
        );
        for (id, hex) in [
            (TokenId::BgSurface, 0xFBF1C7),
            (TokenId::BgElevated, 0xF2E5BC),
            (TokenId::BgScrim, 0xEBDBB2),
            (TokenId::BgSelection, 0xE9DAB5),
            (TokenId::TextPrimary, 0x282828),
            (TokenId::TextSecondary, 0x3C3836),
            (TokenId::TextMuted, 0x51483F),
            (TokenId::TextInverse, 0xFBF1C7),
            (TokenId::AccentPrimary, 0xA53500),
            (TokenId::AccentSecondary, 0x076678),
            (TokenId::AccentTertiary, 0x8F3F71),
            (TokenId::StatePlaying, 0x9D0006),
            (TokenId::StateDanger, 0x9D0006),
            (TokenId::StateWarning, 0x8A5200),
            (TokenId::StateSuccess, 0x2F6B4A),
            (TokenId::StateInfo, 0x076678),
            (TokenId::BorderSubtle, 0xBDAE93),
            (TokenId::BorderStrong, 0x7C6F64),
            (TokenId::SpectrumLow, 0x7A9A6A),
            (TokenId::LyricsPast, 0x7C6F64),
            (TokenId::LyricsFuture, 0x3C3836),
            (TokenId::HintLabel, 0x51483F),
        ] {
            assert_eq!(hex_of(&t, id), Some(hex), "{}", id.as_str());
            let rgb = t.hex(id).unwrap();
            assert_eq!(t.get(id).ansi256, crate::theme::nearest_ansi256(rgb), "{}", id.as_str());
        }
        for (id, _) in t.iter() {
            if let Some(rgb) = t.hex(id) {
                assert_eq!(t.get(id).ansi256, crate::theme::nearest_ansi256(rgb), "{}", id.as_str());
            }
        }
    }

    #[test]
    fn glass_and_amber_are_distinct_palettes() {
        // glass: Rosé Pine inspired transparent-friendly palette (rose/foam/iris).
        let glass = builtin("glass").unwrap();
        assert!(glass.get(TokenId::BgBase).is_none());
        assert_eq!(hex_of(&glass, TokenId::BgSurface), Some(0x1F1D2E));
        assert_eq!(hex_of(&glass, TokenId::BgElevated), Some(0x26233A));
        assert_eq!(hex_of(&glass, TokenId::TextPrimary), Some(0xE0DEF4));
        assert_eq!(hex_of(&glass, TokenId::BorderStrong), Some(0x74708C));
        assert_eq!(hex_of(&glass, TokenId::BgSelection), Some(0x39364D));
        assert_eq!(hex_of(&glass, TokenId::AccentPrimary), Some(0xEBBCBA));
        assert_eq!(hex_of(&glass, TokenId::AccentSecondary), Some(0xC4A7E7));
        assert_eq!(hex_of(&glass, TokenId::AccentTertiary), Some(0x9CCFD8));
        assert_eq!(hex_of(&glass, TokenId::StateDanger), Some(0xF28FA8));
        assert_eq!(glass.get(TokenId::StateSelected), glass.get(TokenId::BgSelection));

        // amber: warm CRT monochrome.
        let amber = builtin("amber").unwrap();
        assert_eq!(hex_of(&amber, TokenId::BgBase), Some(0x100D08));
        assert_eq!(hex_of(&amber, TokenId::BgSurface), Some(0x1A150D));
        assert_eq!(hex_of(&amber, TokenId::AccentPrimary), Some(0xFFB454));
        assert_eq!(hex_of(&amber, TokenId::AccentSecondary), Some(0xF0A35A));
        assert_eq!(hex_of(&amber, TokenId::StateDanger), Some(0xFF7A6B));
        assert_eq!(hex_of(&amber, TokenId::SpectrumPeak), Some(0xFFE3B3));
        assert_eq!(hex_of(&amber, TokenId::BorderSubtle), Some(0x5A472A));
        assert_eq!(amber.get(TokenId::StateSelected), amber.get(TokenId::BgSelection));

        assert_eq!(BUILTIN_THEMES.len(), 4);
        assert!(builtin("nope").is_none());
        for name in BUILTIN_THEMES {
            let t = builtin(name).unwrap();
            for (id, _) in t.iter() {
                if let Some(rgb) = t.hex(id) {
                    assert_eq!(t.get(id).ansi256, crate::theme::nearest_ansi256(rgb), "{name} {}", id.as_str());
                }
            }
        }
    }

    #[test]
    fn midnight_and_glass_are_visually_distinct() {
        let midnight = builtin("midnight").unwrap();
        let glass = builtin("glass").unwrap();
        let diff = |a: TokenId, b: TokenId| -> u32 {
            let (x, y) = (rgb(&midnight, a), rgb(&glass, b));
            (0..3).map(|i| (x[i] as i32 - y[i] as i32).unsigned_abs()).sum()
        };
        assert!(diff(TokenId::AccentPrimary, TokenId::AccentPrimary) >= 200,
            "accent primary must differ clearly");
        assert!(diff(TokenId::AccentSecondary, TokenId::AccentSecondary) >= 100,
            "accent secondary must differ clearly: {}",
            diff(TokenId::AccentSecondary, TokenId::AccentSecondary));
        assert!(diff(TokenId::BgSurface, TokenId::BgSurface) >= 10,
            "surface tone must differ");
        assert_ne!(
            midnight.get(TokenId::StatePlaying),
            glass.get(TokenId::StatePlaying)
        );
        assert_ne!(
            midnight.get(TokenId::StateDanger),
            glass.get(TokenId::StateDanger)
        );
    }

    #[test]
    fn depth_fallbacks_map_to_256_and_16_colours() {
        let t = builtin("midnight").unwrap();
        assert_eq!(
            t.ratatui(TokenId::AccentPrimary, ColorDepth::Truecolor),
            Some(Color::Rgb(0x7A, 0xA2, 0xF7))
        );
        assert_eq!(
            t.ratatui(TokenId::AccentPrimary, ColorDepth::Ansi256),
            Some(Color::Indexed(111))
        );
        assert_eq!(
            t.ratatui(TokenId::AccentSecondary, ColorDepth::Ansi16),
            Some(Color::Cyan)
        );
        assert_eq!(
            t.ratatui(TokenId::AccentPrimary, ColorDepth::Ansi16),
            Some(Color::Blue)
        );
        assert_eq!(
            t.ratatui(TokenId::StateDanger, ColorDepth::Ansi16),
            Some(Color::Red)
        );
        assert_eq!(
            t.ratatui(TokenId::StateSuccess, ColorDepth::Ansi16),
            Some(Color::Green)
        );
        assert_eq!(
            t.ratatui(TokenId::TextMuted, ColorDepth::Ansi16),
            Some(Color::DarkGray)
        );
        assert_eq!(t.ratatui(TokenId::AccentPrimary, ColorDepth::None), None);

        assert_eq!(
            t.sgr(TokenId::AccentPrimary, ColorDepth::Truecolor, true).unwrap(),
            "\x1b[38;2;122;162;247m"
        );
        assert_eq!(
            t.sgr(TokenId::AccentPrimary, ColorDepth::Ansi256, true).unwrap(),
            "\x1b[38;5;111m"        );
        assert_eq!(
            t.sgr(TokenId::AccentSecondary, ColorDepth::Ansi16, true).unwrap(),            "\x1b[36m"
        );
        assert_eq!(t.sgr(TokenId::AccentPrimary, ColorDepth::None, true), None);
        assert_eq!(            t.ratatui(TokenId::BgBase, ColorDepth::Ansi256),            Some(Color::Indexed(234))
        );
        assert_eq!(nearest_ansi256([0x7A, 0xA2, 0xF7]), 111);
        assert_eq!(nearest_ansi256([0x10, 0x12, 0x16]), 233);

        let lookup = |name: &str| -> Option<String> {
            match name {
                "TERM" => Some("xterm-256color".to_string()),
                _ => None,
            }
        };
        assert_eq!(ColorDepth::from_env_lookup(lookup), ColorDepth::Ansi256);
        let lookup = |name: &str| -> Option<String> {
            match name {
                "TERM" => Some("xterm-kitty".to_string()),
                "COLORTERM" => Some("truecolor".to_string()),
                _ => None,
            }
        };
        assert_eq!(ColorDepth::from_env_lookup(lookup), ColorDepth::Truecolor);
        let lookup = |name: &str| -> Option<String> {
            match name {
                "TERM" => Some("dumb".to_string()),
                _ => None,
            }
        };
        assert_eq!(ColorDepth::from_env_lookup(lookup), ColorDepth::Ansi16);
    }

    #[test]
    fn theme_file_overrides_missing_tokens_and_warns_on_unknown_keys() {
        let text = "[meta]\nname = \"mine\"\nbase = \"light\"\n\n[accent]\nprimary = \"#123456\"\nsecondary = \"#12345678\"\n\n[text]\nbogus = \"#000000\"\n\n[nonsense]\nfoo = 1\n";
        let parsed = parse_theme_toml(text, "/t/mine.toml").unwrap();
        assert_eq!(parsed.name, "mine");
        assert_eq!(parsed.base, ThemeBase::Light);
        assert_eq!(parsed.overrides.len(), 2);

        let tokens = parsed.apply("mine");
        assert_eq!(hex_of(&tokens, TokenId::AccentPrimary), Some(0x123456));
        assert_eq!(hex_of(&tokens, TokenId::AccentSecondary), Some(0x123456));
        assert_eq!(
            tokens.get(TokenId::TextPrimary),
            builtin("paper").unwrap().get(TokenId::TextPrimary)
        );
        assert_eq!(tokens.name(), "mine");
        assert_eq!(tokens.base(), ThemeBase::Light);

        let rendered: Vec<String> = parsed.warnings.iter().map(|w| w.to_string()).collect();
        assert_eq!(parsed.warnings.len(), 3, "{rendered:?}");
        // Warnings come in document order: accent.secondary (line 7) first,
        // then the unknown key inside [text] (line 10), then the unknown table
        // [nonsense] (line 12).
        assert!(
            rendered[0].contains("/t/mine.toml:7: warning: accent.secondary"),
            "{rendered:?}"
        );
        assert!(rendered[0].contains("alpha channel ignored"), "{rendered:?}");
        assert!(
            rendered[1].contains("/t/mine.toml:10: warning: text.bogus"),
            "{rendered:?}"
        );
        assert!(
            rendered[2].contains("/t/mine.toml:12: warning: nonsense"),
            "{rendered:?}"
        );
    }

    #[test]
    fn theme_file_none_value_and_bad_values() {
        let parsed = parse_theme_toml(
            "[meta]\nbase = \"dark\"\n[bg]\nbase = \"none\"\n",
            "t.toml",
        )
        .unwrap();
        let tokens = parsed.apply("x");
        assert!(tokens.get(TokenId::BgBase).is_none());

        let err = parse_theme_toml("[accent]\nprimary = \"red\"\n", "t.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some("accent.primary"));
        assert_eq!(err.line, 2);
        assert!(err.message.contains("#RRGGBB"), "{err}");

        let err = parse_theme_toml("[accent]\nprimary = 5\n", "t.toml").unwrap_err();
        assert!(err.message.contains("expected a colour string"), "{err}");

        let err = parse_theme_toml("[meta]\nbase = \"grey\"\n", "t.toml").unwrap_err();
        assert_eq!(err.key.as_deref(), Some("meta.base"));
        assert!(err.message.contains("dark | light"), "{err}");

        let err = parse_theme_toml("[accent\nprimary = \"#000000\"\n", "t.toml").unwrap_err();
        assert!(err.message.contains("invalid TOML"), "{err}");

        let err = parse_theme_toml("accent = 3\n", "t.toml").unwrap_err();
        assert!(err.message.contains("expected table"), "{err}");
    }

    #[test]
    fn resolve_auto_builtin_user_file_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path();

        let dark = resolve("auto", "midnight", "paper", false, Some(themes));
        assert_eq!(dark.name, "midnight");
        assert_eq!(dark.source, ThemeSource::Builtin);
        assert!(!dark.has_warnings());

        let light = resolve("auto", "midnight", "paper", true, Some(themes));
        assert_eq!(light.name, "paper");
        assert_eq!(light.tokens.base(), ThemeBase::Light);

        let custom = resolve("auto", "amber", "paper", false, Some(themes));
        assert_eq!(custom.name, "amber");

        std::fs::write(
            themes.join("midnight.toml"),
            "[meta]\nbase = \"dark\"\n[accent]\nprimary = \"#00FF00\"\n",
        )
        .unwrap();
        let user = resolve("midnight", "midnight", "paper", false, Some(themes));
        assert_eq!(
            user.source,
            ThemeSource::UserFile(themes.join("midnight.toml"))        );        assert_eq!(hex_of(&user.tokens, TokenId::AccentPrimary), Some(0x00FF00));        assert!(!user.has_warnings());        let missing = resolve("nope", "midnight", "paper", false, Some(themes));
        assert_eq!(missing.source, ThemeSource::AutoFallback);
        assert_eq!(missing.name, "midnight");
        assert!(missing.has_warnings());
        assert!(missing.warnings[0].contains("not found"), "{:?}", missing.warnings);

        std::fs::write(
            themes.join("broken.toml"),
            "[accent]\nprimary = \"nope\"\n",
        )
        .unwrap();
        let broken = resolve("broken", "midnight", "paper", false, Some(themes));
        assert!(broken.has_warnings());
        assert_eq!(broken.source, ThemeSource::AutoFallback);

        let traversal = resolve("../etc/passwd", "midnight", "paper", false, Some(themes));
        assert_eq!(traversal.source, ThemeSource::AutoFallback);
        assert!(traversal.has_warnings());

        // A missing auto target falls back to the built-in default for the
        // detected terminal background.
        let auto_missing = resolve("auto", "nope", "paper", false, Some(themes));
        assert_eq!(auto_missing.name, "midnight");
        assert_eq!(auto_missing.source, ThemeSource::AutoFallback);
        assert!(auto_missing.has_warnings());
        let auto_light_ok = resolve("auto", "nope", "paper", true, Some(themes));
        assert_eq!(auto_light_ok.name, "paper");
        assert_eq!(auto_light_ok.source, ThemeSource::Builtin);

        let no_dir = resolve("glass", "midnight", "paper", false, None);
        assert_eq!(no_dir.name, "glass");
        assert_eq!(no_dir.source, ThemeSource::Builtin);
    }

    #[test]
    fn legacy_theme_api_still_works_and_bridges_from_tokens() {
        let dark = Theme::dark();
        assert_eq!(dark.accent, Color::Rgb(0xE9, 0xB4, 0x6A));
        assert_eq!(Theme::from_light(true).accent, Theme::light().accent);
        assert_eq!(Theme::from_light(false).accent, Theme::dark().accent);        let bridged = Theme::from_tokens(&builtin("midnight").unwrap(), ColorDepth::Truecolor);
        assert_eq!(bridged.accent, Color::Rgb(0x7A, 0xA2, 0xF7));
        assert_eq!(bridged.accent2, Color::Rgb(0x7D, 0xCF, 0xFF));
        assert_eq!(bridged.sel_bg, Color::Rgb(0x2B, 0x32, 0x47));
        let plain = Theme::from_tokens(&builtin("midnight").unwrap(), ColorDepth::None);
        assert_eq!(plain.accent, Color::Reset);
    }

    fn theme_named(name: &str) -> ThemeTokens {
        builtin(name).expect("builtin theme")
    }

    fn rgb(tokens: &ThemeTokens, id: TokenId) -> [u8; 3] {
        tokens.hex(id).unwrap_or_else(|| panic!("{} has no hex", id.as_str()))
    }

    #[test]
    fn all_builtin_themes_meet_contrast_targets() {
        use crate::tui::style::contrast;
        for name in BUILTIN_THEMES {
            let t = theme_named(name);
            assert_eq!(
                t.get(TokenId::StateSelected),
                t.get(TokenId::BgSelection),
                "{name}: state.selected mirrors bg.selection"
            );
            let surface = rgb(&t, TokenId::BgSurface);
            let elevated = rgb(&t, TokenId::BgElevated);
            let selection = rgb(&t, TokenId::BgSelection);
            // glass keeps bg.base = "none" (terminal default): test its text
            // against the dark terminal background it is designed for. Every
            // other built-in theme (paper included) paints its own bg.base.
            let base = t.hex(TokenId::BgBase).unwrap_or([0x0B, 0x0D, 0x12]);

            for (label, bg) in [
                ("base", base),
                ("surface", surface),
                ("elevated", elevated),
                ("selection", selection),
            ] {
                for (fg_id, min) in [
                    (TokenId::TextPrimary, 7.0),
                    (TokenId::TextSecondary, 4.5),
                ] {
                    let ratio = contrast(rgb(&t, fg_id), bg);
                    assert!(
                        ratio >= min,
                        "{name}: {} on {label} = {ratio:.2} < {min}",
                        fg_id.as_str()
                    );
                }
                for fg_id in [
                    TokenId::AccentPrimary,
                    TokenId::AccentSecondary,
                    TokenId::StatePlaying,
                    TokenId::StateFocus,
                    TokenId::StateDanger,
                    TokenId::StateWarning,
                    TokenId::StateSuccess,
                    TokenId::StateInfo,
                    TokenId::HintKey,
                ] {
                    let ratio = contrast(rgb(&t, fg_id), bg);
                    assert!(
                        ratio >= 4.5,
                        "{name}: {} on {label} = {ratio:.2} < 4.5",
                        fg_id.as_str()
                    );
                }
            }

            for (label, bg) in [("base", base), ("surface", surface), ("elevated", elevated)] {
                for fg_id in [TokenId::TextMuted, TokenId::HintLabel] {
                    let ratio = contrast(rgb(&t, fg_id), bg);
                    assert!(
                        ratio >= 4.5,
                        "{name}: {} on {label} = {ratio:.2} < 4.5",
                        fg_id.as_str()
                    );
                }
                for fg_id in [TokenId::LyricsCurrent, TokenId::LyricsFuture] {
                    let ratio = contrast(rgb(&t, fg_id), bg);
                    assert!(
                        ratio >= 4.5,
                        "{name}: {} on {label} = {ratio:.2} < 4.5",
                        fg_id.as_str()
                    );
                }
                let past = contrast(rgb(&t, TokenId::LyricsPast), bg);
                assert!(past >= 3.0, "{name}: lyrics.past on {label} = {past:.2} < 3.0");
                let strong = contrast(rgb(&t, TokenId::BorderStrong), bg);
                assert!(strong >= 3.0, "{name}: border.strong on {label} = {strong:.2} < 3.0");
                let tick = contrast(rgb(&t, TokenId::ProgressTick), bg);
                assert!(tick >= 2.2, "{name}: progress.tick on {label} = {tick:.2} < 2.2");
            }
            for (label, bg) in [("base", base), ("surface", surface)] {
                let subtle = contrast(rgb(&t, TokenId::BorderSubtle), bg);
                assert!(subtle >= 1.8, "{name}: border.subtle on {label} = {subtle:.2} < 1.8");
                let track = contrast(rgb(&t, TokenId::ProgressTrack), bg);
                assert!(track >= 1.8, "{name}: progress.track on {label} = {track:.2} < 1.8");
            }

            for bg_id in [
                TokenId::AccentPrimary,
                TokenId::AccentSecondary,
                TokenId::StateDanger,
                TokenId::StateWarning,
                TokenId::StateSuccess,
                TokenId::StateInfo,
            ] {
                let ratio = contrast(rgb(&t, TokenId::TextInverse), rgb(&t, bg_id));
                assert!(
                    ratio >= 4.5,
                    "{name}: tag text.inverse on {} = {ratio:.2} < 4.5",
                    bg_id.as_str()
                );
            }
        }
    }

    #[test]
    fn background_fields_parse_with_defaults_and_presets() {
        let full = r#"
background_image = "night.png"
background_fit = "contain"
background_scale = 1.5
background_position = "custom"
background_x = 25
background_y = -50
background_dim = 0.25

[meta]
base = "dark"
"#;
        let parsed = parse_theme_toml(full, "t.toml").unwrap();
        assert_eq!(
            parsed.background,
            Some(BackgroundSpec {
                image: "night.png".to_string(),
                fit: BackgroundFit::Contain,
                scale: 1.5,
                x: 25.0,
                y: -50.0,
                dim: 0.25,
            })
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);

        let minimal = parse_theme_toml("background_image = \"~/wall.jpg\"\n", "t.toml").unwrap();
        assert_eq!(
            parsed.background.as_ref().map(|b| b.image.as_str()),
            Some("night.png")
        );
        assert_eq!(
            minimal.background,
            Some(BackgroundSpec::new("~/wall.jpg"))
        );
        assert_eq!(minimal.background.unwrap().fit, BackgroundFit::Cover);

        // Presets map to percent anchors; explicit x/y override one axis.
        let preset = parse_theme_toml(
            "background_image = \"a.png\"\nbackground_position = \"bottom-right\"\nbackground_y = 0\n",
            "t.toml",
        )
        .unwrap();
        let bg = preset.background.unwrap();
        assert_eq!((bg.x, bg.y), (100.0, 0.0));
        for (name, x, y) in [
            ("center", 0.0, 0.0),
            ("top", 0.0, -100.0),
            ("bottom", 0.0, 100.0),
            ("left", -100.0, 0.0),
            ("right", 100.0, 0.0),
            ("top-left", -100.0, -100.0),
            ("bottom-left", -100.0, 100.0),
        ] {
            let text = format!("background_image = \"a.png\"\nbackground_position = \"{name}\"\n");
            let parsed = parse_theme_toml(&text, "t.toml").unwrap();
            let bg = parsed.background.unwrap();
            assert_eq!((bg.x, bg.y), (x, y), "{name}");
        }
    }

    #[test]
    fn background_fields_validate_and_fall_back() {
        for (text, key, needle) in [
            ("background_fit = \"fill\"\n", "background_fit", "cover | contain | stretch | center"),
            ("background_image = \"a.png\"\nbackground_scale = 0.05\n", "background_scale", "0.1..=10"),
            ("background_image = \"a.png\"\nbackground_scale = 11\n", "background_scale", "0.1..=10"),
            ("background_image = \"a.png\"\nbackground_scale = true\n", "background_scale", "expected a number"),
            ("background_image = \"a.png\"\nbackground_position = \"middle\"\n", "background_position", "center | top"),
            ("background_image = \"a.png\"\nbackground_x = 120\n", "background_x", "-100..=100"),
            ("background_image = \"a.png\"\nbackground_dim = 1.5\n", "background_dim", "0..=1"),
            ("background_image = 5\n", "background_image", "expected a string"),
        ] {
            let err = parse_theme_toml(text, "t.toml").unwrap_err();
            assert_eq!(err.key.as_deref(), Some(key), "{text}");
            assert!(err.message.contains(needle), "{text}: {err}");
        }

        let warning = parse_theme_toml(
            "background_fit = \"contain\"\n[meta]\nbase = \"dark\"\n",
            "t.toml",
        )
        .unwrap();
        assert!(warning.background.is_none());
        assert_eq!(warning.warnings.len(), 1);
        assert!(warning.warnings[0].message.contains("background_image is not set"));

        let empty = parse_theme_toml("background_image = \"  \"\n", "t.toml").unwrap();
        assert!(empty.background.is_none());
        assert!(empty.warnings.is_empty());
    }

    #[test]
    fn background_paths_resolve_relative_tilde_and_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let backgrounds = dir.path().join("backgrounds");
        std::fs::create_dir_all(&backgrounds).unwrap();
        let rel = backgrounds.join("night.png");
        std::fs::write(&rel, b"png").unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("pics")).unwrap();
        std::fs::write(home.join("pics").join("sky.png"), b"png").unwrap();

        assert_eq!(
            resolve_background_path("night.png", &backgrounds, Some(&home)),
            rel
        );
        let abs = dir.path().join("abs.png");
        std::fs::write(&abs, b"png").unwrap();
        assert_eq!(
            resolve_background_path(abs.to_str().unwrap(), &backgrounds, Some(&home)),
            abs
        );
        assert_eq!(
            resolve_background_path("~/pics/sky.png", &backgrounds, Some(&home)),
            home.join("pics").join("sky.png")
        );
        // Relative misses fall back to the backgrounds dir candidate path.
        assert_eq!(
            resolve_background_path("missing.png", &backgrounds, Some(&home)),
            backgrounds.join("missing.png")
        );

        let spec = BackgroundSpec::new("night.png");
        let resolved = resolve_background(&spec, &backgrounds, Some(&home)).unwrap();
        assert_eq!(resolved.path, rel);
        assert_eq!(resolved.fit, BackgroundFit::Cover);
        let missing = resolve_background(&BackgroundSpec::new("missing.png"), &backgrounds, Some(&home))
            .unwrap_err();
        assert!(missing.contains("not found"), "{missing}");
    }

    #[test]
    fn resolve_carries_the_theme_background_with_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path().join("themes");
        std::fs::create_dir_all(&themes).unwrap();
        std::fs::write(
            themes.join("midnight.toml"),
            "background_image = \"night.png\"\nbackground_fit = \"cover\"\nbackground_scale = 2.0\n[meta]\nbase = \"dark\"\n[accent]\nprimary = \"#00FF00\"\n",
        )
        .unwrap();

        let resolved = resolve("midnight", "midnight", "paper", false, Some(&themes));
        let bg = resolved.background.expect("user theme background");
        assert_eq!(bg.image, "night.png");
        assert_eq!(bg.scale, 2.0);
        assert_eq!(hex_of(&resolved.tokens, TokenId::AccentPrimary), Some(0x00FF00));

        // auto picks the user dark theme and its background.
        let auto = resolve("auto", "midnight", "paper", false, Some(&themes));
        assert_eq!(auto.name, "midnight");
        assert!(auto.background.is_some());

        // Built-in themes (no user file) carry no background.
        let plain = resolve("auto", "midnight", "paper", false, None);
        assert!(plain.background.is_none());
        let glass = resolve("glass", "midnight", "paper", false, None);
        assert!(glass.background.is_none());
    }

    #[test]
    fn write_theme_background_creates_and_updates_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path().join("themes");
        let spec = BackgroundSpec {
            image: "night.png".to_string(),
            fit: BackgroundFit::Contain,
            scale: 1.5,
            x: 25.0,
            y: -50.0,
            dim: 0.25,
        };
        // Creating a file for a built-in theme writes only meta + background keys.
        let path = write_theme_background(&themes, "midnight", ThemeBase::Dark, Some(&spec), "custom").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("base = \"dark\""), "{text}");
        assert!(text.contains("background_image = \"night.png\""), "{text}");
        let parsed = parse_theme_toml(&text, "midnight.toml").unwrap();
        assert_eq!(parsed.background, Some(spec.clone()));
        assert_eq!(parsed.base, ThemeBase::Dark);
        // The user file now resolves with built-in tokens plus the background.
        let resolved = resolve("midnight", "midnight", "paper", false, Some(&themes));
        assert!(resolved.background.is_some());
        assert_eq!(resolved.tokens.hex(TokenId::AccentPrimary), Some([0x7A, 0xA2, 0xF7]));

        // Existing user files keep their token overrides and comments.
        std::fs::write(
            &path,
            "# my comments\n[meta]\nbase = \"dark\"\n[accent]\nprimary = \"#00FF00\" # keep\n",
        )
        .unwrap();
        let updated = BackgroundSpec {
            x: 100.0,
            y: 100.0,
            ..BackgroundSpec::new("sky.jpg")
        };
        write_theme_background(&themes, "midnight", ThemeBase::Dark, Some(&updated), "bottom-right").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my comments"), "{text}");
        assert!(text.contains("# keep"), "{text}");
        assert!(text.contains("primary = \"#00FF00\""), "{text}");
        let parsed = parse_theme_toml(&text, "midnight.toml").unwrap();
        assert_eq!(parsed.background, Some(updated));
        assert!(parsed.overrides.iter().any(|(id, _)| *id == TokenId::AccentPrimary));

        // Clearing removes every background key and keeps the rest intact.
        write_theme_background(&themes, "midnight", ThemeBase::Dark, None, "center").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("background_"), "{text}");
        assert!(text.contains("# keep"), "{text}");
        assert!(parse_theme_toml(&text, "midnight.toml").unwrap().background.is_none());
    }

    #[test]
    fn default_theme_paper_resolves_without_warnings_and_has_every_token() {
        assert_eq!(DEFAULT_THEME, "paper");
        assert!(BUILTIN_THEMES.contains(&DEFAULT_THEME));
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path().join("themes");
        for light in [false, true] {
            let resolved = resolve(DEFAULT_THEME, "midnight", "paper", light, Some(&themes));
            assert_eq!(resolved.name, "paper");
            assert_eq!(resolved.source, ThemeSource::Builtin);
            assert!(!resolved.has_warnings(), "{:?}", resolved.warnings);
            assert!(resolved.background.is_none());
            assert_eq!(resolved.tokens.name(), "paper");
            assert_eq!(resolved.tokens.base(), ThemeBase::Light);
            assert_eq!(resolved.tokens.iter().count(), TOKEN_COUNT);
        }
        // The UI consumes spectrum and background-adjacent tokens from tokens.
        let tokens = resolve(DEFAULT_THEME, "midnight", "paper", true, None).tokens;
        for id in [
            TokenId::BgSurface,
            TokenId::BgElevated,
            TokenId::BgScrim,
            TokenId::BgSelection,
            TokenId::TextPrimary,
            TokenId::AccentPrimary,
            TokenId::SpectrumLow,
            TokenId::SpectrumMid,
            TokenId::SpectrumHigh,
            TokenId::SpectrumPeak,
            TokenId::ProgressPlayed,
            TokenId::ProgressTrack,
            TokenId::ProgressHead,
            TokenId::ProgressTick,
            TokenId::HintKey,
            TokenId::HintLabel,
        ] {
            assert!(tokens.get(id).hex.is_some(), "{id:?} missing from paper");
        }
        // The default paper theme paints warm paper bg.base itself, so dark
        // terminals do not end up with dark ink on a dark background.
        assert_eq!(tokens.hex(TokenId::BgBase), Some([0xFB, 0xF1, 0xC7]));
        assert_eq!(
            tokens.ratatui(TokenId::BgBase, ColorDepth::Truecolor),
            Some(Color::Rgb(0xFB, 0xF1, 0xC7))
        );
    }

    #[test]
    fn background_fit_allowed_parse_and_display_round_trip() {
        assert_eq!(BackgroundFit::allowed(), "cover | contain | stretch | center");
        assert_eq!(BackgroundFit::ALL.len(), 4);
        for fit in BackgroundFit::ALL {
            assert_eq!(BackgroundFit::parse(fit.as_str()), Some(fit));
            assert_eq!(fit.to_string(), fit.as_str());
            assert_eq!(BackgroundFit::parse(&format!(" {} ", fit.as_str())), Some(fit));
        }
        assert_eq!(BackgroundFit::parse("fill"), None);
        assert_eq!(BackgroundFit::parse(""), None);
        assert_eq!(BackgroundFit::default(), BackgroundFit::Cover);
    }
}
