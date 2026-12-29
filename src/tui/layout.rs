//! Responsive geometry for Cloud II (UI design §3.1, §8).
//!
//! Pure functions of terminal size + a few view flags, so every breakpoint
//! can be tested without a terminal. No widget code here.

use ratatui::layout::Rect;

pub const MIN_COLS: u16 = 46;
pub const MIN_ROWS: u16 = 12;

/// Five size classes plus the "too small" guard (design §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeClass {
    L,
    M,
    S,
    C,
    Xs,
    #[default]
    TooSmall,
}

impl SizeClass {
    pub fn of(cols: u16, rows: u16) -> Self {
        if cols < MIN_COLS || rows < MIN_ROWS {
            Self::TooSmall
        } else if cols >= 104 && rows >= 36 {
            Self::L
        } else if cols >= 88 && rows >= 26 {
            Self::M
        } else if cols >= 68 && rows >= 20 {
            Self::S
        } else if cols >= 52 && rows >= 15 {
            Self::C
        } else {
            Self::Xs
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::L => "L",
            Self::M => "M",
            Self::S => "S",
            Self::C => "C",
            Self::Xs => "XS",
            Self::TooSmall => "TOO_SMALL",
        }
    }

    pub fn is_wide(self) -> bool {
        matches!(self, Self::L | Self::M | Self::S)
    }

    /// Content padding for full-window pages (design §3.3).
    pub fn pad(self) -> u16 {
        match self {
            Self::L | Self::M => 3,
            Self::S | Self::C => 2,
            _ => 1,
        }
    }

    pub fn mini_spectrum_width(self) -> u16 {
        match self {
            Self::L => 16,
            Self::M => 14,
            Self::S => 10,
            Self::C => 10,
            Self::Xs => 6,
            Self::TooSmall => 0,
        }
    }

    pub fn sheet_width(self, cols: u16) -> u16 {
        let want = match self {
            Self::L => 44,
            Self::M => 33,
            Self::S | Self::C | Self::Xs => 28,
            Self::TooSmall => 0,
        };
        want.min(cols)
    }

    /// Login modal width (74 / 74 / 68 / 56 / 44).
    pub fn login_width(self, cols: u16) -> u16 {
        let want = match self {
            Self::L | Self::M => 74,
            Self::S => 68,
            Self::C => 56,
            _ => 44,
        };
        want.min(cols.saturating_sub(2)).max(20)
    }

    /// Error / confirm modal width (64-68 / 64 / 56 / 44).
    pub fn dialog_width(self, cols: u16) -> u16 {
        let want = match self {
            Self::L => 68,
            Self::M => 64,
            Self::S => 64,
            Self::C => 56,
            _ => 44,
        };
        want.min(cols.saturating_sub(2)).max(20)
    }

    /// Command palette width (56-84).
    pub fn palette_width(self, cols: u16) -> u16 {
        let want = match self {
            Self::L => 84,
            Self::M => 76,
            Self::S => 68,
            Self::C => 56,
            _ => 44,
        };
        want.min(cols.saturating_sub(2)).max(20)
    }

    pub fn help_columns(self) -> bool {
        self.is_wide()
    }

    /// Stage cover size `(cols, rows)` (design §3.5).
    pub fn cover_size(self) -> (u16, u16) {
        match self {
            Self::L => (32, 16),
            Self::M => (24, 12),
            Self::S => (20, 10),
            Self::C => (16, 8),
            Self::Xs => (10, 5),
            Self::TooSmall => (0, 0),
        }
    }

    /// Stage spectrum rows, capped per class.
    pub fn stage_spectrum_rows(self, configured: u8) -> u16 {
        let cap = match self {
            Self::L => 8,
            Self::M => 6,
            Self::S => 5,
            Self::C => 5,
            Self::Xs => 4,
            Self::TooSmall => 0,
        };
        (configured as u16).clamp(1, cap.max(1))
    }

    /// Home feature cards height (design §3.2).
    pub fn cards_height(self) -> u16 {
        match self {
            Self::L => 8,
            Self::M | Self::S => 7,
            Self::C => 4,
            Self::Xs => 3,
            Self::TooSmall => 0,
        }
    }

