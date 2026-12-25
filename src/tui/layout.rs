//! Breakpoints and rectangle layout.
//!
//! The layout is a pure function of the terminal size, the configuration and
//! a few UI toggles/states, so every breakpoint and mouse hit-region can be
//! asserted in an off-screen test without a terminal.
//!
//! Left pane (s): upper list / settings + lower collapsible queue panel (or a
//! one-row queue bar). Right pane: the stage visual group = cover column
//! (cover + info + spectrum) + lyrics column, centred horizontally and
//! vertically as one group.

use ratatui::layout::Rect;

use crate::config::{Config, ProgressStyle};

/// Smallest usable size.
pub const MIN_COLS: u16 = 46;
pub const MIN_ROWS: u16 = 12;
/// Below this only a single line is printed.
pub const TINY_COLS: u16 = 20;
pub const TINY_ROWS: u16 = 5;
/// Hard floor for a cover rectangle (cells).
pub const COVER_MIN_COLS: u16 = 8;
pub const COVER_MIN_ROWS: u16 = 4;
/// Narrowest usable left pane (list / settings).
pub const LEFT_MIN_COLS: u16 = 18;
/// Narrowest usable right stage pane.
pub const STAGE_MIN_COLS: u16 = 24;
/// Vertical separator between the left pane and the stage.
pub const DIVIDER_COLS: u16 = 1;
/// Smallest expanded queue panel (header + 2 rows).
pub const QUEUE_MIN_ROWS: u16 = 3;
/// Smallest readable lyrics column.
pub const LYRICS_MIN_COLS: u16 = 10;
/// Comfortable upper bound for the lyrics column; extra width goes back to the
/// cover column / symmetric margins.
pub const LYRICS_MAX_COLS: u16 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidthTier {
    W1,
    W2,
    W3,
    W4,
    W5,
    W6,
    W7,
}

impl WidthTier {
    pub fn of(cols: u16) -> Self {
        match cols {
            c if c >= 132 => WidthTier::W1,
            c if c >= 110 => WidthTier::W2,
            c if c >= 96 => WidthTier::W3,
            c if c >= 80 => WidthTier::W4,
            c if c >= 60 => WidthTier::W5,
            c if c >= MIN_COLS => WidthTier::W6,
            _ => WidthTier::W7,
        }
    }

    #[allow(dead_code)]
    pub fn index(self) -> usize {
        match self {
            WidthTier::W1 => 0,
            WidthTier::W2 => 1,
            WidthTier::W3 => 2,
            WidthTier::W4 => 3,
            WidthTier::W5 => 4,
            WidthTier::W6 => 5,
            WidthTier::W7 => 6,
        }
    }

    #[allow(dead_code)]
    pub fn shows_volume_bar(self) -> bool {
        matches!(self, WidthTier::W1 | WidthTier::W2 | WidthTier::W3)
    }

    pub fn hint_items(self) -> usize {
        match self {
            WidthTier::W1 => 7,
            WidthTier::W2 => 6,
            WidthTier::W3 | WidthTier::W4 => 5,
            WidthTier::W5 => 4,
            _ => 2,
        }
    }

    /// Preferred cover width in cells.
    pub fn cover_width(self) -> u16 {
        match self {
            WidthTier::W1 => 32,
            WidthTier::W2 => 28,
            WidthTier::W3 => 24,
            WidthTier::W4 => 20,
            WidthTier::W5 => 16,
            WidthTier::W6 => 12,
            WidthTier::W7 => 0,
        }
    }

    /// Preferred width of the info / spectrum column when no cover is shown.
    pub fn info_column_width(self) -> u16 {
        match self {
            WidthTier::W1 => 40,
            WidthTier::W2 => 36,
            WidthTier::W3 => 30,
            WidthTier::W4 => 26,
            WidthTier::W5 => 20,
            WidthTier::W6 => 14,
            WidthTier::W7 => 0,
        }
    }

    #[allow(dead_code)]
    pub fn cover_size(self) -> (u16, u16) {
        let width = self.cover_width();
        (width, width / 2)
    }

