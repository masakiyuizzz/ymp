//! Palette and symbol tiers for the new TUI (design §3.2 / §3.4).

#![allow(dead_code)]

use ratatui::style::{Color, Modifier, Style};

use crate::config::IconSet;
use crate::theme::{ColorDepth, ThemeTokens, TokenId};

/// Resolved token palette. `paint = false` (NO_COLOR) keeps attributes and
/// symbols but drops every colour, exactly like the CLI renderer.
#[derive(Debug, Clone)]
pub struct Palette {
    tokens: ThemeTokens,
    depth: ColorDepth,
    paint: bool,
}

impl Palette {
    pub fn new(mut tokens: ThemeTokens, depth: ColorDepth, no_color: bool) -> Self {
        let depth = if no_color { ColorDepth::None } else { depth };
        if depth != ColorDepth::None {
            promote_muted(&mut tokens);
        }
        Self {
            tokens,
            depth,
            paint: !no_color,
        }
    }

    #[allow(dead_code)]
    pub fn tokens(&self) -> &ThemeTokens {
        &self.tokens
    }

    #[allow(dead_code)]
    pub fn depth(&self) -> ColorDepth {
        self.depth
    }

    pub fn paints(&self) -> bool {
        self.paint
    }

    /// Colour for a token; `None` means "do not paint".
    pub fn color(&self, id: TokenId) -> Option<Color> {
        if !self.paint {
            return None;
        }
        self.tokens.get(id).to_ratatui(self.depth)
    }

    pub fn fg(&self, id: TokenId) -> Style {
        match self.color(id) {
            Some(color) => Style::default().fg(color),
            None => Style::default(),
        }
    }

    pub fn bg(&self, id: TokenId) -> Style {
        match self.color(id) {
            Some(color) => Style::default().bg(color),
            None => Style::default(),
        }
    }

    /// Foreground + background in one style (background only when paintable).
    pub fn pair(&self, fg: TokenId, bg: TokenId) -> Style {
        let mut style = self.fg(fg);
        if let Some(color) = self.color(bg) {
            style = style.bg(color);
        }
        style
    }

    /// Reversed tag: semantic background, inverse text, bold (design §3.1).
    pub fn tag(&self, bg: TokenId) -> Style {
        let mut style = self.fg(TokenId::TextInverse);
        if let Some(color) = self.color(bg) {
            style = style.bg(color);
        }
        style.add_modifier(Modifier::BOLD)
    }

    /// Tag variant for NO_COLOR: brackets instead of reverse video.
    pub fn tag_text(&self, text: &str, _bg: TokenId) -> String {
        if self.paint {
            format!(" {text} ")
        } else {
            format!("[{text}]")
        }
    }
}

fn channel(value: u8) -> f32 {
    let v = value as f32 / 255.0;
    if v <= 0.03928 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance.
pub fn luminance(rgb: [u8; 3]) -> f32 {
    0.2126 * channel(rgb[0]) + 0.7152 * channel(rgb[1]) + 0.0722 * channel(rgb[2])
}

/// WCAG contrast ratio between two colours.
pub fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Design §3.4.3: when `text.muted` is below 3:1 against the panel
/// background, promote it to `text.secondary` for this process only.
fn promote_muted(tokens: &mut ThemeTokens) {
    let muted = tokens.get(TokenId::TextMuted);
    let Some(muted_hex) = muted.hex else {
        return;
    };
    let background = tokens
        .get(TokenId::BgSurface)
        .hex
        .or_else(|| tokens.get(TokenId::BgBase).hex)
        .or_else(|| tokens.get(TokenId::BgElevated).hex);
    let Some(bg) = background else {
        return;
    };
    if contrast(muted_hex, bg) >= 3.0 {
        return;
    }
    let secondary = tokens.get(TokenId::TextSecondary);
    if secondary.hex.is_some() {
        tokens.set(TokenId::TextMuted, secondary);
    }
}

/// Symbol tier after resolving `icons = auto` (design §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconTier {
    Unicode,
    Nerd,
    Ascii,
}

/// Every glyph the UI draws. The unicode tier never uses East-Asian
/// Ambiguous characters, so CJK locales keep the column grid intact.
#[derive(Debug, Clone, Copy)]
pub struct Glyphs {
    pub tier: IconTier,
}

impl Glyphs {
    pub fn resolve(set: IconSet, env_is_utf8: bool) -> Self {
        let tier = match set {
            IconSet::Unicode => IconTier::Unicode,
            IconSet::Nerd => IconTier::Nerd,
            IconSet::Ascii => IconTier::Ascii,
            IconSet::Auto => {
                if env_is_utf8 {
                    IconTier::Unicode
                } else {
                    IconTier::Ascii
                }
            }
        };
        Self { tier }
    }

    fn ascii(&self) -> bool {
        self.tier == IconTier::Ascii
    }