    pub fn card_count(self) -> usize {
        match self {
            Self::L | Self::M | Self::S => 3,
            _ => 1,
        }
    }

    /// Cover wall grid: `(columns, card_width, art_height, text_rows)`.
    /// Full card height = art_height + text_rows.
    pub fn wall_grid(self) -> (usize, u16, u16, u16) {
        match self {
            Self::L => (6, 16, 6, 2),
            Self::M => (6, 12, 4, 2),
            Self::S => (5, 10, 3, 2),
            Self::C => (3, 12, 4, 2),
            Self::Xs => (4, 6, 2, 0),
            Self::TooSmall => (1, 1, 1, 0),
        }
    }

}

#[derive(Debug, Clone, Copy, Default)]
pub struct LayoutOpts {
    pub stage_base: bool,
    pub stage_show_cover: bool,
    pub stage_show_spectrum: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub cols: u16,
    pub rows: u16,
    pub size: SizeClass,
    pub full: Rect,
    /// Area above the transport bar (whole content on full pages).
    pub body: Rect,
    /// Full-width bottom transport (always on the home room, sheets included).
    pub transport: Rect,
    pub transport_rows: u16,
    pub transport_content_y: u16,
    pub transport_cover: Rect,
    pub transport_prev: Rect,
    pub transport_play: Rect,
    pub transport_next: Rect,
    pub transport_mode: Rect,
    pub transport_volume: Rect,
    pub transport_progress: Rect,
    pub transport_spec: Rect,
    pub transport_chip: Rect,
    /// `Rect` of the stage cover when the stage is the base room.
    pub cover: Option<Rect>,
    pub stage: Option<StageGeom>,
}

impl Layout {
    pub fn compute(cols: u16, rows: u16, cfg_spectrum_rows: u8, opts: LayoutOpts) -> Layout {
        let size = SizeClass::of(cols, rows);
        let full = Rect::new(0, 0, cols, rows);
        if size == SizeClass::TooSmall {
            return Layout {
                cols,
                rows,
                size,
                full,
                ..Layout::default()
            };
        }
        let transport_rows = if cols >= 68 { 4 } else { 3 };
        let ty = rows.saturating_sub(transport_rows);
        let transport = Rect::new(0, ty, cols, transport_rows);
        let body = Rect::new(0, 0, cols, ty);
        let cy = ty + 1;
        let wide = cols >= 68;

        let spec_w = size.mini_spectrum_width().min(cols / 4);
        let spec_x = cols.saturating_sub(1 + spec_w);
        let transport_spec = Rect::new(spec_x, cy, spec_w, 1);
        let transport_cover = Rect::new(if wide { 1 } else { 0 }, cy, 4, 2);

        // Controls row: the second content row.
        let row2 = cy + 1;
        let (prev, play, next, mode, volume, prog, chip) = if wide {
            let prev = Rect::new(6, row2, 3, 1);
            let play = Rect::new(9, row2, 3, 1);
            let next = Rect::new(12, row2, 3, 1);
            let mode = Rect::new(16, row2, 10, 1);
            let volume_w: u16 = if size == SizeClass::S { 7 } else { 11 };
            let volume = Rect::new(26, row2, volume_w, 1);
            let ctrl_end = 27 + volume_w;
            let chip_w = if cols >= 100 { 24 } else { 20 }.min(cols / 4);
            let chip_x = cols.saturating_sub(1 + chip_w);
            let prog_x = ctrl_end.min(chip_x.saturating_sub(4));
            let prog_w = chip_x.saturating_sub(1 + prog_x).max(1);
            (
                prev,
                play,
                next,
                Some(mode),
                Some(volume),
                Rect::new(prog_x, row2, prog_w, 1),
                Rect::new(chip_x, row2, chip_w, 1),
            )
        } else {
            let prev = Rect::new(5, row2, 3, 1);
            let play = Rect::new(8, row2, 3, 1);
            let next = Rect::new(11, row2, 3, 1);
            let chip_w = 16.min(cols / 3);
            let chip_x = cols.saturating_sub(1 + chip_w);
            let prog_x = 14.min(chip_x.saturating_sub(4));
            let prog_w = chip_x.saturating_sub(1 + prog_x).max(1);
            (
                prev,
                play,
                next,
                None,
                None,
                Rect::new(prog_x, row2, prog_w, 1),
                Rect::new(chip_x, row2, chip_w, 1),
            )
        };

        let mut layout = Layout {
            cols,
            rows,
            size,
            full,
            body,
            transport,
            transport_rows,
            transport_content_y: cy,
            transport_cover,
            transport_prev: prev,
            transport_play: play,
            transport_next: next,
            transport_mode: mode.unwrap_or_default(),
            transport_volume: volume.unwrap_or_default(),
            transport_progress: prog,
            transport_spec,
            transport_chip: chip,
            cover: None,
            stage: None,
        };
        if opts.stage_base {
            layout.stage = Some(stage_geometry(&layout, cfg_spectrum_rows, opts));
            layout.cover = layout.stage.as_ref().and_then(|g| g.cover);
        }
        layout
    }