    #[allow(dead_code)]
    pub fn spectrum_cols(self) -> u16 {
        match self {
            WidthTier::W1 => 24,
            WidthTier::W2 => 20,
            WidthTier::W3 => 16,
            WidthTier::W4 => 12,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeightTier {
    H1,
    H2,
    H3,
    H4,
    H5,
}

impl HeightTier {
    pub fn of(rows: u16) -> Self {
        match rows {
            r if r >= 40 => HeightTier::H1,
            r if r >= 30 => HeightTier::H2,
            r if r >= 24 => HeightTier::H3,
            r if r >= MIN_ROWS => HeightTier::H4,
            _ => HeightTier::H5,
        }
    }

    pub fn spectrum_rows(self) -> u16 {
        match self {
            HeightTier::H1 => 6,
            HeightTier::H2 => 4,
            HeightTier::H3 => 3,
            HeightTier::H4 => 2,
            HeightTier::H5 => 0,
        }
    }

    pub fn info_rows(self) -> u16 {
        match self {
            HeightTier::H1 | HeightTier::H2 => 4,
            HeightTier::H3 => 3,
            _ => 2,
        }
    }
}

/// Toggles and panel states that change the layout without touching the
/// configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOpts {
    /// Cover art is enabled and has room.
    pub cover: bool,
    /// Spectrum is enabled and has room.
    pub spectrum: bool,
    /// Lyrics column is shown.
    pub lyrics: bool,
    /// Left pane is collapsed to its edge handle.
    pub left_collapsed: bool,
    /// Stage pane is collapsed to its edge handle.
    pub stage_collapsed: bool,
    /// Last user-chosen left width (columns).
    pub left_pref: Option<u16>,
    /// Queue panel expanded below the list.
    pub queue_expanded: bool,
    /// Last user-chosen expanded queue height (rows, including header).
    pub queue_pref_height: Option<u16>,
    /// Current s view hides the queue entirely (Settings / Folders).
    pub hide_queue: bool,
    /// Left pane shows the settings page instead of the list.
    pub settings: bool,
}

impl Default for LayoutOpts {
    fn default() -> Self {
        Self {
            cover: true,
            spectrum: true,
            lyrics: true,
            left_collapsed: false,
            stage_collapsed: false,
            left_pref: None,
            queue_expanded: false,
            queue_pref_height: None,
            hide_queue: false,
            settings: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub cols: u16,
    pub rows: u16,
    pub width_tier: WidthTier,
    pub height_tier: HeightTier,
    pub too_small: bool,
    pub tiny: bool,
    pub tall_narrow: bool,
    pub flat_wide: bool,
    pub header: Rect,
    pub header_stats: Option<Rect>,
    pub sep_top: Option<Rect>,
    pub body: Rect,
    /// Whole left pane (list + queue area).
    pub left: Option<Rect>,
    /// Upper list / settings rectangle.
    pub list: Option<Rect>,
    /// Expanded queue panel (header row + rows).
    pub queue: Option<Rect>,
    /// Draggable divider row above the expanded queue panel.
    pub queue_divider: Option<Rect>,
    /// One-row full-width queue bar shown while the queue is collapsed.
    pub queue_bar: Option<Rect>,
    pub queue_expanded: bool,
    /// True when the current view allows the queue (All / Albums / Artists).
    pub queue_available: bool,
    /// Vertical divider between left pane and stage (also the edge handle when
    /// one of the two panes is collapsed).
    pub left_divider: Option<Rect>,
    pub stage: Option<Rect>,
    /// Tall-narrow bottom band (kept for compatibility; unused).
    pub stage_band: Option<Rect>,
    pub sep_bottom: Option<Rect>,
    pub footer: Rect,
    pub transport: Rect,
    pub progress: Option<Rect>,
    pub ticks: Option<Rect>,
    pub hints: Option<Rect>,
    /// Cover rectangle; every cell inside stays `bg = Reset` with no glyph.
    pub cover: Option<Rect>,
    pub spectrum: Option<Rect>,
    /// Track info block under the cover (or the whole info column).
    pub info: Option<Rect>,
    /// Lyrics column on the right side of the stage group.
    pub lyrics: Option<Rect>,
    /// STAGE has a tab row (legacy; always false in the new layout).
    pub stage_tabs: bool,
    /// Queue lives in its own rail (legacy; always false).
    pub queue_rail: bool,
    /// Narrow tiers use drawers (legacy; always false).
    pub drawer: bool,
    /// Number of visible body panes: 2 (left + stage) or 1.
    pub columns: u8,
    /// Left pane is currently showing the settings page.
    pub settings: bool,
}

impl Layout {
    pub fn compute(cols: u16, rows: u16, cfg: &Config, opts: LayoutOpts) -> Layout {
        let width_tier = WidthTier::of(cols);
        let height_tier = HeightTier::of(rows);
        let too_small = cols < MIN_COLS || rows < MIN_ROWS;
        let tiny = cols < TINY_COLS || rows < TINY_ROWS;
        let tall_narrow = !too_small && rows >= 40 && cols < 80;
        let flat_wide = !too_small && cols >= 132 && rows < 20;

        let mut layout = Layout {
            cols,
            rows,
            width_tier,
            height_tier,
            too_small,
            tiny,
            tall_narrow,
            flat_wide,
            header: Rect::default(),
            header_stats: None,
            sep_top: None,
            body: Rect::default(),
            left: None,
            list: None,
            queue: None,
            queue_divider: None,
            queue_bar: None,
            queue_expanded: false,
            queue_available: false,
            left_divider: None,
            stage: None,
            stage_band: None,
            sep_bottom: None,
            footer: Rect::default(),
            transport: Rect::default(),
            progress: None,
            ticks: None,
            hints: None,
            cover: None,
            spectrum: None,
            info: None,
            lyrics: None,
            stage_tabs: false,
            queue_rail: false,
            drawer: false,
            columns: 0,
            settings: false,
        };
        if too_small {
            return layout;
        }

        // ---- vertical bands -------------------------------------------------
        let stats = cfg.ui.header_stats
            && matches!(width_tier, WidthTier::W1 | WidthTier::W2)
            && rows >= 30;
        let header_rows: u16 = if stats { 2 } else { 1 };
        let progress_row = cfg.ui.progress_style != ProgressStyle::Minimal;
        let mut hints_row = cfg.ui.show_help_hints && rows >= 16;
        let mut ticks_row = progress_row
            && cfg.ui.progress_style == ProgressStyle::Scale
            && width_tier == WidthTier::W1
            && rows >= 26;
        let mut sep_top = 1u16;
        let mut sep_bottom = 1u16;

        let footer_rows_of = |hints: bool, ticks: bool| -> u16 {
            1 + progress_row as u16 + hints as u16 + ticks as u16
        };
        let mut footer_rows = footer_rows_of(hints_row, ticks_row);
        let mut body_rows = rows.saturating_sub(header_rows + sep_top + sep_bottom + footer_rows);
        if body_rows < 4 {
            sep_bottom = 0;
            body_rows = rows.saturating_sub(header_rows + sep_top + footer_rows);
        }
        if body_rows < 3 {
            hints_row = false;
            footer_rows = footer_rows_of(hints_row, ticks_row);
            body_rows = rows.saturating_sub(header_rows + sep_top + footer_rows);
        }
        if body_rows < 3 {
            ticks_row = false;
            footer_rows = footer_rows_of(hints_row, ticks_row);
            body_rows = rows.saturating_sub(header_rows + sep_top + footer_rows);
        }
        if body_rows < 2 {
            sep_top = 0;
            body_rows = rows.saturating_sub(header_rows + footer_rows);
        }
        if body_rows < 1 {
            layout.too_small = true;
            return layout;
        }

        let mut y = 0u16;
        layout.header = Rect::new(0, y, cols, 1);
        y += 1;
        if stats {
            layout.header_stats = Some(Rect::new(0, y, cols, 1));
            y += 1;
        }
        if sep_top == 1 {
            layout.sep_top = Some(Rect::new(0, y, cols, 1));
            y += 1;
        }
        layout.body = Rect::new(0, y, cols, body_rows);
        y += body_rows;
        if sep_bottom == 1 {
            layout.sep_bottom = Some(Rect::new(0, y, cols, 1));
            y += 1;
        }
        layout.footer = Rect::new(0, y, cols, rows.saturating_sub(y).max(1));
        let mut fy = layout.footer.y;
        layout.transport = Rect::new(0, fy, cols, 1);
        fy += 1;
        if progress_row {
            layout.progress = Some(Rect::new(0, fy, cols, 1));
            fy += 1;
        }
        if ticks_row {
            layout.ticks = Some(Rect::new(0, fy, cols, 1));
            fy += 1;
        }
        if hints_row {
            layout.hints = Some(Rect::new(0, fy, cols, 1));
        }

        // ---- horizontal panes ----------------------------------------------
        let body = layout.body;
        if body.width == 0 || body.height == 0 {
            layout.too_small = true;
            return layout;
        }
        // Both panes collapsed is never useful: the left collapse wins so the
        // stage stays visible (and the edge handle can drag the list back).
        let left_collapsed = opts.left_collapsed;
        let stage_collapsed = opts.stage_collapsed && !left_collapsed;

        let mut left_rect: Option<Rect> = None;
        let mut stage_rect: Option<Rect> = None;
        if !left_collapsed && !stage_collapsed {
            let max_left = body
                .width
                .saturating_sub(DIVIDER_COLS + STAGE_MIN_COLS)
                .max(LEFT_MIN_COLS);
            let left_w = opts
                .left_pref
                .unwrap_or_else(|| default_left_width(cols))
                .clamp(LEFT_MIN_COLS, max_left);
            let stage_w = body.width.saturating_sub(left_w + DIVIDER_COLS);
            left_rect = Some(Rect::new(body.x, body.y, left_w, body.height));
            layout.left_divider = Some(Rect::new(body.x + left_w, body.y, DIVIDER_COLS, body.height));
            stage_rect = Some(Rect::new(body.x + left_w + DIVIDER_COLS, body.y, stage_w, body.height));
            layout.columns = 2;
        } else if left_collapsed {
            // Stage takes everything except the 1-col edge handle on the left.
            layout.left_divider = Some(Rect::new(body.x, body.y, DIVIDER_COLS, body.height));
            stage_rect = Some(Rect::new(
                body.x + DIVIDER_COLS,
                body.y,
                body.width.saturating_sub(DIVIDER_COLS),
                body.height,
            ));
            layout.columns = 1;
        } else {
            // Stage collapsed: left pane keeps everything except the right
            // edge handle.
            let left_w = body.width.saturating_sub(DIVIDER_COLS);
            left_rect = Some(Rect::new(body.x, body.y, left_w, body.height));
            layout.left_divider = Some(Rect::new(
                body.x + body.width.saturating_sub(DIVIDER_COLS),
                body.y,
                DIVIDER_COLS,
                body.height,
            ));
            layout.columns = 1;
        }

        // ---- left pane internals -------------------------------------------
        if let Some(left) = left_rect {
            layout.left = Some(left);
            let hide_queue = opts.hide_queue || opts.settings;
            layout.queue_available = !hide_queue;
            layout.settings = opts.settings;
            if hide_queue {
                layout.list = Some(left);
            } else {
                let list_min_rows = 3u16; // list header + at least two rows
                let max_queue = left
                    .height
                    .saturating_sub(1 + list_min_rows)
                    .max(QUEUE_MIN_ROWS);
                let can_expand = left.height >= QUEUE_MIN_ROWS + 1 + 1;
                if opts.queue_expanded && can_expand {
                    let want = opts.queue_pref_height.unwrap_or_else(|| {
                        ((left.height as u32 * 35) / 100).clamp(4, 12) as u16
                    });
                    let queue_h = want.clamp(QUEUE_MIN_ROWS, max_queue.min(left.height - 2));
                    let queue_y = left.y + left.height - queue_h;
                    layout.queue = Some(Rect::new(left.x, queue_y, left.width, queue_h));
                    layout.queue_divider = Some(Rect::new(left.x, queue_y - 1, left.width, 1));
                    layout.list = Some(Rect::new(
                        left.x,
                        left.y,
                        left.width,
                        queue_y.saturating_sub(1).saturating_sub(left.y),
                    ));
                    layout.queue_expanded = true;
                } else {
                    layout.queue_bar = Some(Rect::new(
                        left.x,
                        left.y + left.height.saturating_sub(1),
                        left.width,
                        1,
                    ));
                    layout.list = Some(Rect::new(
                        left.x,
                        left.y,
                        left.width,
                        left.height.saturating_sub(1),
                    ));
                }
            }
            if layout.list.map(|r| r.height == 0).unwrap_or(false) {
                layout.list = None;
            }
        }

        // ---- stage geometry -------------------------------------------------
        if let Some(stage) = stage_rect {
            layout.stage = Some(stage);
            let (cover, spectrum, info, lyrics) =
                stage_geometry(stage, cfg, opts, width_tier, height_tier);
            layout.cover = cover;
            layout.spectrum = spectrum;
            layout.info = info;
            layout.lyrics = lyrics;
        }

        layout
    }

    /// Area a modal overlay may use: the body, never the header or footer.
    pub fn overlay_area(&self) -> Rect {
        if self.body.width == 0 || self.body.height == 0 {
            return Rect::default();
        }
        self.body
    }

    pub fn is_usable(&self) -> bool {
        !self.too_small && self.body.width > 0 && self.body.height > 0
    }

    /// Stage rectangle (column; kept as a helper for draw and hit-testing).
    pub fn stage_rect(&self) -> Option<Rect> {
        self.stage.or(self.stage_band)
    }
}

/// Default left-pane width for a terminal width.
pub fn default_left_width(cols: u16) -> u16 {
    let max_left = cols
        .saturating_sub(DIVIDER_COLS + STAGE_MIN_COLS)
        .max(LEFT_MIN_COLS);
    (((cols as u32 * 34) / 100) as u16)
        .clamp(20, 44)
        .min(max_left)
        .max(LEFT_MIN_COLS.min(max_left))
}

fn stage_geometry(
    stage: Rect,
    cfg: &Config,
    opts: LayoutOpts,
    tier: WidthTier,
    height: HeightTier,
) -> (Option<Rect>, Option<Rect>, Option<Rect>, Option<Rect>) {
    if stage.width == 0 || stage.height == 0 {
        return (None, None, None, None);
    }
    let x_pad = if stage.width >= 20 { 1 } else { 0 };
    let y_pad = if stage.height >= 12 { 1 } else { 0 };
    let inner = Rect::new(
        stage.x + x_pad,
        stage.y + y_pad,
        stage.width.saturating_sub(x_pad * 2),
        stage.height.saturating_sub(y_pad * 2),
    );
    if inner.width == 0 || inner.height == 0 {
        return (None, None, None, None);
    }
    let avail_w = inner.width;
    let avail_h = inner.height;

    let want_cover = opts.cover && cfg.graphics.cover && tier != WidthTier::W7;
    let want_spectrum = opts.spectrum && cfg.graphics.spectrum;
    let want_lyrics = opts.lyrics;

    let mut info_rows = height.info_rows().max(1).min(avail_h);
    let mut spec_rows = if want_spectrum {
        height
            .spectrum_rows()
            .min(u16::from(cfg.graphics.spectrum_rows))
    } else {
        0
    };
    let cover_cap = cfg.graphics.cover_max_cols.max(COVER_MIN_COLS);

    // Keep room for the cover by first dropping the spectrum, then shrinking
    // the info block to its title line on very short terminals.
    let mut cover_possible = want_cover && avail_h >= COVER_MIN_ROWS + 2;
    if cover_possible {
        let fits = |info: u16, spec: u16| -> bool {
            let need = COVER_MIN_ROWS + 1 + info + if spec > 0 { 1 + spec } else { 0 };
            avail_h >= need
        };
        if !fits(info_rows, spec_rows) {
            spec_rows = 0;
            if !fits(info_rows, 0) {
                info_rows = 1.min(avail_h);
            }
        }
        if !fits(info_rows, spec_rows) {
            cover_possible = false;
        }
    }
    let max_cover_h = avail_h
        .saturating_sub(info_rows)
        .saturating_sub(if spec_rows > 0 { 1 + spec_rows } else { 0 })
        .saturating_sub(1);
    if cover_possible && max_cover_h < COVER_MIN_ROWS {
        cover_possible = false;
    }
    let max_cover_w_by_h = max_cover_h.saturating_mul(2);

    let lyrics_ok = want_lyrics && avail_w >= 16;
    let gap: u16 = if !lyrics_ok {
        0
    } else if avail_w >= 80 {
        3
    } else if avail_w >= 34 {
        2
    } else {
        1
    };

    let pref_cover = tier.cover_width().max(COVER_MIN_COLS);
    let mut column_w: u16;
    let mut lyrics_w: u16 = 0;
    let mut show_cover = cover_possible;
    let mut show_lyrics = lyrics_ok;

    if lyrics_ok {
        let min_col = 8u16.min(avail_w);
        let room_for_lyrics = avail_w.saturating_sub(gap + LYRICS_MIN_COLS);
        if show_cover && room_for_lyrics < COVER_MIN_COLS {
            // Not enough width for both: keep lyrics + info, drop the cover.
            show_cover = false;
        }
        if show_cover {
            let cap = pref_cover
                .min(max_cover_w_by_h)
                .min(cover_cap)
                .min(room_for_lyrics.max(COVER_MIN_COLS));
            column_w = cap.max(COVER_MIN_COLS.min(avail_w));
            // If the lyrics column would exceed its comfortable maximum, give
            // surplus width back to the cover (up to the cover caps).
            let needed = column_w.saturating_add(gap).saturating_add(LYRICS_MAX_COLS);
            if avail_w > needed {
                let grow = (avail_w - needed)
                    .min(max_cover_w_by_h.min(cover_cap).saturating_sub(column_w));
                column_w += grow;
            }
        } else {
            let desired = tier.info_column_width().max(min_col);
            column_w = desired.min(room_for_lyrics).max(min_col);
        }
        if column_w < min_col {
            column_w = min_col;
        }
        let max_col = avail_w.saturating_sub(gap + LYRICS_MIN_COLS).max(min_col);
        column_w = column_w.min(max_col);
        lyrics_w = avail_w.saturating_sub(gap + column_w);
        if lyrics_w > LYRICS_MAX_COLS {
            // Grow the column to absorb the surplus (capped by cover / info
            // width); any leftover becomes symmetric margin.
            let cap = if show_cover {
                max_cover_w_by_h.min(cover_cap).max(column_w)
            } else {
                tier.info_column_width().max(48)
            };
            let grow = (lyrics_w - LYRICS_MAX_COLS).min(cap.saturating_sub(column_w));
            column_w += grow;
            lyrics_w = (avail_w - gap - column_w).min(LYRICS_MAX_COLS).max(LYRICS_MIN_COLS);
        }
        if column_w + gap + lyrics_w > avail_w {
            lyrics_w = avail_w.saturating_sub(gap + column_w);
            if lyrics_w < LYRICS_MIN_COLS {
                show_lyrics = false;
                lyrics_w = 0;
            }
        }
    } else {
        show_lyrics = false;
        if show_cover {
            let desired = pref_cover.max(((avail_w as u32 * 40) / 100) as u16).min(cover_cap);
            column_w = desired
                .min(max_cover_w_by_h)
                .min(avail_w)
                .min(cover_cap)
                .max(COVER_MIN_COLS.min(avail_w));
        } else {
            column_w = tier.info_column_width().max(32).min(avail_w);
        }
    }

    // Re-check the cover after the column width is settled.
    if show_cover && (column_w < COVER_MIN_COLS || max_cover_h < COVER_MIN_ROWS) {
        show_cover = false;
    }
    let cover_w = if show_cover { column_w } else { 0 };
    let cover_h = if show_cover {
        (cover_w / 2).clamp(COVER_MIN_ROWS, max_cover_h)
    } else {
        0
    };
    let cover_w = if show_cover { cover_w.min(cover_h * 2).max(COVER_MIN_COLS.min(cover_w)) } else { 0 };

    let mut group_w = column_w;
    if show_lyrics {
        group_w = group_w.saturating_add(gap).saturating_add(lyrics_w);
    }
    let group_w = group_w.min(avail_w);
    let x0 = inner.x + avail_w.saturating_sub(group_w) / 2;

    let spec_visible = spec_rows > 0
        && info_rows + if show_cover { cover_h + 1 } else { 0 } + 1 + spec_rows <= avail_h;
    let spec_rows = if spec_visible { spec_rows } else { 0 };

    let block_h = if show_cover { cover_h + 1 } else { 0 }
        + info_rows
        + if spec_rows > 0 { 1 + spec_rows } else { 0 };
    let top = inner.y + avail_h.saturating_sub(block_h) / 2;

    let mut cover_rect = None;
    let mut info_rect = None;
    let mut spectrum_rect = None;
    let mut cursor_y = top;
    if show_cover {
        let cover_x = x0 + column_w.saturating_sub(cover_w) / 2;
        cover_rect = Some(Rect::new(cover_x, cursor_y, cover_w, cover_h));
        cursor_y += cover_h + 1;
    }
    if info_rows > 0 {
        let info_y = cursor_y.min(inner.y + avail_h.saturating_sub(1));
        info_rect = Some(Rect::new(x0, info_y, column_w, info_rows));
        cursor_y = info_y + info_rows;
    }
    if spec_rows > 0 {
        let spec_y = cursor_y + 1;
        if spec_y + spec_rows <= inner.y + avail_h {
            spectrum_rect = Some(Rect::new(x0, spec_y, column_w.min(avail_w), spec_rows));
        }
    }
    let lyrics_rect = if show_lyrics && lyrics_w >= 1 {
        Some(Rect::new(
            x0 + column_w + gap,
            inner.y,
            lyrics_w.min(inner.x + avail_w - (x0 + column_w + gap)),
            avail_h,
        ))
    } else {
        None
    };

    (cover_rect, spectrum_rect, info_rect, lyrics_rect)
}