    pub fn focus_bar(&self) -> &'static str {
        if self.ascii() {
            "|"
        } else {
            "\u{258c}"
        }
    }

    pub fn hline(&self) -> &'static str {
        if self.ascii() {
            "-"
        } else {
            "\u{2500}"
        }
    }

    pub fn brand_bar(&self) -> &'static str {
        if self.ascii() {
            "|"
        } else {
            "\u{258c}"
        }
    }

    pub fn arrow_right(&self) -> &'static str {
        if self.ascii() {
            ">"
        } else {
            "\u{25b8}"
        }
    }

    pub fn menu_mark(&self) -> &'static str {
        if self.ascii() {
            "="
        } else {
            "\u{2261}"
        }
    }

    pub fn bullet(&self) -> &'static str {
        if self.ascii() {
            "*"
        } else {
            "\u{25cf}"
        }
    }

    pub fn check_mark(&self) -> &'static str {
        if self.ascii() {
            "v"
        } else {
            "\u{2713}"
        }
    }

    pub fn queue_expand(&self) -> &'static str {
        if self.ascii() {
            "^"
        } else {
            "\u{25b4}"
        }
    }

    pub fn queue_collapse(&self) -> &'static str {
        if self.ascii() {
            "v"
        } else {
            "\u{25be}"
        }
    }

    pub fn cycle_hint(&self) -> &'static str {
        if self.ascii() {
            "<>"
        } else {
            "\u{2039}/\u{203a}"
        }
    }

    pub fn vline(&self) -> &'static str {
        if self.ascii() {
            "|"
        } else {
            "\u{2502}"
        }
    }

    pub fn progress_played(&self) -> &'static str {
        if self.ascii() {
            "="
        } else {
            "\u{2501}"
        }
    }

    pub fn progress_track(&self) -> &'static str {
        if self.ascii() {
            "-"
        } else {
            "\u{2500}"
        }
    }

    pub fn progress_buffered(&self) -> &'static str {
        if self.ascii() {
            "."
        } else {
            "\u{2504}"
        }
    }

    pub fn progress_head(&self) -> &'static str {
        if self.ascii() {
            "|"
        } else {
            "\u{2588}"
        }
    }

    pub fn progress_head_paused(&self) -> &'static str {
        if self.ascii() {
            "|"
        } else {
            "\u{2593}"
        }
    }

    pub fn tick(&self) -> &'static str {
        if self.ascii() {
            "'"
        } else {
            "\u{2575}"
        }
    }

    pub fn vol_full(&self) -> &'static str {
        if self.ascii() {
            "#"
        } else {
            "\u{2588}"
        }
    }

    pub fn vol_empty(&self) -> &'static str {
        if self.ascii() {
            "."
        } else {
            "\u{2591}"
        }
    }

    /// 8-step spectrum bars (unicode) or 4-step ASCII columns.
    pub fn spectrum_levels(&self) -> &'static [&'static str] {
        if self.ascii() {
            &[".", ":", "!", "|"]
        } else {
            &[
                "\u{2581}", "\u{2582}", "\u{2583}", "\u{2584}", "\u{2585}", "\u{2586}",
                "\u{2587}", "\u{2588}",
            ]
        }
    }

    pub fn peak(&self) -> &'static str {
        if self.ascii() {
            "^"
        } else {
            "\u{2594}"
        }
    }

    pub fn shimmer(&self) -> &'static [&'static str] {
        if self.ascii() {
            &[".", "o", "O"]
        } else {
            &["\u{2591}", "\u{2592}", "\u{2593}"]
        }
    }

    pub fn modal_tl(&self) -> &'static str {
        if self.ascii() {
            "+"
        } else {
            "\u{256d}"
        }
    }

    pub fn modal_tr(&self) -> &'static str {
        if self.ascii() {
            "+"
        } else {
            "\u{256e}"
        }
    }

    pub fn modal_bl(&self) -> &'static str {
        if self.ascii() {
            "+"
        } else {
            "\u{2570}"
        }
    }

    pub fn modal_br(&self) -> &'static str {
        if self.ascii() {
            "+"
        } else {
            "\u{256f}"
        }
    }

    #[allow(dead_code)]
    pub fn modal_shadow(&self) -> &'static str {
        if self.ascii() {
            "="
        } else {
            "\u{2501}"
        }
    }

    pub fn group_open(&self) -> &'static str {
        "[-]"
    }

    #[allow(dead_code)]
    pub fn group_closed(&self) -> &'static str {
        "[+]"
    }

    /// Transport state marker. The unicode tier deliberately stays textual
    /// (lamp words) so no ambiguous-width glyph can break the grid.
    #[allow(dead_code)]
    pub fn transport_marker(&self, playing: bool, paused: bool) -> &'static str {
        match self.tier {
            IconTier::Nerd => {
                if playing {
                    "\u{f04b}"
                } else if paused {
                    "\u{f04c}"
                } else {
                    "\u{f04d}"
                }
            }
            _ => {
                if playing {
                    ">"
                } else if paused {
                    "="
                } else {
                    "-"
                }
            }
        }
    }
}