    /// Area available for overlays / modals: the whole terminal.
    pub fn overlay_area(&self) -> Rect {
        self.full
    }

    /// Right sheet rect from `top` down to `bottom` (default: transport top).
    pub fn sheet_rect(&self, top: u16, bottom: u16) -> Rect {
        let width = self.size.sheet_width(self.cols);
        let y = top.min(bottom);
        Rect::new(self.cols.saturating_sub(width), y, width, bottom.saturating_sub(y))
    }

    /// Centre a `want_w` x `want_h` panel on the whole terminal.
    pub fn centered(&self, want_w: u16, want_h: u16) -> Rect {
        let width = want_w.min(self.cols.saturating_sub(2)).max(1);
        let height = want_h.min(self.rows.saturating_sub(2)).max(1);
        Rect::new(
            (self.cols.saturating_sub(width)) / 2,
            (self.rows.saturating_sub(height)) / 2,
            width,
            height,
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StageGeom {
    /// Left pane rect (`x = 0`, content rows only). Cover, spectrum and the
    /// info block are horizontally centred inside it.
    #[allow(dead_code)] // documented geometry asserted by the layout tests
    pub left: Rect,
    /// Left column x / width (= cover width; also the spectrum x).
    #[allow(dead_code)] // documented geometry asserted by the layout tests
    pub left_x: u16,
    pub cover_w: u16,
    pub cover: Option<Rect>,
    pub spectrum: Option<Rect>,
    /// Row where the info block starts (inside the left pane on non-XS, the
    /// top-right compact block on XS).
    #[allow(dead_code)] // documented geometry asserted by the layout tests
    pub info_y: u16,
    /// Info block rect: rows `info.y .. info.y + info.height`. Drawing and
    /// pointer hit rects both read this rect.
    pub info: Rect,
    /// Right column (lyrics only).
    pub right: Rect,
    /// First row free for lyrics inside the right column.
    pub right_y: u16,
    pub hints_y: u16,
}

/// Minimum right (lyrics) pane width kept when choosing the left pane width.
const MIN_RIGHT_PANE: u16 = 20;

/// Rows reserved for the left info block: 8 on L/M/S (title, artist, source,
/// progress, controls+mode, volume, favorite+quality, next), compact 6 on C
/// (no source / next), 5 on XS (drawn in the top-right column).
fn stage_info_rows(size: SizeClass, content_h: u16, cover_h: u16) -> u16 {
    match size {
        SizeClass::L | SizeClass::M | SizeClass::S => 8,
        SizeClass::C => {
            // Compact 6 rows unless the content area can hold the full 8 rows
            // with the cover and at least one spectrum row on top.
            if content_h >= cover_h.saturating_add(8 + 1) { 8 } else { 6 }
        }
        SizeClass::Xs => 5,
        SizeClass::TooSmall => 0,
    }
}

fn stage_gap_cols(size: SizeClass) -> u16 {
    match size {
        SizeClass::L => 3,
        SizeClass::M | SizeClass::S => 2,
        SizeClass::C | SizeClass::Xs => 1,
        SizeClass::TooSmall => 0,
    }
}

fn stage_geometry(layout: &Layout, cfg_rows: u8, opts: LayoutOpts) -> StageGeom {
    let size = layout.size;
    let (cw, ch) = size.cover_size();
    let pad = size.pad();
    let cols = layout.cols;
    let rows = layout.rows;
    let hints_y = rows.saturating_sub(1);
    let xs = size == SizeClass::Xs;
    let header_rows: u16 = if xs { 1 } else { 2 }; // playing bar (+ breadcrumb)
    let main_y = header_rows.min(hints_y);
    let content_h = hints_y.saturating_sub(main_y);
    let show_cover = opts.stage_show_cover && cw > 0 && ch > 0;

    if xs {
        // XS (46×12): compact cover (10×5) + spectrum (10×4) on the left, the
        // 5-row info block on the top right, lyrics below it down to hints_y.
        let left_x = pad;
        let cover = if show_cover {
            Some(Rect::new(left_x, main_y, cw, ch))
        } else {
            None
        };
        let spec_y = main_y.saturating_add(cover.map(|c| c.height).unwrap_or(0));
        let spec_cap = if opts.stage_show_spectrum {
            size.stage_spectrum_rows(cfg_rows)
        } else {
            0
        };
        let spec_h = spec_cap.min(hints_y.saturating_sub(spec_y));
        let spectrum = if spec_h > 0 {
            Some(Rect::new(left_x, spec_y, cw, spec_h))
        } else {
            None
        };
        let right_x = left_x.saturating_add(cw).saturating_add(1);
        let right_w = cols.saturating_sub(right_x.saturating_add(pad)).max(1);
        let right = Rect::new(right_x, main_y, right_w, content_h);
        let info_h = 5u16.min(content_h).min(right.height);
        let info = Rect::new(right_x, main_y, right_w, info_h);
        let right_y = main_y.saturating_add(info_h).min(hints_y);
        return StageGeom {
            left: Rect::new(0, main_y, right_x.min(cols), content_h),
            left_x,
            cover_w: cw,
            cover,
            spectrum,
            info_y: info.y,
            info,
            right,
            right_y,
            hints_y,
        };
    }

    let gap_cols = stage_gap_cols(size);
    // Left pane ≈ 40% of the width, never narrower than the cover column plus
    // padding; the right pane keeps at least MIN_RIGHT_PANE columns when the
    // terminal allows it (saturating, so tiny widths never panic).
    let desired = ((cols as u32 * 40 / 100) as u16).max(cw.saturating_add(2 * pad));
    let floor = cw.saturating_add(2 * pad);
    let max_left = cols
        .saturating_sub(MIN_RIGHT_PANE.saturating_add(gap_cols).saturating_add(pad))
        .max(floor);
    let left_pane_w = desired
        .min(max_left)
        .min(cols.saturating_sub(gap_cols.saturating_add(pad)))
        .max(1);
    let left_x = (left_pane_w.saturating_sub(cw) / 2).max(pad.min(left_pane_w.saturating_sub(1)));

    // Vertical stack: [cover][spectrum][optional blank row][info block],
    // centred as one block inside the content area. The info block keeps its
    // per-size row count (8 on L/M/S, 6 or 8 on C); when the content area is
    // shorter than cover + info (C at 15–16 rows, S at 20 rows, C at 19 rows)
    // the cover loses a few rows instead of dropping interactive info rows.
    let info_rows = stage_info_rows(size, content_h, if show_cover { ch } else { 0 }).min(content_h);
    let cover_h = if show_cover {
        ch.min(content_h.saturating_sub(info_rows))
    } else {
        0
    };
    let spec_cap = if opts.stage_show_spectrum {
        size.stage_spectrum_rows(cfg_rows)
    } else {
        0
    };
    // One breathing row above the info block whenever it does not steal a
    // spectrum row.
    let spare = content_h as i32 - cover_h as i32 - info_rows as i32 - spec_cap as i32;
    let mut gap = if spare > 0 { 1u16 } else { 0u16 };
    let spec_h = spec_cap
        .min(content_h.saturating_sub(cover_h.saturating_add(info_rows).saturating_add(gap)));
    let media_h = cover_h.saturating_add(spec_h);
    if media_h == 0 || info_rows == 0 {
        gap = 0;
    }
    let block_h = media_h.saturating_add(gap).saturating_add(info_rows);
    let top = main_y.saturating_add(content_h.saturating_sub(block_h) / 2);

    let cover = if show_cover && cover_h > 0 {
        Some(Rect::new(left_x, top, cw, cover_h))
    } else {
        None
    };
    let spectrum = if spec_h > 0 {
        Some(Rect::new(left_x, top.saturating_add(cover_h), cw, spec_h))
    } else {
        None
    };
    let info_y = top
        .saturating_add(cover_h)
        .saturating_add(spec_h)
        .saturating_add(gap);
    let info_w = left_pane_w.saturating_sub(2 * pad).max(1);
    let info = Rect::new(
        pad,
        info_y,
        info_w,
        info_rows.min(hints_y.saturating_sub(info_y)),
    );

    let right_x = left_pane_w.saturating_add(gap_cols);
    let right_w = cols.saturating_sub(right_x.saturating_add(pad)).max(1);
    let right = Rect::new(right_x, main_y, right_w, content_h);
    StageGeom {
        left: Rect::new(0, main_y, left_pane_w, content_h),
        left_x,
        cover_w: cw,
        cover,
        spectrum,
        info_y: info.y,
        info,
        right,
        right_y: main_y,
        hints_y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage_opts(cover: bool, spectrum: bool) -> LayoutOpts {
        LayoutOpts {
            stage_base: true,
            stage_show_cover: cover,
            stage_show_spectrum: spectrum,
        }
    }

    #[test]
    fn stage_l_centres_the_left_block_with_breathing_room() {
        let l = Layout::compute(132, 44, 7, stage_opts(true, true));
        let g = l.stage.expect("stage geometry");
        let cover = g.cover.expect("cover");
        let spec = g.spectrum.expect("spectrum");
        // Left pane = 40% of 132 = 52; cover centred in it.
        assert_eq!(g.left, Rect::new(0, 2, 52, 41));
        assert_eq!(g.left_x, (52 - 32) / 2);
        assert_eq!(g.cover_w, 32);
        assert_eq!(cover, Rect::new(10, 6, 32, 16));
        assert_eq!(spec, Rect::new(10, 22, 32, 7));
        assert_eq!(g.info_y, 30);
        assert_eq!(g.info.height, 8);
        assert_eq!(g.info.width, 52 - 6);
        assert!(g.info.height == 8);
        // One blank row between the media block and the info block.
        assert_eq!(g.info.y, spec.y + spec.height + 1);
        // Vertically centred: top and bottom margins differ by at most one and
        // the block is clearly off the top/bottom edges.
        let top_margin = cover.y - 2;
        let bottom_margin = g.hints_y - (g.info.y + g.info.height);
        assert!(top_margin >= 3, "top margin {top_margin}");
        assert!(bottom_margin >= 3, "bottom margin {bottom_margin}");
        assert!(top_margin.abs_diff(bottom_margin) <= 1);
        // Right pane from the content top to hints_y, gap 3, pad 3.
        assert_eq!(g.right, Rect::new(55, 2, 74, 41));
        assert_eq!(g.right_y, 2);
        assert_eq!(g.hints_y, 43);
        assert!(g.right.width >= 20);
        // Left info block stays inside the left pane.
        assert!(g.info.x + g.info.width <= g.left.width);
        assert!(g.info.y + g.info.height <= g.hints_y);
    }

    #[test]
    fn stage_breakpoints_keep_a_usable_right_pane_and_never_overlap_hints() {
        let cases = [
            (132u16, 44u16, 8u16),
            (104, 36, 8),
            (110, 30, 8),
            (88, 26, 8),
            (80, 24, 8),
            (68, 20, 8),
            (60, 20, 8),
            (60, 19, 6),
            (52, 17, 6),
            (52, 15, 6),
        ];
        for (cols, rows, info_rows) in cases {
            let l = Layout::compute(cols, rows, 7, stage_opts(true, true));
            let g = l.stage.expect("stage geometry");
            let size = SizeClass::of(cols, rows);
            assert!(!g.right.is_empty(), "{cols}x{rows}");
            assert!(g.right.width >= 20, "{cols}x{rows}: right width {}", g.right.width);
            assert_eq!(g.right.y, 2, "{cols}x{rows}");
            assert_eq!(g.right.y + g.right.height, g.hints_y, "{cols}x{rows}");
            assert_eq!(g.hints_y, rows - 1, "{cols}x{rows}");
            assert_eq!(g.info.height, info_rows.min(8), "{cols}x{rows} {size:?}");
            let cover = g.cover.expect("cover");
            let (cw, ch) = size.cover_size();
            // The cover keeps its width and its full height whenever the
            // content area can hold the reserved info rows; only tight C/S
            // rows shrink the cover height (never the interactive info rows).
            let expected_ch = ch.min(g.left.height.saturating_sub(info_rows));
            assert_eq!((cover.width, cover.height), (cw, expected_ch), "{cols}x{rows}");
            assert!(expected_ch > 0, "{cols}x{rows}");
            assert!(cover.y >= g.left.y, "{cols}x{rows}");
            assert!(cover.x + cover.width <= g.left.width, "{cols}x{rows}");
            // Horizontal centring inside the left pane.
            assert_eq!(cover.x, (g.left.width - cw) / 2, "{cols}x{rows}");
            assert!(g.info.x + g.info.width <= g.left.width, "{cols}x{rows}");
            assert!(g.info.x + g.info.width <= g.right.x, "{cols}x{rows}");
            assert!(g.info.y + g.info.height <= g.hints_y, "{cols}x{rows}");
            if let Some(spec) = g.spectrum {
                assert_eq!(spec.x, cover.x, "{cols}x{rows}");
                assert_eq!(spec.y, cover.y + cover.height, "{cols}x{rows}");
                assert_eq!(spec.width, cover.width, "{cols}x{rows}");
                assert!(spec.y + spec.height <= g.hints_y, "{cols}x{rows}");
                assert!(g.info.y >= spec.y + spec.height, "{cols}x{rows}");
            }
            // Vertical centring of the whole left block (within one row).
            let block_top = cover.y;
            let block_bottom = g.info.y + g.info.height;
            let top_margin = block_top - g.left.y;
            let bottom_margin = g.hints_y - block_bottom;
            assert!(top_margin.abs_diff(bottom_margin) <= 1, "{cols}x{rows}");
            // No geometry extends outside the terminal.
            assert!(g.right.x + g.right.width <= cols, "{cols}x{rows}");
            assert!(cover.y + cover.height <= rows, "{cols}x{rows}");
            assert!(g.info.y + g.info.height <= rows, "{cols}x{rows}");
        }
    }

    #[test]
    fn stage_c_stays_compact_and_shrinks_the_spectrum_instead_of_overflowing() {
        let l = Layout::compute(60, 19, 7, stage_opts(true, true));
        let g = l.stage.unwrap();
        assert_eq!(g.left.width, 24);
        assert_eq!(g.cover, Some(Rect::new(4, 2, 16, 8)));
        assert_eq!(g.info.height, 6);
        assert_eq!(g.info.y, 12);
        assert_eq!(g.info.y + g.info.height, 18);
        assert_eq!(g.hints_y, 18);
        // 16 content rows: cover 8 + spectrum 2 + info 6.
        assert_eq!(g.spectrum, Some(Rect::new(4, 10, 16, 2)));
        assert_eq!(g.right, Rect::new(25, 2, 33, 16));
        assert_eq!(g.right.width, 33);
    }

    #[test]
    fn stage_tight_c_keeps_all_six_info_rows_and_both_controls() {
        for (cols, rows, expect_cover_h) in [(52u16, 15u16, 6u16), (52, 16, 7), (52, 17, 8), (52, 19, 8)] {
            let l = Layout::compute(cols, rows, 7, stage_opts(true, true));
            let g = l.stage.expect("stage geometry");
            let cover = g.cover.expect("cover");
            assert_eq!((cover.width, cover.height), (16, expect_cover_h), "{cols}x{rows}");
            // Compact 6-line info block always fits above hints_y, so the
            // volume row (4) and the chip row (5) are always reachable.
            assert_eq!(g.info.height, 6, "{cols}x{rows}");
            assert!(g.info.y + g.info.height <= g.hints_y, "{cols}x{rows}");
            assert_eq!(g.info.y + 5, g.hints_y - 1, "{cols}x{rows}");
            assert!(g.right.width >= 20, "{cols}x{rows}");
            assert!(g.right.x >= g.info.x + g.info.width, "{cols}x{rows}");
            if let Some(spec) = g.spectrum {
                assert!(spec.y >= cover.y + cover.height, "{cols}x{rows}");
                assert!(spec.y + spec.height <= g.info.y, "{cols}x{rows}");
                assert_eq!(spec.x, cover.x, "{cols}x{rows}");
            }
        }
    }

    #[test]
    fn stage_smallest_s_shrinks_the_cover_one_row_to_keep_eight_info_rows() {
        let l = Layout::compute(68, 20, 7, stage_opts(true, true));
        let g = l.stage.unwrap();
        assert_eq!((g.cover.unwrap().width, g.cover.unwrap().height), (20, 9));
        assert_eq!(g.info.height, 8);
        assert!(g.spectrum.is_none());
        assert_eq!(g.info.y + g.info.height, g.hints_y);
        assert_eq!(g.right, Rect::new(29, 2, 37, 17));
    }

    #[test]
    fn stage_c_uses_the_full_info_block_when_the_cover_is_hidden() {
        let l = Layout::compute(60, 19, 7, stage_opts(false, true));
        let g = l.stage.unwrap();
        assert!(g.cover.is_none());
        assert_eq!(g.info.height, 8);
        let spec = g.spectrum.unwrap();
        assert!(spec.y >= g.left.y);
        assert_eq!(spec.y, g.left.y + (g.left.height - (spec.height + 1 + g.info.height)) / 2);
        assert!(g.info.y + g.info.height <= g.hints_y);
    }

    #[test]
    fn stage_xs_keeps_the_compact_left_column_and_rows_for_lyrics() {
        let l = Layout::compute(46, 12, 7, stage_opts(true, true));
        let g = l.stage.expect("xs stage geometry");
        assert_eq!(l.size, SizeClass::Xs);
        assert_eq!(g.cover, Some(Rect::new(1, 1, 10, 5)));
        assert_eq!(g.spectrum, Some(Rect::new(1, 6, 10, 4)));
        assert_eq!(g.info, Rect::new(12, 1, 33, 5));
        assert_eq!(g.info_y, 1);
        assert_eq!(g.right_y, 6);
        assert_eq!(g.hints_y, 11);
        assert_eq!(g.right, Rect::new(12, 1, 33, 10));
        // Lyrics get rows 6..hints_y (5 rows at 12 rows tall).
        assert_eq!(g.hints_y - g.right_y, 5);
        assert!(g.info.y + g.info.height <= g.right_y);
        assert!(g.right.x + g.right.width <= 46);
    }

    #[test]
    fn hiding_the_cover_recentres_the_spectrum() {
        let with = Layout::compute(132, 44, 7, stage_opts(true, true));
        let without = Layout::compute(132, 44, 7, stage_opts(false, true));
        let gw = with.stage.unwrap();
        let gn = without.stage.unwrap();
        assert!(gn.cover.is_none());
        let spec = gn.spectrum.unwrap();
        assert_eq!(spec.width, gw.spectrum.unwrap().width);
        assert_eq!(spec.x, (gn.left.width - spec.width) / 2);
        // Whole block (spectrum + gap + info) is centred.
        let top_margin = spec.y - gn.left.y;
        let bottom_margin = gn.hints_y - (gn.info.y + gn.info.height);
        assert!(top_margin.abs_diff(bottom_margin) <= 1);
        assert!(spec.y > 2, "spectrum moved off the top edge: {}", spec.y);
        assert!(gn.info.y > gn.left.y);
    }
}
