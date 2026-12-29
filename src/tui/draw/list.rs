//! Home · cover gallery (design §3.2): top bar, greeting, feature cards,
//! shelf tabs, cover wall / list, playlist strip and empty states.

use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::{bold, clear_fill, fill, put_center, put_right, put_text, rule, text};
use super::super::layout::{Layout, SizeClass};
use super::super::model::{Model, Row, Source};
use super::super::clef_icon;
use super::super::home_art::{HomeArtSource, HomeArtTile};
use super::super::strings::{greeting, tr};
use super::header;
use crate::core::view::BrowseView;
use crate::theme::{ColorDepth, TokenId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeTab {
    Albums,
    Artists,
    Playlists,
    Folders,
}

impl HomeTab {
    pub const LOCAL: [HomeTab; 4] = [HomeTab::Albums, HomeTab::Artists, HomeTab::Playlists, HomeTab::Folders];

    pub fn label(self, lang: crate::i18n::Lang) -> &'static str {
        match self {
            HomeTab::Albums => tr(lang, "专辑", "Albums"),
            HomeTab::Artists => tr(lang, "艺术家", "Artists"),
            HomeTab::Playlists => tr(lang, "歌单", "Playlists"),
            HomeTab::Folders => tr(lang, "文件夹", "Folders"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WallGeom {
    pub ncols: usize,
    pub card_w: u16,
    pub card_h: u16,
    pub art_h: u16,
    pub text_rows: u16,
    pub gap: u16,
    pub rows_visible: usize,
    pub per_page: usize,
    pub x0: u16,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HomeGeom {
    pub top: u16,
    pub content_x: u16,
    pub content_w: u16,
    pub cards_y: u16,
    pub cards_h: u16,
    pub tabs_y: u16,
    pub wall: Rect,
    pub strip_y: u16,
    pub wall_geom: Option<WallGeom>,
}

fn now_hour() -> u32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Local time offset from the TZ environment is overkill; use the local
    // clock through `libc::localtime_r` when available on unix.
    #[cfg(unix)]
    {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
        if !ptr.is_null() {
            return tm.tm_hour.clamp(0, 23) as u32;
        }
    }
    ((secs / 3600 + 8) % 24) as u32
}

pub fn geom(model: &Model, layout: &Layout) -> HomeGeom {
    let size = layout.size;
    let cols = layout.cols;
    let pad = size.pad();
    let top = if cols >= 68 { 2 } else { 1 };
    let content_x = pad;
    let content_w = cols.saturating_sub(pad * 2).max(1);
    let body_bottom = layout.body.y + layout.body.height;
    let banner = if model.banner.is_some() { 1 } else { 0 };
    let cards_y = top + 2 + banner;
    let cards_h = size.cards_height();
    let tabs_y = cards_y + cards_h + 1;
    let strip_h: u16 = if size.is_wide() { 2 } else { 0 };
    let strip_y = body_bottom.saturating_sub(strip_h);
    let wall_y = tabs_y + 1;
    let wall_h = strip_y.saturating_sub(wall_y).max(1);
    let wall = Rect::new(content_x, wall_y, content_w, wall_h);
    let wall_geom = if model.wall_mode() && model.source == Source::Local {
        let (ncols, card_w, art_h, text_rows) = size.wall_grid();
        let card_h = art_h + text_rows;
        let gap = if ncols > 1 {
            content_w.saturating_sub((ncols as u16) * card_w) / (ncols as u16 - 1)
        } else {
            0
        };
        let rows_visible = ((wall_h + 1) / (card_h + 1)).max(1) as usize;
        let per_page = ncols * rows_visible;
        Some(WallGeom {
            ncols,
            card_w,
            card_h,
            art_h,
            text_rows,
            gap,
            rows_visible,
            per_page,
            x0: content_x,
        })
    } else {
        None
    };
    HomeGeom {
        top,
        content_x,
        content_w,
        cards_y,
        cards_h,
        tabs_y,
        wall,
        strip_y,
        wall_geom,
    }
}

pub fn tab_rects(model: &Model, layout: &Layout) -> Vec<(Rect, HomeTab)> {
    let g = geom(model, layout);
    let mut out = Vec::new();
    if model.source == Source::Online {
        return out;
    }
    let y = g.tabs_y;
    let mut x = g.content_x;
    let items: Vec<(HomeTab, String)> = HomeTab::LOCAL
        .iter()
        .map(|tab| (*tab, format!(" {} ", tab.label(model.lang))))
        .collect();
    // Leading section marker "馆藏".
    let lead = format!("{} ", tr(model.lang, "馆藏", "Shelf"));
    x += text::width(&lead) as u16;
    for (tab, label) in items {
        let w = text::width(&label) as u16;
        if x + w > g.content_x + g.content_w {
            break;
        }
        out.push((Rect::new(x, y, w, 1), tab));
        x += w + 1;
    }
    out
}

/// Map a click at `(x, y)` to a wall item index.
pub fn card_at(model: &Model, layout: &Layout, x: u16, y: u16) -> Option<usize> {
    let g = geom(model, layout);
    let wg = g.wall_geom?;
    if !(g.wall.x <= x && x < g.wall.x + g.wall.width && g.wall.y <= y && y < g.wall.y + g.wall.height) {
        return None;
    }
    let row = ((y - g.wall.y) / (wg.card_h + 1)) as usize;
    if row >= wg.rows_visible {
        return None;
    }
    // Find the column by x.
    let mut col = None;
    for c in 0..wg.ncols {
        let cx = wg.x0 + (c as u16) * (wg.card_w + wg.gap);
        if x >= cx && x < cx + wg.card_w {
            col = Some(c);
            break;
        }
    }
    let col = col?;
    let count = model.home_count();
    if count == 0 {
        return None;
    }
    let first = (model.home_sel() / wg.per_page.max(1)) * wg.per_page;
    let index = first + row * wg.ncols + col;
    if index < count {
        Some(index)
    } else {
        None
    }
}

/// Geometry of the square-cover playlist wall: each tile is a square-ish cover
/// block (2:1 cells read as a square in a terminal) with up to two caption
/// rows underneath, in the spirit of the prototype's cover wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaylistGrid {
    /// Wall rect the grid was fitted into (after any reserved note row).
    pub area: Rect,
    pub ncols: usize,
    pub art_w: u16,
    pub art_h: u16,
    /// Caption rows under each cover (0 = compact single-row strip, 1 or 2).
    pub text_rows: u16,
    /// Cover height + caption rows.
    pub row_h: u16,
    pub gap_y: u16,
    /// Column pitch: distance between two tiles' left edges.
    pub pitch_x: u16,
    /// Caption width; never reaches into the next column.
    pub text_w: u16,
    /// Clickable tile width (cover block + caption block).
    pub hit_w: u16,
    pub off_x: u16,
    pub y0: u16,
    pub rows_visible: usize,
    pub per_page: usize,
    /// Single-row XS mode: small square blocks on the left, selected caption
    /// inline to their right.
    pub compact: bool,
}

impl Default for PlaylistGrid {
    fn default() -> Self {
        Self {
            area: Rect::new(0, 0, 0, 0),
            ncols: 0,
            art_w: 0,
            art_h: 0,
            text_rows: 0,
            row_h: 0,
            gap_y: 0,
            pitch_x: 0,
            text_w: 0,
            hit_w: 0,
            off_x: 0,
            y0: 0,
            rows_visible: 0,
            per_page: 0,
            compact: false,
        }
    }
}

impl PlaylistGrid {
    /// Bounding box of one tile slot on the current page: cover block plus the
    /// caption rows below it (also the click target).
    pub fn tile_rect(&self, slot: usize) -> Rect {
        if self.ncols == 0 || self.pitch_x == 0 || slot >= self.per_page {
            return Rect::new(0, 0, 0, 0);
        }
        let row = slot / self.ncols;
        let col = slot % self.ncols;
        let x = self.off_x + (col as u16) * self.pitch_x;
        let y = self.y0 + (row as u16) * (self.row_h + self.gap_y);
        Rect::new(x, y, self.hit_w, self.row_h)
    }

    /// Cover-art block inside a tile slot.
    pub fn art_rect(&self, slot: usize) -> Rect {
        let tile = self.tile_rect(slot);
        Rect::new(tile.x, tile.y, self.art_w.min(tile.width), self.art_h.min(tile.height))
    }

    /// Map a point to the tile slot whose cover block or caption contains it.
    pub fn slot_at(&self, x: u16, y: u16) -> Option<usize> {
        if self.ncols == 0 || self.per_page == 0 || self.pitch_x == 0 || self.row_h == 0 {
            return None;
        }
        let area = self.area;
        if x < area.x || x >= area.x + area.width || y < area.y || y >= area.y + area.height {
            return None;
        }
        if y < self.y0 || x < self.off_x {
            return None;
        }
        let row_pitch = self.row_h + self.gap_y;
        let row = ((y - self.y0) / row_pitch) as usize;
        if row >= self.rows_visible {
            return None;
        }
        let row_y = self.y0 + (row as u16) * row_pitch;
        if y >= row_y + self.row_h {
            return None;
        }
        let col = ((x - self.off_x) / self.pitch_x) as usize;
        if col >= self.ncols {
            return None;
        }
        let col_x = self.off_x + (col as u16) * self.pitch_x;
        if x >= col_x + self.hit_w {
            return None;
        }
        let slot = row * self.ncols + col;
        (slot < self.per_page).then_some(slot)
    }
}

/// Fit the playlist tile grid into `wall` for a breakpoint.
///
/// Columns follow the cover-wall family (6/6/5/3/4); cover art keeps the
/// terminal's ~1:2 cell aspect (`art_w = 2 * art_h` reads as a square) and
/// shrinks when the wall is short. When only one row is left (XS 46x12) the
/// grid degrades to a compact strip of small square blocks with the selected
/// playlist's caption inline on the right.
pub fn playlist_grid(wall: Rect, size: SizeClass) -> PlaylistGrid {
    // (columns, cover rows, cover columns, caption rows) per breakpoint.
    let (base_cols, base_art_h, base_art_w, base_text): (usize, u16, u16, u16) = match size {
        SizeClass::L => (6, 8, 16, 2),
        SizeClass::M => (6, 6, 12, 2),
        SizeClass::S => (5, 3, 6, 2),
        SizeClass::C => (3, 6, 12, 2),
        SizeClass::Xs => (4, 3, 6, 2),
        SizeClass::TooSmall => return PlaylistGrid::default(),
    };
    if wall.width == 0 || wall.height == 0 {
        return PlaylistGrid::default();
    }
    let gap_y: u16 = 1;
    // Caption rows first (2 -> 1 -> 0), then shrink the cover to what is left.
    let text_rows = base_text.min(wall.height.saturating_sub(1));
    let art_h = base_art_h.min(wall.height.saturating_sub(text_rows)).max(1);
    let art_w = base_art_w.min(art_h.saturating_mul(2)).min(wall.width).max(1);
    let row_h = art_h + text_rows;
    let rows_visible = (((wall.height + gap_y) / (row_h + gap_y)).max(1)) as usize;
    if text_rows == 0 {
        // Single-row (XS) strip: square blocks on the left, caption to the right.
        let by_width = (wall.width as usize) / (art_w as usize + 1).max(1);
        let ncols = (wall.width as usize / 8).clamp(1, 6).min(by_width).max(1);
        let pitch_x = art_w + 1;
        let hit_w = pitch_x.min(wall.width);
        return PlaylistGrid {
            area: wall,
            ncols,
            art_w,
            art_h,
            text_rows,
            row_h,
            gap_y,
            pitch_x,
            text_w: 0,
            hit_w,
            off_x: wall.x,
            y0: wall.y,
            rows_visible: 1,
            per_page: ncols,
            compact: true,
        };
    }
    let max_cols = ((wall.width + 2) / (art_w + 2)).max(1) as usize;
    let ncols = base_cols.min(max_cols).max(1);
    let pitch_x = (wall.width / ncols as u16).max(1);
    let text_w = if ncols > 1 { pitch_x.saturating_sub(1).max(1) } else { wall.width };
    let off_x = wall.x + (wall.width.saturating_sub(ncols as u16 * pitch_x)) / 2;
    PlaylistGrid {
        area: wall,
        ncols,
        art_w: art_w.min(text_w).max(1),
        art_h,
        text_rows,
        row_h,
        gap_y,
        pitch_x,
        text_w,
        hit_w: text_w,
        off_x,
        y0: wall.y,
        rows_visible,
        per_page: ncols * rows_visible,
        compact: false,
    }
}

/// Map a click at `(x, y)` to a list row index (list mode), or to a playlist
/// tile index on the local "Playlists" tab (tile grid mode).
pub fn row_at(model: &Model, layout: &Layout, x: u16, y: u16) -> Option<usize> {
    let g = geom(model, layout);
    if y < g.wall.y || y >= g.wall.y + g.wall.height {
        return None;
    }
    if model.home_playlists {
        let count = model.playlists.len();
        if count == 0 {
            return None;
        }
        let grid = playlist_grid(g.wall, layout.size);
        let slot = grid.slot_at(x, y)?;
        let sel = model.home_playlist_sel.min(count - 1);
        let first = (sel / grid.per_page.max(1)) * grid.per_page;
        let index = first + slot;
        return (index < count).then_some(index);
    }
    let index = model.offset + (y - g.wall.y) as usize;
    if index < model.home_count() {
        Some(index)
    } else {
        None
    }
}

/// Mouse hit targets on the online home (account strip, tabs, cards, rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineHit {
    Login,
    Tab(usize),
    Card(usize),
    Row(usize),
}

/// Playlist list of the active online home tab (recommendations / mine).
fn online_home_list(model: &Model) -> &[crate::daemon::OnlinePlaylistDto] {
    match model.online.home.tab {
        crate::tui::online::ONLINE_TAB_RECOMMENDED => &model.online.home.recommended,
        crate::tui::online::ONLINE_TAB_MINE => &model.online.home.playlists,
        _ => &[],
    }
}

fn online_list_offset_for(len: usize, sel: usize, visible: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let sel = sel.min(len - 1);
    let visible = visible.max(1);
    let off = if sel >= visible { sel + 1 - visible } else { 0 };
    off.min(len.saturating_sub(visible))
}

fn online_list_offset(model: &Model, visible: usize) -> usize {
    let len = online_home_list(model).len();
    online_list_offset_for(len, model.online.home.sel, visible)
}

/// Bottom note row (load-more / refresh state) of the active online wall.
fn online_grid_note(model: &Model) -> Option<String> {
    let lang = model.lang;
    let h = &model.online.home;
    match h.tab {
        crate::tui::online::ONLINE_TAB_MINE => {
            if h.loading {
                Some(tr(lang, "正在加载更多…", "Loading more…").to_string())
            } else if h.has_more {
                Some(tr(lang, "↓ 更多", "↓ more").to_string())
            } else {
                None
            }
        }
        crate::tui::online::ONLINE_TAB_RECOMMENDED => {
            if h.rec_loading && !h.recommended.is_empty() {
                Some(tr(lang, "正在刷新推荐…", "Refreshing…").to_string())
            } else if h.rec_error.is_some() && !h.recommended.is_empty() {
                Some(tr(lang, "刷新失败 · r 重试", "Refresh failed · r retry").to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn online_mine_note(model: &Model) -> bool {
    online_grid_note(model).is_some()
}

/// Visible wall rect of the online grid: an expired session still keeps the
/// public recommendations browsable below a one-line warning.
fn online_wall_content_area(model: &Model, g: &HomeGeom) -> Rect {
    let mut area = g.wall;
    if model.online.home.tab == crate::tui::online::ONLINE_TAB_RECOMMENDED
        && model.online.expired()
        && area.height > 1
    {
        area.y += 1;
        area.height -= 1;
    }
    area
}

/// Tile grid of the active online playlist tab (recommended / mine). When a
/// bottom note is shown, the last wall row is reserved so captions never
/// collide with it.
fn online_mine_grid(model: &Model, layout: &Layout, g: &HomeGeom) -> PlaylistGrid {
    let area = online_wall_content_area(model, g);
    let full = playlist_grid(area, layout.size);
    if online_mine_note(model) && !full.compact && area.height > 1 {
        let reduced = Rect::new(area.x, area.y, area.width, area.height - 1);
        playlist_grid(reduced, layout.size)
    } else {
        full
    }
}

/// Shelf tabs of the online room.
pub fn online_tab_rects(model: &Model, layout: &Layout) -> Vec<(Rect, usize)> {
    let mut out = Vec::new();
    if model.source != Source::Online {
        return out;
    }
    let g = geom(model, layout);
    let y = g.tabs_y;
    let mut x = g.content_x;
    let end = g.content_x + g.content_w;
    for i in 0..crate::tui::online::ONLINE_TABS.len() {
        let label = crate::tui::online::online_tab_label(model.lang, i);
        let piece = format!(" {label} ");
        let w = text::width(&piece) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, y, w, 1), i));
        x += w + 1;
    }
    out
}

fn online_login_label(model: &Model) -> String {
    let lang = model.lang;
    let label = match &model.online.auth {
        crate::daemon::OnlineAuthState::LoggedIn { .. } => return String::new(),
        crate::daemon::OnlineAuthState::Expired { .. } => tr(lang, "重新登录", "Sign in again"),
        crate::daemon::OnlineAuthState::LoggedOut => {
            if model.online.loaded && !model.online.enabled {
                tr(lang, "登录并启用", "Sign in & enable")
            } else {
                tr(lang, "登录网易云", "Sign in")
            }
        }
    };
    format!(" {label} ")
}

/// Button rect of the online sign-in / re-login prompt (row above the cards).
pub fn online_login_rect(model: &Model, layout: &Layout) -> Option<Rect> {
    if model.source != Source::Online {
        return None;
    }
    let label = online_login_label(model);
    if label.is_empty() {
        return None;
    }
    let g = geom(model, layout);
    let w = text::width(&label) as u16;
    if w > g.content_w {
        return None;
    }
    Some(Rect::new(g.content_x, g.cards_y.saturating_sub(1), w, 1))
}

fn online_expired_relogin_rect(model: &Model, layout: &Layout) -> Option<Rect> {
    if model.source != Source::Online || !model.online.expired() {
        return None;
    }
    let g = geom(model, layout);
    let label = format!(" {} ", tr(model.lang, "重新登录", "Sign in again"));
    let w = text::width(&label) as u16;
    if w + 2 > g.wall.width {
        return None;
    }
    Some(Rect::new(g.wall.x + g.wall.width.saturating_sub(w), g.wall.y, w, 1))
}

fn online_card_rects(_model: &Model, layout: &Layout, g: &HomeGeom) -> Vec<(Rect, usize)> {
    let size = layout.size;
    let n = size.card_count();
    let logical: Vec<usize> = if n <= 1 { vec![2] } else { (0..n).collect() };
    let gap: u16 = 2;
    let slots = logical.len() as u16;
    let card_w = if slots <= 1 {
        g.content_w
    } else {
        g.content_w.saturating_sub(gap * (slots - 1)) / slots
    };
    logical
        .into_iter()
        .enumerate()
        .map(|(slot, index)| {
            let x = g.content_x + (slot as u16) * (card_w + gap);
            (Rect::new(x, g.cards_y, card_w, g.cards_h), index)
        })
        .collect()
}

/// All clickable rectangles on the online home.
pub fn online_hit_rects(model: &Model, layout: &Layout) -> Vec<(Rect, OnlineHit)> {
    let mut out = Vec::new();
    if model.source != Source::Online {
        return out;
    }
    let g = geom(model, layout);
    if let Some(rect) = online_login_rect(model, layout) {
        out.push((rect, OnlineHit::Login));
    }
    if let Some(rect) = online_expired_relogin_rect(model, layout) {
        out.push((rect, OnlineHit::Login));
    }
    for (rect, i) in online_tab_rects(model, layout) {
        out.push((rect, OnlineHit::Tab(i)));
    }
    for (rect, logical) in online_card_rects(model, layout, &g) {
        if rect.height > 0 {
            out.push((rect, OnlineHit::Card(logical)));
        }
    }
    let o = &model.online;
    let tab = o.home.tab;
    if o.loaded && !o.enabled {
        return out;
    }
    if matches!(
        tab,
        crate::tui::online::ONLINE_TAB_DAILY | crate::tui::online::ONLINE_TAB_RADIO
    ) {
        if g.wall.width > 0 && g.wall.height > 0 {
            out.push((g.wall, OnlineHit::Row(0)));
        }
        return out;
    }
    let list: &[crate::daemon::OnlinePlaylistDto] = match tab {
        crate::tui::online::ONLINE_TAB_RECOMMENDED => {
            if !(o.loaded && o.enabled) {
                return out;
            }
            &o.home.recommended
        }
        crate::tui::online::ONLINE_TAB_MINE => {
            if !o.logged_in() {
                return out;
            }
            &o.home.playlists
        }
        _ => return out,
    };
    let len = list.len();
    if len > 0 {
        let grid = online_mine_grid(model, layout, &g);
        let offset = online_list_offset(model, grid.per_page);
        for slot in 0..grid.per_page {
            let index = offset + slot;
            if index >= len {
                break;
            }
            let rect = grid.tile_rect(slot);
            if rect.width == 0 || rect.height == 0 {
                break;
            }
            out.push((rect, OnlineHit::Row(index)));
        }
    }
    out
}

/// Map a click row to an online playlist index.
///
/// The "My playlists" shelf is drawn as tiles whose rectangular hit targets
/// (cover + caption) are reported by online_hit_rects as OnlineHit::Row; a
/// y-only fallback cannot identify a tile column, so there is none.
pub fn online_row_at(_model: &Model, _layout: &Layout, _y: u16) -> Option<usize> {
    None
}

fn fmt_num(n: usize) -> String {
    n.to_string()
}

pub fn draw(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let cols = layout.cols;
    let lang = model.lang;
    // Room surface: transparent when a Kitty backdrop layer is visible.
    if model.background_image_active {
        fill(buf, layout.full, ratatui::style::Style::default());
    } else {
        fill(buf, layout.full, super::surface_style(model, TokenId::TextPrimary, TokenId::BgBase));
    }
    header::draw_topbar(buf, model, cols);
    header::draw_rule(buf, model, cols);

    let g = geom(model, layout);
    let size = layout.size;

    // ---- banner (local error or state) ----------------------------------
    let mut body_top = g.top;
    if let Some(banner) = &model.banner {
        let y = g.top;
        let style = pal.pair(TokenId::StateWarning, TokenId::BgSurface);
        fill(buf, Rect::new(g.content_x, y, g.content_w, 1), style);
        put_text(buf, g.content_x + 1, y, g.content_w.saturating_sub(12), &format!("⚠ {}", banner.message), bold(style));
        put_right(buf, g.content_x + g.content_w, y, 10, tr(lang, "x 关闭", "x close"), pal.fg(TokenId::TextMuted));
        body_top += 1;
    }

    // ---- greeting + summary ---------------------------------------------
    let (hello, question) = greeting(lang, now_hour());
    let hello_style = bold(pal.fg(TokenId::TextPrimary));
    let q_style = pal.fg(TokenId::TextMuted);
    let mut gx = g.content_x;
    let w1 = put_text(buf, gx, body_top, g.content_w, hello, hello_style);
    gx += w1;
    if size.is_wide() || size == SizeClass::L || size == SizeClass::M {
        if gx + 1 < g.content_x + g.content_w {
            let _ = put_text(buf, gx + 1, body_top, g.content_w.saturating_sub(w1 + 1), question, q_style);
        }
    }
    let summary = if model.source == Source::Online {
        online_summary(model, lang)
    } else {
        let count = model.library.tracks.len();
        if count == 0 {
            tr_owned_lang(lang, "本地曲库 · 空", "Local library · empty")
        } else {
            tr_owned_lang(
                lang,
                &format!("本地曲库 · {} 首 · {} 张专辑", fmt_num(count), model.album_count()),
                &format!("Local library · {} tracks · {} albums", count, model.album_count()),
            )
        }
    };
    if size != SizeClass::Xs && cols >= 60 {
        let summary_w = text::width(&summary).min((g.content_w / 2) as usize) as u16;
        if gx + 4 + summary_w <= g.content_x + g.content_w + 1 || summary_w < g.content_w {
            put_right(buf, g.content_x + g.content_w, body_top, summary_w, &summary, pal.fg(TokenId::TextMuted));
        }
    }

    // ---- feature cards ---------------------------------------------------
    draw_cards(buf, model, ctx, &g);

    // ---- shelf tabs ------------------------------------------------------
    if model.source == Source::Local {
        let y = g.tabs_y;
        let lead = format!("{} ", tr(lang, "馆藏", "Shelf"));
        let _ = put_text(buf, g.content_x, y, g.content_w, &lead, pal.fg(TokenId::TextMuted));
        for (rect, tab) in tab_rects(model, layout) {
            let selected = match tab {
                HomeTab::Albums => model.view == BrowseView::Albums && !model.home_playlists,
                HomeTab::Artists => model.view == BrowseView::Artists && !model.home_playlists,
                HomeTab::Playlists => model.home_playlists,
                HomeTab::Folders => model.view == BrowseView::Folders && !model.home_playlists,
            };
            let style = if selected {
                palette_tag(pal, TokenId::AccentPrimary)
            } else {
                pal.fg(TokenId::TextSecondary)
            };
            let label = format!(" {} ", tab.label(lang));
            put_text(buf, rect.x, rect.y, rect.width, &label, style);
        }
        // Breadcrumb of the drill stack.
        if !model.drill.is_empty() {
            let crumb = format!("› {}", model.breadcrumb().join(" › "));
            let right_w = text::width(&crumb).min(g.content_w as usize / 2) as u16;
            put_right(buf, g.content_x + g.content_w, y, right_w, &crumb, pal.fg(TokenId::TextSecondary));
        } else if size.is_wide() {
            let sort = model.sort.unwrap_or(crate::config::LibrarySort::Album);
            let sort_label = format!("{} {} ▾", tr(lang, "排序", "Sort"), sort.as_str());
            let w = text::width(&sort_label) as u16;
            put_right(buf, g.content_x + g.content_w, y, w, &sort_label, pal.fg(TokenId::TextMuted));
        }
    }

    // ---- online room -----------------------------------------------------
    if model.source == Source::Online {
        draw_online(buf, model, ctx, &g);
        return;
    }

    // ---- empty / scanning ------------------------------------------------
    if model.library.tracks.is_empty() {
        draw_empty(buf, model, ctx, &g);
        return;
    }

    // ---- wall or list ----------------------------------------------------
    if model.wall_mode() {
        draw_wall(buf, model, ctx, &g);
    } else {
        draw_list(buf, model, ctx, &g);
    }

    // ---- playlist strip --------------------------------------------------
    if size.is_wide() {
        draw_strip(buf, model, ctx, &g);
    }
}

fn palette_tag(pal: &super::super::style::Palette, token: TokenId) -> Style {
    pal.tag(token)
}

fn tr_owned_lang(lang: crate::i18n::Lang, cn: &str, en: &str) -> String {
    match lang {
        crate::i18n::Lang::Cn => cn.to_string(),
        crate::i18n::Lang::En => en.to_string(),
    }
}

fn draw_cards(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let layout = ctx.layout;
    if model.source == Source::Online {
        for (rect, index) in online_card_rects(model, layout, g) {
            draw_card(buf, model, rect, index, model.lang);
        }
        return;
    }
    let size = layout.size;
    let n = size.card_count();
    let gap: u16 = 2;
    let card_w = if n <= 1 {
        g.content_w
    } else {
        g.content_w.saturating_sub(gap * (n as u16 - 1)) / n as u16
    };
    for i in 0..n {
        let x = g.content_x + (i as u16) * (card_w + gap);
        let rect = Rect::new(x, g.cards_y, card_w, g.cards_h);
        draw_card(buf, model, rect, i, model.lang);
    }
}

fn draw_online_card(buf: &mut Buffer, model: &Model, rect: Rect, index: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let x = rect.x + 1;
    let w = rect.width.saturating_sub(2);
    let accent = bold(pal.fg(TokenId::AccentPrimary));
    let title_style = bold(pal.fg(TokenId::TextPrimary));
    let sub_style = pal.fg(TokenId::TextSecondary);
    let muted = pal.fg(TokenId::TextMuted);
    let o = &model.online;
    let mut y = rect.y;
    let (cn, en) = match index {
        0 => ("每日推荐  DAILY", "Daily picks  DAILY"),
        1 => ("私人漫游  RADIO", "Personal radio  RADIO"),
        _ => ("我的歌单  MINE", "My playlists  MINE"),
    };
    put_text(buf, x, y, w, tr(lang, cn, en), accent);
    y += 2;
    let bottom = rect.y + rect.height;
    if y >= bottom {
        return;
    }
    if !o.logged_in() {
        if o.expired() {
            put_text(buf, x, y, w, tr(lang, "登录已过期", "Session expired"), bold(pal.fg(TokenId::StateWarning)));
            if y + 1 < bottom {
                put_text(buf, x, y + 1, w, tr(lang, "重新登录后解锁", "Sign in again to unlock"), muted);
            }
            return;
        }
        put_text(buf, x, y, w, tr(lang, "登录后解锁", "Sign in to unlock"), title_style);
        if y + 1 < bottom {
            let line = match index {
                0 => tr(lang, "每日 6:00 更新", "Updated daily at 6:00"),
                1 => tr(lang, "持续推荐 · 越听越准", "Endless recommendations"),
                _ => tr(lang, "凭据只存本机 · 不写入日志", "Credentials stay local · never logged"),
            };
            put_text(buf, x, y + 1, w, line, muted);
        }
        return;
    }
    match index {
        0 => {
            put_text(buf, x, y, w, tr(lang, "今日推荐", "Today's picks"), title_style);
            if y + 1 < bottom {
                put_text(buf, x, y + 1, w, tr(lang, "为你定制 · Enter 打开今日推荐", "Made for you · Enter to open today's picks"), sub_style);
            }
        }
        1 => {
            put_text(buf, x, y, w, tr(lang, "开始漫游", "Start radio"), title_style);
            if y + 1 < bottom {
                put_text(buf, x, y + 1, w, tr(lang, "持续推荐 · Enter 开始漫游", "Endless picks · Enter to start radio"), sub_style);
            }
        }
        _ => {
            let count = o.home.playlists.len();
            let line = if o.home.loading && count == 0 {
                tr(lang, "正在加载歌单…", "Loading playlists…").to_string()
            } else if let Some(total) = o.home.total {
                format!("{} / {} {}", count, total, tr(lang, "个歌单", "playlists"))
            } else {
                format!("{} {}", count, tr(lang, "个歌单", "playlists"))
            };
            put_text(buf, x, y, w, &line, title_style);
            if y + 1 < bottom {
                put_text(buf, x, y + 1, w, tr(lang, "Enter 打开我的歌单 · 支持翻页", "Enter opens My playlists · paginated"), sub_style);
            }
            if y + 2 < bottom {
                put_text(buf, x, y + 2, w, tr(lang, "歌单可播放全部、入队或下载", "Play, queue or download a playlist"), muted);
            }
        }
    }
}

fn draw_card(buf: &mut Buffer, model: &Model, rect: Rect, index: usize, lang: crate::i18n::Lang) {
    let pal = &model.palette;
    let surface = pal.pair(TokenId::TextPrimary, TokenId::BgSurface);
    clear_fill(buf, rect, surface);
    if rect.width < 8 || rect.height < 2 {
        return;
    }
    if model.source == Source::Online {
        draw_online_card(buf, model, rect, index);
        return;
    }
    let mut y = rect.y;
    let x = rect.x + 1;
    let w = rect.width.saturating_sub(2);
    let accent = bold(pal.fg(TokenId::AccentPrimary));
    let title_style = bold(pal.fg(TokenId::TextPrimary));
    let sub_style = pal.fg(TokenId::TextSecondary);
    let muted = pal.fg(TokenId::TextMuted);
    match index {
        0 => {
            put_text(buf, x, y, w, tr(lang, "继续听  CONTINUE", "Continue  CONTINUE"), accent);
            y += 1;
            let track = model.status.as_ref().and_then(|s| s.track.as_ref());
            let Some(track) = track else {
                put_text(buf, x, y, w, tr(lang, "还没有播放", "Nothing playing yet"), title_style);
                if y + 1 < rect.y + rect.height {
                    put_text(buf, x, y + 1, w, tr(lang, "在下方选一张专辑开始", "Pick an album below"), muted);
                }
                return;
            };
            put_text(buf, x, y, w, &track.title, title_style);
            y += 1;
            if y >= rect.y + rect.height {
                return;
            }
            put_text(buf, x, y, w, &format!("{} · {}", track.artist, track.album), sub_style);
            y += 1;
            if y >= rect.y + rect.height {
                return;
            }
            let pos = model.position_ms();
            let dur = model.duration_ms();
            let time = format!("{} / {}", super::fmt_time_config(pos, model.cfg.ui.time_format), super::fmt_time_config(dur, model.cfg.ui.time_format));
            let time_w = text::width(&time) as u16;
            let bar_w = w.saturating_sub(time_w + 2).max(1);
            draw_mini_bar(buf, x, y, bar_w, if dur == 0 { 0.0 } else { pos as f32 / dur as f32 }, pal);
            put_text(buf, x + bar_w + 1, y, time_w, &time, muted);
            y += 1;
            if y >= rect.y + rect.height {
                return;
            }
            let total = model.queue.queue_len.max(model.queue.items.len());
            let pos_q = model.queue.queue_pos.map(|p| p + 1).unwrap_or(0);
            let next = model
                .next_queue_track()
                .map(|t| format!(" · {} {}", tr(lang, "下一首", "Next"), t.title))
                .unwrap_or_default();
            let line = tr_owned_lang(
                lang,
                &format!("{} {}/{} · {} {}{}", tr(lang, "队列", "Queue"), pos_q, total, tr(lang, "待播", "ready"), next, ""),
                &format!("Queue {}/{} · ready{}", pos_q, total, next),
            );
            put_text(buf, x, y, w, &line, muted);
            if y + 1 < rect.y + rect.height {
                put_text(buf, x, y + 1, w, tr(lang, "Enter 播放 · Space 暂停 · Ctrl+F 舞台", "Enter play · Space pause · Ctrl+F stage"), muted);
            }
        }
        1 => {
            put_text(buf, x, y, w, tr(lang, "最近播放  RECENT", "Recent  RECENT"), accent);
            y += 1;
            let recent: Vec<&crate::daemon::QueueEntry> = model.queue.items.iter().filter(|e| !e.current).take(3).collect();
            if recent.is_empty() {
                put_text(buf, x, y, w, tr(lang, "还没有最近播放", "Nothing played recently"), muted);
            } else {
                for entry in recent {
                    if y >= rect.y + rect.height {
                        break;
                    }
                    put_text(buf, x, y, w, &format!("· {} — {}", entry.track.title, entry.track.artist), sub_style);
                    y += 1;
                }
            }
            if y < rect.y + rect.height {
                put_text(buf, x, y, w, tr(lang, "v 打开完整队列", "v opens the full queue"), muted);
            }
        }
        _ => {
            put_text(buf, x, y, w, tr(lang, "新入库  NEW", "New in  NEW"), accent);
            y += 1;
            let line = tr_owned_lang(
                lang,
                &format!("{} 首 · {} 张专辑", model.library.tracks.len(), model.album_count()),
                &format!("{} tracks · {} albums", model.library.tracks.len(), model.album_count()),
            );
            put_text(buf, x, y, w, &line, title_style);
            y += 1;
            if y < rect.y + rect.height {
                let latest = model
                    .snapshot
                    .tracks
                    .iter()
                    .rev()
                    .find(|t| !t.album.trim().is_empty())
                    .map(|t| t.album.clone())
                    .unwrap_or_else(|| tr(lang, "等待扫描", "Waiting for scan").to_string());
                put_text(buf, x, y, w, &format!("{} · {}", tr(lang, "最新专辑", "Latest album"), latest), sub_style);
                y += 1;
            }
            if y < rect.y + rect.height {
                put_text(buf, x, y, w, tr(lang, "F5 重扫 · Ctrl+O 添加文件夹", "F5 rescan · Ctrl+O add folder"), muted);
            }
        }
    }
}

fn draw_mini_bar(buf: &mut Buffer, x: u16, y: u16, w: u16, ratio: f32, pal: &super::super::style::Palette) {
    if w == 0 {
        return;
    }
    let ratio = ratio.clamp(0.0, 1.0);
    let head = ((ratio * (w.saturating_sub(1)) as f32).round() as u16).min(w.saturating_sub(1));
    for i in 0..w {
        let cell = &mut buf[(x + i, y)];
        if i < head {
            cell.set_symbol("━");
            cell.set_style(pal.fg(TokenId::ProgressPlayed));
        } else if i == head {
            cell.set_symbol("●");
            cell.set_style(pal.fg(TokenId::ProgressHead));
        } else {
            cell.set_symbol("─");
            cell.set_style(pal.fg(TokenId::ProgressTrack));
        }
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(17u64, |acc, b| acc.wrapping_mul(131).wrapping_add(*b as u64))
}

/// Deterministic geometric album art (half-block + shade pattern, no images).
fn draw_art(buf: &mut Buffer, rect: Rect, model: &Model, seed: u64, selected: bool) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let pal = &model.palette;
    let tokens = [
        TokenId::AccentPrimary,
        TokenId::AccentSecondary,
        TokenId::AccentTertiary,
        TokenId::SpectrumMid,
        TokenId::SpectrumHigh,
        TokenId::StateInfo,
    ];
    let base_bg = if selected {
        pal.color(TokenId::BgSelection)
    } else {
        pal.color(TokenId::BgSurface)
    };
    for yy in 0..rect.height {
        for xx in 0..rect.width {
            let h = seed.wrapping_add((xx as u64) * 7 + (yy as u64) * 13);
            let token = tokens[(h as usize) % tokens.len()];
            let fg = pal.color(token).unwrap_or(Color::Reset);
            let bg = pal.color(tokens[((h / 7) as usize + 2) % tokens.len()]).unwrap_or(Color::Reset);
            let glyph = if (xx + yy + (seed as u16)) % 3 == 0 { "▀" } else if (xx + yy) % 3 == 1 { "▓" } else { "░" };
            let cell = &mut buf[(rect.x + xx, rect.y + yy)];
            cell.set_symbol(glyph);
            let style = match base_bg {
                Some(bg_col) if glyph == "░" || glyph == "▓" => Style::default().fg(fg).bg(bg_col),
                _ => Style::default().fg(fg).bg(bg),
            };
            cell.set_style(style);
        }
    }
}

fn group_current(model: &Model, group: &crate::core::view::Group) -> bool {
    let Some(current) = model.current_path() else {
        return false;
    };
    group.track_indices.iter().any(|i| {
        model
            .snapshot
            .tracks
            .get(*i)
            .map(|t| t.path.to_string_lossy() == current.as_str())
            .unwrap_or(false)
    })
}

/// One visible slot of the local cover wall: the item index, the artwork
/// rectangle (clipped to the terminal bottom) and whether it is selected.
/// Shared by [`draw_wall`] and [`home_art_tiles`] so the Kitty art layer and
/// the drawn tiles use the exact same page window, break rules and rects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WallSlot {
    index: usize,
    art: Rect,
    selected: bool,
}

/// Visible slots of the local cover wall for the current page window.
fn wall_visible_slots(model: &Model, layout: &Layout, g: &HomeGeom) -> Vec<WallSlot> {
    let Some(wg) = g.wall_geom else {
        return Vec::new();
    };
    let count = model.home_count();
    let selected = model.home_sel();
    let first = (selected / wg.per_page.max(1)) * wg.per_page;
    let mut out = Vec::new();
    for slot in 0..wg.per_page {
        let index = first + slot;
        if index >= count {
            break;
        }
        let row = slot / wg.ncols;
        let col = slot % wg.ncols;
        if row >= wg.rows_visible {
            break;
        }
        let x = wg.x0 + (col as u16) * (wg.card_w + wg.gap);
        let y = g.wall.y + (row as u16) * (wg.card_h + 1);
        if y + wg.card_h > g.wall.y + g.wall.height + 1 {
            break;
        }
        if model.rows.get(index).is_none() {
            break;
        }
        let mut art = Rect::new(x, y, wg.card_w, wg.art_h);
        if y + wg.card_h > layout.rows {
            art.height = layout.rows.saturating_sub(y).min(wg.art_h);
        }
        if art.height == 0 {
            continue;
        }
        out.push(WallSlot {
            index,
            art,
            selected: index == selected,
        });
    }
    out
}

fn draw_wall(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let Some(wg) = g.wall_geom else {
        return;
    };
    let count = model.home_count();
    for slot in wall_visible_slots(model, layout, g) {
        let index = slot.index;
        let is_sel = slot.selected;
        let x = slot.art.x;
        let y = slot.art.y;
        // Folder tiles, local album tiles and artist tiles use the embedded
        // alto-clef icon as their default art; other groups keep the
        // geometric art.
        let (title, subtitle, seed, current, clef) = match model.rows.get(index) {
            Some(Row::Group(group)) => {
                let sub = if group.subtitle.is_empty() {
                    tr_owned_lang(lang, &format!("{} 首", group.track_indices.len()), &format!("{} tracks", group.track_indices.len()))
                } else {
                    group.subtitle.clone()
                };
                let clef = group.key.starts_with("folder:")
                    || group.key.starts_with("album:")
                    || group.key.starts_with("artist:");
                (group.title.clone(), sub, hash_bytes(group.key.as_bytes()), group_current(model, group), clef)
            }
            Some(Row::Track(i)) => {
                let t = model.snapshot.tracks.get(*i);
                let title = t.map(|t| t.display_title()).unwrap_or_default();
                let sub = t.map(|t| t.artist.clone()).unwrap_or_default();
                let seed = t.map(|t| hash_bytes(t.album.as_bytes())).unwrap_or(0);
                let current = model
                    .current_path()
                    .map(|p| t.map(|t| t.path.to_string_lossy() == p.as_str()).unwrap_or(false))
                    .unwrap_or(false);
                (title, sub, seed, current, false)
            }
            None => break,
        };
        let art = slot.art;
        if clef {
            clef_icon::draw_clef_icon(buf, art, model, is_sel);
        } else {
            draw_art(buf, art, model, seed, is_sel);
        }
        if current {
            let dot_style = Style::default()
                .fg(pal.color(TokenId::TextInverse).unwrap_or(Color::Black))
                .bg(pal.color(TokenId::StatePlaying).unwrap_or(Color::Green))
                .add_modifier(Modifier::BOLD);
            put_text(buf, art.x, art.y, 1, "●", dot_style);
        }
        if is_sel && wg.text_rows == 0 {
            // Selection outline via top-left marker.
            let mark = Style::default().fg(pal.color(TokenId::AccentPrimary).unwrap_or(Color::Red)).add_modifier(Modifier::BOLD);
            put_text(buf, art.x + art.width.saturating_sub(1), art.y, 1, "▍", mark);
        }
        if wg.text_rows > 0 {
            let ty = y + wg.art_h;
            let style = if is_sel {
                pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
            } else {
                super::surface_style(model, TokenId::TextPrimary, TokenId::BgBase)
            };
            let mut tx = x;
            if is_sel {
                put_text(buf, tx, ty, 1, "▍", bold(pal.fg(TokenId::AccentPrimary)));
                tx += 1;
                fill(buf, Rect::new(tx, ty, wg.card_w.saturating_sub(1), 1), pal.pair(TokenId::TextPrimary, TokenId::BgSelection));
            }
            put_text(buf, tx, ty, wg.card_w.saturating_sub(tx - x), &title, if is_sel { bold(style) } else { style });
            if wg.text_rows > 1 && ty + 1 < layout.rows {
                let sub_style = if is_sel {
                    pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
                } else {
                    pal.fg(TokenId::TextMuted)
                };
                put_text(buf, x, ty + 1, wg.card_w, &subtitle, sub_style);
            }
        }
    }
    if wg.text_rows == 0 && count > 0 {
        // XS: one caption line under the 4 small covers.
        let ty = g.wall.y + 3;
        if ty < layout.rows {
            let title = selected_title(model);
            put_text(buf, wg.x0, ty, g.content_w, &title, bold(pal.fg(TokenId::TextPrimary)));
        }
    }
}

/// The online playlist wall actually drawn on the current home frame:
/// visible list slice, grid and page offset. Returns None whenever
/// `draw_online` would show a gate / empty / error / disabled view instead
/// (daily & radio gates, disabled online, guest mine gate, empty or loading
/// lists), mirroring `draw_online` + `draw_online_recommended` exactly.
fn online_visible_playlist_wall<'a>(
    model: &'a Model,
    layout: &Layout,
    g: &HomeGeom,
) -> Option<(&'a [crate::daemon::OnlinePlaylistDto], PlaylistGrid, usize)> {
    let o = &model.online;
    if model.source != Source::Online {
        return None;
    }
    if g.wall.height < 1 || g.wall.width < 8 {
        return None;
    }
    let tab = o.home.tab;
    let recommended_tab = tab == crate::tui::online::ONLINE_TAB_RECOMMENDED;
    if o.expired() && !(recommended_tab && o.loaded && o.enabled) {
        return None;
    }
    if o.loaded && !o.enabled {
        return None;
    }
    let list: &[crate::daemon::OnlinePlaylistDto] = if recommended_tab {
        // draw_online_recommended: expired sessions still browse public picks
        // below the warning row; guests need the status loaded without error.
        let area = online_wall_content_area(model, g);
        if area.height < 1 || area.width < 8 {
            return None;
        }
        if !o.logged_in() && (o.status_error.is_some() || !o.loaded) {
            return None;
        }
        if o.home.recommended.is_empty() {
            return None;
        }
        &o.home.recommended
    } else if tab == crate::tui::online::ONLINE_TAB_MINE {
        if !o.logged_in() {
            return None;
        }
        if o.home.error.is_some() && o.home.playlists.is_empty() {
            return None;
        }
        if o.home.loading && o.home.playlists.is_empty() {
            return None;
        }
        if o.home.playlists.is_empty() {
            return None;
        }
        &o.home.playlists
    } else {
        // Daily / radio gates, albums / artists tabs or unknown tabs.
        return None;
    };
    let grid = online_mine_grid(model, layout, g);
    if grid.per_page == 0 {
        return None;
    }
    let sel = o.home.sel.min(list.len().saturating_sub(1));
    let offset = online_list_offset_for(list.len(), sel, grid.per_page);
    Some((list, grid, offset))
}

/// Visible home tiles that should receive the crisp Kitty artwork layer.
///
/// Pure read of `model` + `layout` (no side effects): the caller (App)
/// decides whether the home room is actually on screen and passes the result
/// to `HomeArtEngine::sync`. Geometry is shared with the draw paths:
/// - local cover wall (`model.wall_mode()`, not the local playlist grid):
///   the same visible page window, break rules and clipped art rects as
///   `draw_wall`; every `Row::Group` keyed `folder:` / `album:` / `artist:`
///   maps to `Clef`, while `Row::Track` (geometric art) is skipped;
/// - online `RECOMMENDED` / `MINE` playlist walls: the same grid, offset and
///   art rects as `draw_online_playlist_wall`; a visible playlist becomes
///   `Cover` when its local cover path is non-empty and its id is not in
///   `playlist_cover_failed`, otherwise `Clef`. Daily / radio gates, guest
///   gates, the local playlist grid and `Row::Track` yield no tiles.
pub fn home_art_tiles(model: &Model, layout: &Layout) -> Vec<HomeArtTile> {
    let mut out = Vec::new();
    let g = geom(model, layout);
    if model.source == Source::Online {
        let Some((list, grid, offset)) = online_visible_playlist_wall(model, layout, &g) else {
            return out;
        };
        for slot in 0..grid.per_page {
            let index = offset + slot;
            let Some(pl) = list.get(index) else {
                break;
            };
            let tile = grid.tile_rect(slot);
            if tile.width == 0 || tile.height == 0 {
                break;
            }
            let art = grid.art_rect(slot);
            if art.width == 0 || art.height == 0 {
                continue;
            }
            let source = match model.online.playlist_cover_paths.get(&pl.id) {
                Some(path)
                    if !path.trim().is_empty()
                        && !model.online.playlist_cover_failed.contains(&pl.id) =>
                {
                    HomeArtSource::Cover {
                        playlist_id: pl.id,
                        path: std::path::PathBuf::from(path),
                    }
                }
                _ => HomeArtSource::Clef,
            };
            out.push(HomeArtTile { rect: art, source });
        }
        return out;
    }
    if model.source != Source::Local {
        return out;
    }
    // draw() paints the empty / scanning state (and the local playlist grid
    // keeps its pixel style) instead of the cover wall.
    if model.home_playlists || model.library.tracks.is_empty() || !model.wall_mode() {
        return out;
    }
    for slot in wall_visible_slots(model, layout, &g) {
        let Some(Row::Group(group)) = model.rows.get(slot.index) else {
            continue;
        };
        if group.key.starts_with("folder:")
            || group.key.starts_with("album:")
            || group.key.starts_with("artist:")
        {
            out.push(HomeArtTile {
                rect: slot.art,
                source: HomeArtSource::Clef,
            });
        }
    }
    out
}

fn selected_title(model: &Model) -> String {
    match model.rows.get(model.home_sel()) {
        Some(Row::Track(i)) => model
            .snapshot
            .tracks
            .get(*i)
            .map(|t| format!("{} — {}", t.display_title(), t.artist))
            .unwrap_or_default(),
        Some(Row::Group(group)) => format!("{} · {}", group.title, group.subtitle),
        None => match model.playlists.get(model.home_playlist_sel) {
            Some(pl) => format!("{} · {} 首", pl.name, pl.entries),
            None => String::new(),
        },
    }
}

fn draw_list(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let pal = &model.palette;
    let lang = model.lang;
    let count = model.home_count();
    if count == 0 {
        draw_empty(buf, model, ctx, g);
        return;
    }
    // Local "Playlists" shelf: square cover tiles with captions underneath.
    if model.home_playlists {
        draw_playlist_tiles(buf, model, ctx, g);
        return;
    }
    let height = g.wall.height.max(1) as usize;
    let sel = model.home_sel();
    let offset = model.offset.min(count.saturating_sub(1));
    for row in 0..height {
        let index = offset + row;
        if index >= count {
            break;
        }
        let y = g.wall.y + row as u16;
        let is_sel = index == sel;
        let base = if is_sel {
            pal.pair(TokenId::TextPrimary, TokenId::BgSelection)
        } else {
            super::surface_style(model, TokenId::TextPrimary, TokenId::BgBase)
        };
        fill(buf, Rect::new(g.content_x, y, g.content_w, 1), base);
        let marker = if is_sel { "▸ " } else { "  " };
        let marker_style = if is_sel { bold(pal.fg(TokenId::AccentPrimary)) } else { base };
        put_text(buf, g.content_x, y, 2, marker, marker_style);
        let mut x = g.content_x + 2;
        let right_text: String;
        let title: String;
        let sub: String;
        match &model.rows[index] {
            Row::Track(i) => {
                let t = &model.snapshot.tracks[*i];
                let playing = model.current_path().map(|p| t.path.to_string_lossy() == p.as_str()).unwrap_or(false);
                title = format!("{}{}", if playing { "● " } else { "" }, t.display_title());
                sub = format!("{} · {}", t.artist, t.album);
                right_text = format!("{}", super::fmt_time_config(t.duration_ms, model.cfg.ui.time_format));
            }
            Row::Group(group) => {
                let current = group_current(model, group);
                title = format!("{}{}", if current { "● " } else { "" }, group.title);
                sub = if group.subtitle.is_empty() {
                    tr_owned_lang(lang, &format!("{} 首", group.track_indices.len()), &format!("{} tracks", group.track_indices.len()))
                } else {
                    group.subtitle.clone()
                };
                right_text = format!("{} {}", group.track_indices.len(), tr(lang, "首", "tracks"));
            }
        }
        let right_w = text::width(&right_text) as u16;
        let right_x = g.content_x + g.content_w - right_w;
        put_text(buf, right_x, y, right_w, &right_text, if is_sel { base } else { pal.fg(TokenId::TextMuted) });
        let title_w = text::width(&title) as u16;
        let max_title = right_x.saturating_sub(2 + x).min(title_w.max(1));
        let used = put_text(buf, x, y, max_title, &title, bold(base));
        x += used + 2;
        if x < right_x.saturating_sub(2) {
            let sub_style = if is_sel {
                pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
            } else {
                pal.fg(TokenId::TextSecondary)
            };
            put_text(buf, x, y, right_x.saturating_sub(1 + x), &sub, sub_style);
        }
    }
}

/// Local "Playlists" tab: square cover tiles with the playlist name and track
/// count underneath. The visible page always contains the selected playlist.
fn draw_playlist_tiles(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let count = model.playlists.len();
    if count == 0 {
        return;
    }
    let grid = playlist_grid(g.wall, layout.size);
    if grid.per_page == 0 {
        return;
    }
    let sel = model.home_playlist_sel.min(count - 1);
    let first = (sel / grid.per_page) * grid.per_page;
    for slot in 0..grid.per_page {
        let index = first + slot;
        let Some(pl) = model.playlists.get(index) else {
            break;
        };
        let tile = grid.tile_rect(slot);
        if tile.width == 0 || tile.height == 0 {
            break;
        }
        let is_sel = index == sel;
        let seed = hash_bytes(pl.name.as_bytes());
        let art = grid.art_rect(slot);
        draw_art(buf, art, model, seed, is_sel);
        if grid.compact {
            if is_sel {
                // Flatten the active block onto the selection colour so the
                // chosen tile stays obvious in the one-row strip.
                fill(buf, art, pal.pair(TokenId::TextPrimary, TokenId::BgSelection));
                let cap_x = grid.off_x + (grid.ncols as u16) * grid.pitch_x + 1;
                let cap_end = g.wall.x + g.wall.width;
                if cap_x < cap_end {
                    let count_label = format!("{} {}", pl.entries, tr(lang, "首", "tracks"));
                    draw_inline_caption(buf, cap_x, tile.y, cap_end - cap_x, &pl.name, &count_label, pal);
                }
            }
            continue;
        }
        let ty = tile.y + grid.art_h;
        if grid.text_rows == 0 || ty >= g.wall.y + g.wall.height {
            continue;
        }
        let sub = format!("{} {}", pl.entries, tr(lang, "首", "tracks"));
        draw_tile_caption(buf, model, tile.x, ty, grid.text_w, &pl.name, &sub, grid.text_rows, is_sel);
    }
}

/// Caption block under a tile (1 or 2 rows). Selected tiles get the cover-wall
/// highlight: a leading marker on a BgSelection band behind the title, and the
/// subtitle band painted too.
fn draw_tile_caption(
    buf: &mut Buffer,
    model: &Model,
    x: u16,
    y: u16,
    width: u16,
    title: &str,
    subtitle: &str,
    text_rows: u16,
    selected: bool,
) {
    if width == 0 || text_rows == 0 {
        return;
    }
    let pal = &model.palette;
    let area = *buf.area();
    if y < area.top() || y >= area.bottom() || x >= area.right() {
        return;
    }
    let width = width.min(area.right() - x);
    if width == 0 {
        return;
    }
    let title_style = if selected {
        bold(pal.pair(TokenId::TextPrimary, TokenId::BgSelection))
    } else {
        bold(super::surface_style(model, TokenId::TextPrimary, TokenId::BgBase))
    };
    let sub_style = if selected {
        pal.pair(TokenId::TextSecondary, TokenId::BgSelection)
    } else {
        pal.fg(TokenId::TextMuted)
    };
    let tx = if selected {
        fill(buf, Rect::new(x, y, width, 1), pal.pair(TokenId::TextPrimary, TokenId::BgSelection));
        put_text(buf, x, y, 1, "▍", bold(pal.fg(TokenId::AccentPrimary)));
        x + 1
    } else {
        x
    };
    let tw = width.saturating_sub(tx - x);
    if tw > 0 {
        put_text(buf, tx, y, tw, title, title_style);
    }
    if text_rows > 1 && y + 1 < area.bottom() {
        if selected {
            fill(buf, Rect::new(x, y + 1, width, 1), pal.pair(TokenId::TextSecondary, TokenId::BgSelection));
        }
        put_text(buf, x, y + 1, width, subtitle, sub_style);
    }
}

/// One-line caption used by the compact single-row grid: marker + title, then
/// " · subtitle" when the remaining width allows. The subtitle (track count)
/// is kept visible even for long titles when there is room for 3+ title columns.
fn draw_inline_caption(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    width: u16,
    title: &str,
    subtitle: &str,
    pal: &super::super::style::Palette,
) {
    let area = *buf.area();
    if width < 2 || y < area.top() || y >= area.bottom() || x >= area.right() {
        return;
    }
    let width = width.min(area.right() - x);
    if width < 2 {
        return;
    }
    put_text(buf, x, y, 1, "▍", bold(pal.fg(TokenId::AccentPrimary)));
    let tx = x + 1;
    let tw = width - 1;
    let title_style = bold(pal.fg(TokenId::TextPrimary));
    let tail = format!(" · {subtitle}");
    let tail_w = text::width(&tail) as u16;
    let title_max = tw.saturating_sub(tail_w);
    if title_max >= 3 {
        let used = put_text(buf, tx, y, title_max, title, title_style);
        if used < tw {
            put_text(buf, tx + used, y, tw - used, &tail, pal.fg(TokenId::TextMuted));
        }
    } else {
        put_text(buf, tx, y, tw, title, title_style);
    }
}

fn draw_strip(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let lang = model.lang;
    let y = g.strip_y + 1;
    if y >= layout.rows {
        return;
    }
    rule(buf, Rect::new(g.content_x, g.strip_y, g.content_w, 1), pal.fg(TokenId::BorderSubtle), "─");
    let right = tr(lang, "Ctrl+P 打开 · Ctrl+S 保存", "Ctrl+P open · Ctrl+S save");
    let right_w = text::width(right) as u16;
    let right_x = g.content_x + g.content_w - right_w;
    put_text(buf, right_x, y, right_w, right, pal.fg(TokenId::TextMuted));
    let mut x = g.content_x;
    let limit = right_x.saturating_sub(2);
    let lead = format!("{} ", tr(lang, "歌单", "Playlists"));
    x += put_text(buf, x, y, limit.saturating_sub(x), &lead, bold(pal.fg(TokenId::AccentSecondary)));
    if model.playlists.is_empty() {
        put_text(buf, x, y, limit.saturating_sub(x), tr(lang, "还没有播放列表 · Ctrl+S 保存当前队列", "No playlists yet · Ctrl+S saves the queue"), pal.fg(TokenId::TextMuted));
        return;
    }
    for (i, pl) in model.playlists.iter().enumerate() {
        if i >= 4 || x + 12 >= limit {
            break;
        }
        let piece = format!("▸ {} · {} {}", pl.name, pl.entries, tr(lang, "首", ""));
        let used = put_text(buf, x, y, limit.saturating_sub(x), &piece, pal.fg(TokenId::TextSecondary));
        x += used + 2;
    }
}

fn draw_empty(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let pal = &model.palette;
    let lang = model.lang;
    let area = g.wall;
    if area.height < 2 {
        return;
    }
    let mid = area.y + area.height / 2;
    if model.library.scanning {
        put_center(buf, area, mid.saturating_sub(1), tr(lang, "正在扫描曲库…", "Scanning the library…"), bold(pal.fg(TokenId::TextPrimary)));
        put_center(buf, area, mid, tr(lang, "曲目会陆续出现在这里", "Tracks will appear here"), pal.fg(TokenId::TextMuted));
        let bar_w = area.width.saturating_sub(8).min(40);
        let sx = area.x + area.width.saturating_sub(bar_w) / 2;
        for i in 0..bar_w {
            let cell = &mut buf[(sx + i, mid + 2)];
            cell.set_symbol(if i % 3 == 0 { "▒" } else { "░" });
            cell.set_style(pal.fg(TokenId::TextMuted));
        }
        return;
    }
    put_center(buf, area, mid.saturating_sub(2), tr(lang, "曲库是空的", "Your library is empty"), bold(pal.fg(TokenId::TextPrimary)));
    let hint = tr(
        lang,
        "Ctrl+O 选择文件夹 · F5 重扫 · Tab 去在线",
        "Ctrl+O choose folder · F5 rescan · Tab for online",
    );
    let _ = ctx;
    if area.height >= 4 {
        put_center(buf, area, mid, hint, pal.fg(TokenId::TextSecondary));
    }
    if area.height >= 6 {
        put_center(buf, area, mid + 2, tr(lang, "也可以直接把音乐目录作为参数启动 ymp", "Or start ymp with a music folder as argument"), pal.fg(TokenId::TextMuted));
    }
}

/// Draw one online playlist cover inside its tile: the decoded 24x24 RGB
/// thumbnail as half-blocks when truecolor is available, otherwise (missing,
/// loading, failed, ANSI / NO_COLOR) the same clef icon used by other walls.
fn draw_online_playlist_art(
    buf: &mut Buffer,
    rect: Rect,
    model: &Model,
    playlist: &crate::daemon::OnlinePlaylistDto,
    selected: bool,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let pal = &model.palette;
    if pal.paints() && pal.depth() == ColorDepth::Truecolor {
        if let Some(thumb) = model.online.playlist_thumbs.get(&playlist.id) {
            let tw = thumb.width as usize;
            let th = thumb.height as usize;
            if tw > 0 && th > 0 && thumb.pixels.len() == tw * th {
                let area = rect.intersection(*buf.area());
                let rw = rect.width.max(1) as usize;
                let rh = rect.height.max(1) as usize;
                for y in area.top()..area.bottom() {
                    let row = (y - rect.y) as usize;
                    let top_row = ((row * 2) * th / (rh * 2)).min(th - 1);
                    let bot_row = ((row * 2 + 1) * th / (rh * 2)).min(th - 1);
                    for x in area.left()..area.right() {
                        let col = ((x - rect.x) as usize * tw / rw).min(tw - 1);
                        let top = thumb.pixels[top_row * tw + col];
                        let bottom = thumb.pixels[bot_row * tw + col];
                        let cell = &mut buf[(x, y)];
                        cell.set_symbol("▀");
                        cell.set_style(
                            Style::default()
                                .fg(Color::Rgb(top[0], top[1], top[2]))
                                .bg(Color::Rgb(bottom[0], bottom[1], bottom[2])),
                        );
                    }
                }
                return;
            }
        }
    }
    clef_icon::draw_clef_icon(buf, rect, model, selected);
}

/// Track count label of an online playlist, e.g. "14 首" / "14 tracks".
fn online_playlist_count(pl: &crate::daemon::OnlinePlaylistDto, lang: crate::i18n::Lang) -> String {
    format!("{} {}", pl.track_count, tr(lang, "首", "tracks"))
}

/// Second caption line of an online playlist tile: creator + track count (plus
/// a short followed marker). Compact callers pass full = false and get just the
/// track count so the playlist name keeps its room.
fn online_playlist_subtitle(
    pl: &crate::daemon::OnlinePlaylistDto,
    lang: crate::i18n::Lang,
    full: bool,
) -> String {
    let mut out = String::new();
    if full {
        if let Some(creator) = pl.creator.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            out.push_str(creator);
            out.push_str(" · ");
        }
    }
    out.push_str(&online_playlist_count(pl, lang));
    if full && pl.subscribed == Some(true) {
        out.push_str(&tr_owned_lang(lang, " · 已收藏", " · followed"));
    }
    out
}

fn online_summary(model: &Model, lang: crate::i18n::Lang) -> String {
    let o = &model.online;
    let cn = match &o.auth {
        crate::daemon::OnlineAuthState::LoggedIn { account } => {
            let name = account.nickname.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "已登录".to_string());
            format!("网易云 · {name} · 本地曲库不受影响")
        }
        crate::daemon::OnlineAuthState::Expired { .. } => "网易云 · 登录已过期 · 本地曲库不受影响".to_string(),
        crate::daemon::OnlineAuthState::LoggedOut => {
            if o.loaded && !o.enabled {
                "网易云 · 未启用 · 本地曲库不受影响".to_string()
            } else {
                "网易云 · 未登录（游客）· 本地曲库不受影响".to_string()
            }
        }
    };
    let en = match &o.auth {
        crate::daemon::OnlineAuthState::LoggedIn { account } => {
            let name = account.nickname.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "signed in".to_string());
            format!("NetEase · {name} · local library unaffected")
        }
        crate::daemon::OnlineAuthState::Expired { .. } => "NetEase · session expired · local library unaffected".to_string(),
        crate::daemon::OnlineAuthState::LoggedOut => {
            if o.loaded && !o.enabled {
                "NetEase · off · local library unaffected".to_string()
            } else {
                "NetEase · signed out (guest) · local library unaffected".to_string()
            }
        }
    };
    tr_owned_lang(lang, &cn, &en)
}

/// Shared tile wall for the online playlist tabs (recommended / mine).
fn draw_online_playlist_wall(
    buf: &mut Buffer,
    model: &Model,
    layout: &Layout,
    g: &HomeGeom,
    list: &[crate::daemon::OnlinePlaylistDto],
    sel: usize,
    note: Option<&str>,
) {
    let pal = &model.palette;
    let lang = model.lang;
    if list.is_empty() {
        return;
    }
    let grid = online_mine_grid(model, layout, g);
    if grid.per_page == 0 {
        return;
    }
    let sel = sel.min(list.len().saturating_sub(1));
    let offset = online_list_offset_for(list.len(), sel, grid.per_page);
    for slot in 0..grid.per_page {
        let index = offset + slot;
        let Some(pl) = list.get(index) else {
            break;
        };
        let tile = grid.tile_rect(slot);
        if tile.width == 0 || tile.height == 0 {
            break;
        }
        let selected = index == sel;
        let art = grid.art_rect(slot);
        draw_online_playlist_art(buf, art, model, pl, selected);
        if grid.compact {
            if selected {
                let cap_x = grid.off_x + (grid.ncols as u16) * grid.pitch_x + 1;
                let cap_end = g.wall.x + g.wall.width;
                let reserve = note
                    .map(|n| text::width(n).min(g.wall.width as usize) as u16 + 2)
                    .unwrap_or(0);
                let cap_w = cap_end.saturating_sub(cap_x).saturating_sub(reserve);
                let count = online_playlist_count(pl, lang);
                draw_inline_caption(buf, cap_x, tile.y, cap_w, &pl.name, &count, pal);
            }
            continue;
        }
        let ty = tile.y + grid.art_h;
        if grid.text_rows == 0 || ty >= g.wall.y + g.wall.height {
            continue;
        }
        let sub = online_playlist_subtitle(pl, lang, grid.text_rows > 1);
        draw_tile_caption(buf, model, tile.x, ty, grid.text_w, &pl.name, &sub, grid.text_rows, selected);
    }
    if let Some(note) = note {
        let note = text::truncate(note, g.wall.width as usize);
        let yy = g.wall.y + g.wall.height.saturating_sub(1);
        put_right(
            buf,
            g.wall.x + g.wall.width,
            yy,
            text::width(&note).min(g.wall.width as usize) as u16,
            &note,
            pal.fg(TokenId::TextMuted),
        );
    }
}

/// Recommended playlists tab: public grid, browsable as a guest.
fn draw_online_recommended(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx, g: &HomeGeom) {
    let pal = &model.palette;
    let lang = model.lang;
    let o = &model.online;
    let area = online_wall_content_area(model, g);
    if area.height < 1 || area.width < 8 {
        return;
    }
    // Expired sessions still browse public recommendations under a warning row.
    if o.expired() {
        let style = pal.pair(TokenId::StateWarning, TokenId::BgSurface);
        fill(buf, Rect::new(g.wall.x, g.wall.y, g.wall.width, 1), style);
        let reserve = if online_expired_relogin_rect(model, ctx.layout).is_some() { 14 } else { 1 };
        put_text(
            buf,
            g.wall.x + 1,
            g.wall.y,
            g.wall.width.saturating_sub(reserve),
            tr(lang, "⚠ 登录已过期 · 推荐歌单仍可浏览", "⚠ Session expired · picks still browsable"),
            bold(style),
        );
        if let Some(r) = online_expired_relogin_rect(model, ctx.layout) {
            put_text(
                buf,
                r.x,
                r.y,
                r.width,
                &format!(" {} ", tr(lang, "重新登录", "Sign in again")),
                pal.tag(TokenId::StateWarning),
            );
        }
    }
    let mid = area.y + area.height / 2;
    if o.home.recommended.is_empty() {
        if o.home.rec_loading {
            put_center(buf, area, mid, tr(lang, "正在加载推荐歌单…", "Loading recommendations…"), pal.fg(TokenId::TextMuted));
            return;
        }
        if let Some(err) = &o.home.rec_error {
            put_center(buf, area, mid.saturating_sub(1), &err.message, bold(pal.fg(TokenId::StateDanger)));
            if area.height >= 3 {
                put_center(
                    buf,
                    area,
                    mid + 1,
                    tr(lang, "r 重试 · R 刷新 · s 在线设置 · Tab 回本地", "r retry · R refresh · s online settings · Tab to go local"),
                    pal.fg(TokenId::TextMuted),
                );
            }
            if (err.needs_login || err.not_enabled) && area.height >= 5 {
                put_center(buf, area, mid + 2, tr(lang, "Enter 登录网易云", "Enter to sign in"), pal.fg(TokenId::AccentSecondary));
            }
            return;
        }
        put_center(buf, area, mid.saturating_sub(1), tr(lang, "暂无推荐歌单", "No recommendations yet"), bold(pal.fg(TokenId::TextPrimary)));
        if area.height >= 4 {
            put_center(buf, area, mid + 1, tr(lang, "稍后再试 · R 刷新", "Try again later · R refresh"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    let note = online_grid_note(model);
    draw_online_playlist_wall(buf, model, ctx.layout, g, &o.home.recommended, o.home.sel, note.as_deref());
}

/// Centered panel for the Daily / Radio tabs (locked when signed out).
fn draw_online_gate_panel(buf: &mut Buffer, area: Rect, model: &Model, tab: usize) {
    let pal = &model.palette;
    let lang = model.lang;
    let h = area.height as usize;
    if h == 0 {
        return;
    }
    let logged_in = model.online.logged_in();
    let daily = tab == crate::tui::online::ONLINE_TAB_DAILY;
    let title = if daily {
        tr(lang, "每日推荐", "Daily picks").to_string()
    } else {
        tr(lang, "私人漫游", "Personal radio").to_string()
    };
    let desc = if daily {
        tr(lang, "每日 6:00 更新", "Updated daily at 6:00").to_string()
    } else {
        tr(lang, "持续推荐 · 越听越准", "Endless recommendations").to_string()
    };
    let action = if daily {
        tr(lang, "Enter 打开今日推荐", "Enter to open today's picks").to_string()
    } else {
        tr(lang, "Enter 开始漫游 · 持续推荐", "Enter to start radio · endless picks").to_string()
    };
    let title_style = bold(pal.fg(TokenId::TextPrimary));
    let lock_style = bold(pal.fg(TokenId::AccentSecondary));
    let action_style = bold(pal.fg(TokenId::AccentPrimary));
    let sub_style = pal.fg(TokenId::TextSecondary);
    let muted = pal.fg(TokenId::TextMuted);
    let lines: Vec<(String, Style)> = if logged_in {
        if h >= 4 {
            vec![
                (title.clone(), title_style),
                (desc, sub_style),
                (action, action_style),
                (tr(lang, "曲目在打开页面中查看与播放", "Tracks open in a full page to play").to_string(), muted),
            ]
        } else if h == 3 {
            vec![(title.clone(), title_style), (desc, sub_style), (action, action_style)]
        } else if h == 2 {
            vec![(title.clone(), title_style), (action, action_style)]
        } else {
            let one = if daily {
                tr_owned_lang(lang, "每日推荐 · Enter 打开", "Daily picks · Enter")
            } else {
                tr_owned_lang(lang, "私人漫游 · Enter 开始", "Personal radio · Enter")
            };
            vec![(one, title_style)]
        }
    } else if h >= 3 {
        let lock = tr(lang, "登录后解锁", "Sign in to unlock").to_string();
        let sign_in = if daily {
            tr(lang, "每日 6:00 更新 · Enter 登录", "Updated daily at 6:00 · Enter to sign in").to_string()
        } else {
            tr(lang, "持续推荐 · 越听越准 · Enter 登录", "Endless recommendations · Enter to sign in").to_string()
        };
        vec![(title.clone(), title_style), (lock, lock_style), (sign_in, sub_style)]
    } else if h == 2 {
        let one = if daily {
            tr(lang, "登录后解锁 · Enter 登录 · 每日 6:00 更新", "Sign in to unlock · Enter · daily at 6:00").to_string()
        } else {
            tr(lang, "登录后解锁 · Enter 登录 · 持续推荐", "Sign in to unlock · Enter · endless picks").to_string()
        };
        vec![(title.clone(), title_style), (one, lock_style)]
    } else {
        let one = if daily {
            tr(lang, "每日推荐 · 登录后解锁 · Enter 登录", "Daily picks · Sign in · Enter").to_string()
        } else {
            tr(lang, "私人漫游 · 登录后解锁 · Enter 登录", "Personal radio · Sign in · Enter").to_string()
        };
        vec![(one, title_style)]
    };
    let n = lines.len().min(h);
    let start = area.y + (area.height - n as u16) / 2;
    for (i, (line, style)) in lines.iter().take(n).enumerate() {
        put_center(buf, area, start + i as u16, line, *style);
    }
}

fn draw_online(buf: &mut Buffer, model: &Model, _ctx: &super::DrawCtx, g: &HomeGeom) {
    let pal = &model.palette;
    let lang = model.lang;
    let o = &model.online;
    // Account strip (row between greeting and cards).
    let strip_y = g.cards_y.saturating_sub(1);
    if let Some(rect) = online_login_rect(model, _ctx.layout) {
        let label = online_login_label(model);
        let style = if o.expired() {
            pal.tag(TokenId::StateWarning)
        } else {
            pal.tag(TokenId::AccentPrimary)
        };
        put_text(buf, rect.x, rect.y, rect.width, &label, style);
        let hint_x = rect.x + rect.width + 2;
        let hint = if o.expired() {
            tr(lang, "登录已过期 · 重新登录后恢复在线内容", "Session expired · sign in again to restore online content")
        } else if o.loaded && !o.enabled {
            tr(lang, "在线音乐未启用 · 登录后会启用；本地曲库不受影响", "Online is off · signing in enables it; local library unaffected")
        } else if !o.loaded {
            tr(lang, "推荐歌单可直接浏览 · 登录解锁每日推荐、私人漫游与我的歌单", "Recommendations are open · sign in for daily picks, radio and your playlists")
        } else {
            tr(lang, "仅登录后启用在线 · 凭据只存本机 · 本地曲库照常可用", "Enables online after sign-in · credentials stay local · local library unaffected")
        };
        if hint_x < g.content_x + g.content_w {
            put_text(buf, hint_x, strip_y, (g.content_x + g.content_w).saturating_sub(hint_x), hint, pal.fg(TokenId::TextSecondary));
        }
    } else {
        let name = o.nickname().unwrap_or(tr(lang, "已登录", "Signed in"));
        let used = put_text(buf, g.content_x, strip_y, g.content_w, &format!("● {name}"), bold(pal.fg(TokenId::StateSuccess)));
        let note = if o.home.tab == crate::tui::online::ONLINE_TAB_MINE && !o.home.playlists.is_empty() {
            tr_owned_lang(
                lang,
                &format!("{} 个歌单 · Enter 打开 · ↓ 更多", o.home.playlists.len()),
                &format!("{} playlists · Enter opens · ↓ more", o.home.playlists.len()),
            )
        } else if o.home.tab == crate::tui::online::ONLINE_TAB_RECOMMENDED && !o.home.recommended.is_empty() {
            tr_owned_lang(
                lang,
                &format!("{} 个推荐歌单 · Enter 打开 · R 刷新", o.home.recommended.len()),
                &format!("{} picks · Enter opens · R refresh", o.home.recommended.len()),
            )
        } else {
            tr_owned_lang(lang, "在线 · 点右上角账号可切换 / 登出", "Online · use the top-right account to switch or sign out")
        };
        if g.content_x + used + 2 < g.content_x + g.content_w {
            put_text(buf, g.content_x + used + 2, strip_y, g.content_w.saturating_sub(used + 2), &note, pal.fg(TokenId::TextMuted));
        }
    }
    // Shelf tabs.
    for (rect, i) in online_tab_rects(model, _ctx.layout) {
        let selected = i == o.home.tab;
        let style = if selected {
            pal.tag(TokenId::AccentPrimary)
        } else {
            pal.fg(TokenId::TextSecondary)
        };
        let label = crate::tui::online::online_tab_label(lang, i);
        put_text(buf, rect.x, rect.y, rect.width, &format!(" {label} "), style);
    }
    let area = g.wall;
    if area.height < 1 || area.width < 8 {
        return;
    }
    let tab = o.home.tab;
    let recommended_tab = tab == crate::tui::online::ONLINE_TAB_RECOMMENDED;
    let daily_or_radio = matches!(
        tab,
        crate::tui::online::ONLINE_TAB_DAILY | crate::tui::online::ONLINE_TAB_RADIO
    );
    // Expired: inline banner + re-login; public recommendations stay open.
    if o.expired() && !(recommended_tab && o.loaded && o.enabled) {
        let style = pal.pair(TokenId::StateWarning, TokenId::BgSurface);
        fill(buf, Rect::new(area.x, area.y, area.width, 1), style);
        let note = tr(lang, "⚠ 登录已过期 · 在线内容已暂停 · 本地曲库不受影响", "⚠ Session expired · online paused · local library unaffected");
        let reserve = if online_expired_relogin_rect(model, _ctx.layout).is_some() { 14 } else { 1 };
        put_text(buf, area.x + 1, area.y, area.width.saturating_sub(reserve), note, bold(style));
        if let Some(r) = online_expired_relogin_rect(model, _ctx.layout) {
            put_text(buf, r.x, r.y, r.width, &format!(" {} ", tr(lang, "重新登录", "Sign in again")), pal.tag(TokenId::StateWarning));
        }
        if area.height >= 3 {
            let mid = area.y + area.height / 2;
            put_center(buf, area, mid, tr(lang, "Enter 重新登录 · Tab 回本地", "Enter to sign in · Tab to go local"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    // Disabled online: the not-enabled view wins over every shelf tab.
    if o.loaded && !o.enabled {
        let mid = area.y + area.height / 2;
        put_center(buf, area, mid.saturating_sub(1), tr(lang, "网易云音乐未启用", "NetEase Music is off"), bold(pal.fg(TokenId::TextPrimary)));
        if area.height >= 4 {
            put_center(buf, area, mid + 1, tr(lang, "Enter 登录并启用 · s 在线设置 · Tab 回本地", "Enter to sign in & enable · s online settings · Tab to go local"), pal.fg(TokenId::TextSecondary));
        }
        return;
    }
    if !o.logged_in() {
        if let Some(err) = &o.status_error {
            let mid = area.y + area.height / 2;
            put_center(buf, area, mid.saturating_sub(1), &err.message, bold(pal.fg(TokenId::StateDanger)));
            put_center(buf, area, mid + 1, tr(lang, "r 重试 · Tab 回本地", "r retry · Tab to go local"), pal.fg(TokenId::TextMuted));
            return;
        }
        if !o.loaded {
            put_center(buf, area, area.y + area.height / 2, tr(lang, "正在读取网易云状态…", "Checking NetEase status…"), pal.fg(TokenId::TextMuted));
            return;
        }
        if recommended_tab {
            draw_online_recommended(buf, model, _ctx, g);
            return;
        }
        if daily_or_radio {
            draw_online_gate_panel(buf, online_wall_content_area(model, g), model, tab);
            return;
        }
        if let Some(err) = &o.home.error {
            let mid = area.y + area.height / 2;
            put_center(buf, area, mid.saturating_sub(1), &err.message, bold(pal.fg(TokenId::StateDanger)));
            put_center(buf, area, mid + 1, tr(lang, "r 重试 · s 在线设置 · Tab 回本地", "r retry · s online settings · Tab to go local"), pal.fg(TokenId::TextMuted));
            if (err.needs_login || err.not_enabled) && area.height >= 5 {
                put_center(buf, area, mid + 2, tr(lang, "Enter 登录网易云", "Enter to sign in"), pal.fg(TokenId::AccentSecondary));
            }
            return;
        }
        let mid = area.y + area.height / 2;
        put_center(buf, area, mid.saturating_sub(1), tr(lang, "网易云未登录（游客）", "Not signed in to NetEase (guest)"), bold(pal.fg(TokenId::TextPrimary)));
        if area.height >= 4 {
            put_center(buf, area, mid + 1, tr(lang, "Enter 登录 · / 可匿名搜索 · 本地曲库照常可用", "Enter to sign in · / searches as guest · local library works as usual"), pal.fg(TokenId::TextSecondary));
        }
        if area.height >= 6 {
            put_center(buf, area, mid + 2, tr(lang, "Tab 回到本地 · s 打开在线设置", "Tab goes local · s opens online settings"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    // Signed in.
    if recommended_tab {
        draw_online_recommended(buf, model, _ctx, g);
        return;
    }
    if daily_or_radio {
        draw_online_gate_panel(buf, online_wall_content_area(model, g), model, tab);
        return;
    }
    if tab != crate::tui::online::ONLINE_TAB_MINE {
        return;
    }
    if let Some(err) = &o.home.error {
        if o.home.playlists.is_empty() {
            let mid = area.y + area.height / 2;
            put_center(buf, area, mid.saturating_sub(1), &err.message, bold(pal.fg(TokenId::StateDanger)));
            put_center(buf, area, mid + 1, tr(lang, "r 重试 · s 在线设置 · Tab 回本地", "r retry · s online settings · Tab to go local"), pal.fg(TokenId::TextMuted));
            return;
        }
    }
    if o.home.loading && o.home.playlists.is_empty() {
        put_center(buf, area, area.y + area.height / 2, tr(lang, "正在加载歌单…", "Loading playlists…"), pal.fg(TokenId::TextMuted));
        return;
    }
    if o.home.playlists.is_empty() {
        let mid = area.y + area.height / 2;
        put_center(buf, area, mid.saturating_sub(1), tr(lang, "还没有歌单", "No playlists yet"), bold(pal.fg(TokenId::TextPrimary)));
        if area.height >= 4 {
            put_center(buf, area, mid + 1, tr(lang, "在网易云里创建或收藏歌单后会出现在这里 · R 刷新", "Create or follow playlists in NetEase to see them here · R refresh"), pal.fg(TokenId::TextMuted));
        }
        return;
    }
    let note = online_grid_note(model);
    draw_online_playlist_wall(buf, model, _ctx.layout, g, &o.home.playlists, o.home.sel, note.as_deref());
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;
    use crate::config::Config;
    use crate::core::CoverRef;
    use crate::daemon::{
        LibraryTrack, LibraryView, OnlineAccountInfo, OnlineAuthState, OnlinePlaylistDto, PlaylistInfo,
    };
    use crate::graphics::Protocol;
    use crate::i18n::Lang;
    use crate::term::Caps;
    use crate::theme::{self, ColorDepth};
    use crate::tui::cover::CoverEngine;
    use crate::tui::input::KeyMap;
    use crate::tui::layout::LayoutOpts;
    use crate::tui::model::{ModelInit, Source};
    use crate::tui::online::{HomeState, ONLINE_TAB_MINE};
    use crate::tui::style::{Glyphs, Palette};

    fn caps() -> Caps {
        let mut caps = Caps::default();
        caps.kitty = false;
        caps.iterm = false;
        caps.light = true;
        caps.cell_w = 8;
        caps.cell_h = 17;
        caps
    }

    fn test_model(lang: Lang) -> Model {
        let cfg = Config::default();
        let resolved = theme::resolve(&cfg.theme, &cfg.theme_auto_dark, &cfg.theme_auto_light, true, None);
        let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
        let glyphs = Glyphs::resolve(cfg.ui.icons, true);
        let keymap = KeyMap::from_config(&cfg);
        let bands = cfg.graphics.spectrum_bands as usize;
        let animations = cfg.ui.effective_animations() != crate::config::AnimationMode::Off;
        Model::new(ModelInit {
            cfg,
            lang,
            session: "test".into(),
            palette,
            glyphs,
            keymap,
            theme_name: resolved.name,
            theme_source: resolved.source,
            theme_warnings: resolved.warnings,
            animations,
            spectrum_bands: bands,
            themes: vec![],
            caps: caps(),
            background: None,
        })
    }

    fn demo_library() -> LibraryView {
        let track = |album: &str, title: &str| LibraryTrack {
            path: format!("/music/demo/{title}.flac"),
            title: title.into(),
            artist: "Midnight FM".into(),
            album_artist: "Midnight FM".into(),
            album: album.into(),
            disc_no: Some(1),
            track_no: Some(1),
            year: Some(2024),
            duration_ms: 180_000,
            cover_ref: CoverRef::None,
            error: None,
        };
        LibraryView {
            session: "test".into(),
            roots: vec!["/music/demo".into()],
            tracks: vec![track("晚风来信", "晚风"), track("沿海公路", "公路")],
            scanning: false,
            errors: 0,
        }
    }

    fn layout_for(model: &Model, cols: u16, rows: u16) -> Layout {
        Layout::compute(
            cols,
            rows,
            model.cfg.graphics.spectrum_rows,
            LayoutOpts {
                stage_base: model.stage_is_base(),
                stage_show_cover: model.stage_cover && model.cfg.graphics.cover,
                stage_show_spectrum: model.show_spectrum,
            },
        )
    }

    fn render_buffer(model: &mut Model, cols: u16, rows: u16) -> Buffer {
        let layout = layout_for(model, cols, rows);
        let cap = caps();
        let cover = CoverEngine::new(Protocol::Off, cap.cell_w, cap.cell_h, &model.cfg.graphics, &cap);
        let backend = TestBackend::new(cols, rows);
        let mut terminal = Terminal::new(backend).expect("test backend");
        let now = Instant::now();
        terminal
            .draw(|frame| crate::tui::draw::draw(frame, model, &layout, &cover, now))
            .expect("frame must render");
        terminal.backend().buffer().clone()
    }

    fn text_of(buffer: &Buffer) -> String {
        let area = buffer.area;
        let mut out = String::new();
        for y in area.y..area.y + area.height {
            let mut x = area.x;
            while x < area.x + area.width {
                let symbol = buffer[(x, y)].symbol();
                out.push_str(symbol);
                let w = text::width(symbol).max(1) as u16;
                for skip in 1..w {
                    if x + skip < area.x + area.width {
                        x += 1;
                    }
                }
                x += 1;
            }
            out.push('\n');
        }
        out
    }

    fn row_text(buffer: &Buffer, y: u16) -> String {
        text_of(buffer).lines().nth(y as usize).unwrap_or("").to_string()
    }

    fn cells_text(buffer: &Buffer, x: u16, y: u16, width: u16) -> String {
        let area = buffer.area;
        if y < area.top() || y >= area.bottom() || x >= area.right() {
            return String::new();
        }
        let end = (x + width).min(area.right());
        let mut out = String::new();
        for xx in x..end {
            out.push_str(buffer[(xx, y)].symbol());
        }
        out
    }

    fn compact(value: &str) -> String {
        value.chars().filter(|c| !c.is_whitespace()).collect()
    }

    const LOCAL_NAMES: [&str; 4] = ["深夜驾驶", "通勤钢琴", "雨夜电台", "午后爵士"];

    fn local_model(count: usize, sel: usize) -> Model {
        let mut model = test_model(Lang::Cn);
        model.set_library(demo_library(), Instant::now());
        model.home_playlists = true;
        model.home_playlist_sel = sel;
        model.playlists = (0..count)
            .map(|i| PlaylistInfo {
                name: if i < LOCAL_NAMES.len() {
                    LOCAL_NAMES[i].to_string()
                } else {
                    format!("歌单 {:02}", i + 1)
                },
                entries: 14 + i,
            })
            .collect();
        model
    }

    const ONLINE_NAMES: [&str; 14] = [
        "深夜驾驶", "通勤钢琴", "雨夜电台", "午后爵士", "城市回潮", "山路民谣", "合成器之海",
        "晚安", "清晨", "海边", "旧唱片行", "沿海公路", "低空飞行", "慢慢",
    ];

    fn online_model(lang: Lang, count: usize, sel: usize, has_more: bool, loading: bool) -> Model {
        let mut model = test_model(lang);
        model.source = Source::Online;
        model.online.loaded = true;
        model.online.enabled = true;
        model.online.auth = OnlineAuthState::LoggedIn {
            account: OnlineAccountInfo {
                uid: Some(42),
                nickname: Some("夜航船".into()),
                avatar_url: None,
                vip: None,
            },
        };
        model.online.home = HomeState {
            tab: ONLINE_TAB_MINE,
            playlists: (0..count)
                .map(|i| OnlinePlaylistDto {
                    id: 100 + i as i64,
                    name: ONLINE_NAMES[i % ONLINE_NAMES.len()].to_string(),
                    creator: Some("夜航船".into()),
                    track_count: 14 + i as u32,
                    ..Default::default()
                })
                .collect(),
            total: Some(count as u64),
            has_more,
            loading,
            loaded_once: true,
            error: None,
            generation: 1,
            sel,
            offset: 0,
            ..HomeState::default()
        };
        model
    }

    fn row_hits(model: &Model, layout: &Layout) -> Vec<(Rect, usize)> {
        online_hit_rects(model, layout)
            .into_iter()
            .filter_map(|(rect, hit)| match hit {
                OnlineHit::Row(index) => Some((rect, index)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn playlist_grid_fits_every_breakpoint_with_square_covers() {
        let cases: [(u16, u16, SizeClass, usize, usize, bool); 5] = [
            (132, 44, SizeClass::L, 6, 2, false),
            (110, 30, SizeClass::M, 6, 1, false),
            (80, 24, SizeClass::S, 5, 1, false),
            (60, 20, SizeClass::C, 3, 1, false),
            (46, 12, SizeClass::Xs, 5, 1, true),
        ];
        for (cols, rows, size, ncols, visible_rows, compact_mode) in cases {
            let layout = Layout::compute(cols, rows, 7, LayoutOpts::default());
            assert_eq!(layout.size, size, "{cols}x{rows}");
            let model = local_model(20, 0);
            let g = geom(&model, &layout);
            let grid = playlist_grid(g.wall, layout.size);
            assert_eq!(grid.ncols, ncols, "{size:?}");
            assert_eq!(grid.rows_visible, visible_rows, "{size:?}");
            assert_eq!(grid.per_page, ncols * visible_rows, "{size:?}");
            assert_eq!(grid.compact, compact_mode, "{size:?}");
            if compact_mode {
                assert_eq!(grid.art_h, 1);
                assert_eq!(grid.art_w, 2);
            } else {
                assert_eq!(grid.art_w, grid.art_h * 2, "{size:?}: covers stay visually square");
                assert_eq!(grid.row_h, grid.art_h + grid.text_rows, "{size:?}");
                assert_eq!(grid.text_rows, 2, "{size:?}");
                assert!(grid.art_w <= grid.text_w, "{size:?}: cover fits its caption slot");
            }
            for slot in 0..grid.per_page {
                let tile = grid.tile_rect(slot);
                let art = grid.art_rect(slot);
                assert!(tile.width > 0 && tile.height > 0, "{size:?} slot {slot}");
                assert!(
                    tile.x >= g.wall.x && tile.x + tile.width <= g.wall.x + g.wall.width,
                    "{size:?} slot {slot}: {tile:?} escapes {:?}",
                    g.wall
                );
                assert!(
                    tile.y >= g.wall.y && tile.y + tile.height <= g.wall.y + g.wall.height,
                    "{size:?} slot {slot}: {tile:?} escapes {:?}",
                    g.wall
                );
                assert!(art.x == tile.x && art.y == tile.y, "{size:?} slot {slot}");
                assert!(art.width <= tile.width && art.height <= tile.height, "{size:?} slot {slot}");
            }
        }
    }

    #[test]
    fn local_playlist_row_at_maps_cover_and_captions() {
        let layout = Layout::compute(132, 44, 7, LayoutOpts::default());
        let model = local_model(14, 0);
        let g = geom(&model, &layout);
        let grid = playlist_grid(g.wall, layout.size);
        assert_eq!(grid.per_page, 12);
        for slot in 0..grid.per_page {
            let tile = grid.tile_rect(slot);
            let art = grid.art_rect(slot);
            // Cover block.
            assert_eq!(row_at(&model, &layout, art.x + 1, art.y + 1), Some(slot), "cover slot {slot}");
            assert_eq!(row_at(&model, &layout, art.x, art.y + art.height - 1), Some(slot), "cover bottom slot {slot}");
            // Caption line 1 (title) and line 2 (count).
            assert_eq!(row_at(&model, &layout, tile.x, tile.y + grid.art_h), Some(slot), "title slot {slot}");
            assert_eq!(
                row_at(&model, &layout, tile.x + grid.text_w - 1, tile.y + grid.art_h + 1),
                Some(slot),
                "subtitle slot {slot}"
            );
            // Gap column before the next tile is dead.
            assert_eq!(row_at(&model, &layout, tile.x + grid.text_w, tile.y), None, "gap column slot {slot}");
        }
        // Gap row between tile rows is dead.
        let row0 = grid.tile_rect(0);
        assert_eq!(row_at(&model, &layout, row0.x, row0.y + grid.row_h), None);
        // Outside the wall / unused rows under the grid.
        assert_eq!(row_at(&model, &layout, 0, g.wall.y), None);
        assert_eq!(row_at(&model, &layout, g.wall.x, g.wall.y - 1), None);
        assert_eq!(row_at(&model, &layout, g.wall.x, g.wall.y + g.wall.height), None);
        assert_eq!(row_at(&model, &layout, row0.x, g.wall.y + g.wall.height - 1), None);

        // Page window follows home_playlist_sel: selecting 12 shows page 2.
        let page2 = local_model(14, 12);
        let slot0 = grid.tile_rect(0);
        let slot1 = grid.tile_rect(1);
        let slot2 = grid.tile_rect(2);
        assert_eq!(row_at(&page2, &layout, slot0.x + 1, slot0.y + 1), Some(12));
        assert_eq!(row_at(&page2, &layout, slot0.x, slot0.y + grid.row_h - 1), Some(12));
        assert_eq!(row_at(&page2, &layout, slot1.x + 1, slot1.y + 1), Some(13));
        assert_eq!(row_at(&page2, &layout, slot2.x + 1, slot2.y + 1), None, "only 14 playlists");

        // S 80x24: captions span the full slot; short last page clamps.
        let s_layout = Layout::compute(80, 24, 7, LayoutOpts::default());
        let s_model = local_model(3, 0);
        let sg = geom(&s_model, &s_layout);
        let sgrid = playlist_grid(sg.wall, s_layout.size);
        assert_eq!(sgrid.per_page, 5);
        let t0 = sgrid.tile_rect(0);
        assert_eq!(row_at(&s_model, &s_layout, t0.x + 1, t0.y + 1), Some(0));
        assert_eq!(row_at(&s_model, &s_layout, t0.x + 13, t0.y + 4), Some(0), "caption reaches the slot edge");
        assert_eq!(row_at(&s_model, &s_layout, t0.x + 14, t0.y), None, "gap before the next column");
        let t3 = sgrid.tile_rect(3);
        assert_eq!(row_at(&s_model, &s_layout, t3.x, t3.y), None, "index 3 is past the 3 playlists");

        // XS 46x12 compact strip: blocks on one row, caption inline on the right.
        let xs_layout = Layout::compute(46, 12, 7, LayoutOpts::default());
        let xs_model = local_model(8, 0);
        let xg = geom(&xs_model, &xs_layout);
        let xgrid = playlist_grid(xg.wall, xs_layout.size);
        assert!(xgrid.compact);
        assert_eq!(xgrid.per_page, 5);
        for slot in 0..5 {
            let art = xgrid.art_rect(slot);
            assert_eq!(art.height, 1);
            assert_eq!(row_at(&xs_model, &xs_layout, art.x, art.y), Some(slot));
            assert_eq!(row_at(&xs_model, &xs_layout, art.x + 1, art.y), Some(slot));
        }
        let cap_x = xgrid.off_x + (xgrid.ncols as u16) * xgrid.pitch_x + 1;
        assert_eq!(row_at(&xs_model, &xs_layout, cap_x + 4, xg.wall.y), None, "inline caption is not a tile");
        let xs_page2 = local_model(8, 6);
        assert_eq!(row_at(&xs_page2, &xs_layout, xgrid.art_rect(0).x, xg.wall.y), Some(5));
        assert_eq!(row_at(&xs_page2, &xs_layout, xgrid.art_rect(2).x, xg.wall.y), Some(7));
        assert_eq!(row_at(&xs_page2, &xs_layout, xgrid.art_rect(3).x, xg.wall.y), None);

        // Non-playlist list mode keeps the old row mapping (x is ignored).
        let mut list = test_model(Lang::Cn);
        list.set_library(demo_library(), Instant::now());
        list.set_view(BrowseView::Albums);
        assert!(!list.home_playlists);
        let lg = geom(&list, &layout);
        assert!(list.rows.len() >= 2, "two albums expected: {:?}", list.rows.len());
        assert_eq!(row_at(&list, &layout, 0, lg.wall.y), Some(0));
        assert_eq!(row_at(&list, &layout, 99, lg.wall.y + 1), Some(1));
        assert_eq!(row_at(&list, &layout, lg.wall.x, lg.wall.y + lg.wall.height), None);
    }

    #[test]
    fn local_playlist_tiles_render_with_square_art_and_captions() {
        for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
            let mut model = local_model(3, 0);
            let buffer = render_buffer(&mut model, cols, rows);
            let text = text_of(&buffer);
            assert!(!text.contains('\u{1b}'), "{cols}x{rows}: escape leaked");
            let c = compact(&text);
            let layout = layout_for(&model, cols, rows);
            let g = geom(&model, &layout);
            let grid = playlist_grid(g.wall, layout.size);
            assert!(grid.per_page >= 3, "{cols}x{rows}: three playlists should fit on one page");
            let bg_sel = model.palette.color(TokenId::BgSelection);
            let tile0 = grid.tile_rect(0);
            let tile1 = grid.tile_rect(1);
            // Every visible tile has deterministic cover art glyphs.
            for slot in 0..3 {
                let art = grid.art_rect(slot);
                let glyphs = cells_text(&buffer, art.x, art.y, art.width)
                    .chars()
                    .filter(|ch| matches!(ch, '▀' | '▓' | '░'))
                    .count();
                assert!(glyphs > 0, "{cols}x{rows} slot {slot}: cover art missing");
            }
            if grid.compact {
                // One-row strip: square 2x1 blocks plus the selected caption on the right.
                let row = row_text(&buffer, grid.y0);
                let cap_x = grid.off_x + (grid.ncols as u16) * grid.pitch_x + 1;
                let cap = compact(&cells_text(&buffer, cap_x, grid.y0, g.wall.x + g.wall.width - cap_x));
                assert!(row.contains('▍'), "{cols}x{rows}: marker missing: {row:?}");
                assert!(cap.starts_with("▍深夜驾驶·14首"), "{cols}x{rows}: caption {cap:?}");
                assert!(c.contains("深夜驾驶") && c.contains("14首"), "{cols}x{rows}: {c}");
                let selected_bg = buffer[(grid.art_rect(0).x, grid.art_rect(0).y)].style().bg;
                assert_eq!(selected_bg, bg_sel, "{cols}x{rows}: selected block highlight");
            } else {
                let ty = tile0.y + grid.art_h;
                let cap1 = compact(&cells_text(&buffer, tile0.x, ty, grid.text_w));
                let cap2 = compact(&cells_text(&buffer, tile0.x, ty + 1, grid.text_w));
                assert_eq!(cap1, "▍深夜驾驶", "{cols}x{rows}: selected title {cap1:?}");
                assert_eq!(cap2, "14首", "{cols}x{rows}: selected count {cap2:?}");
                assert_eq!(buffer[(tile0.x + 1, ty)].style().bg, bg_sel, "{cols}x{rows}: selection band");
                let unselected = compact(&cells_text(&buffer, tile1.x, tile1.y + grid.art_h, grid.text_w));
                assert_eq!(unselected, "通勤钢琴", "{cols}x{rows}: second title {unselected:?}");
                assert_ne!(buffer[(tile1.x, tile1.y + grid.art_h)].style().bg, bg_sel, "{cols}x{rows}: no band on unselected");
                // The caption never spills into the gap column before the next tile.
                assert_eq!(buffer[(tile0.x + grid.text_w, ty)].symbol(), " ", "{cols}x{rows}: caption overflow");
                for needle in ["深夜驾驶", "通勤钢琴", "雨夜电台", "14首", "16首"] {
                    assert!(c.contains(needle), "{cols}x{rows}: missing {needle}: {c}");
                }
            }
        }
    }

    #[test]
    fn online_mine_hit_rects_match_grid_tiles_and_window() {
        let layout = Layout::compute(132, 44, 7, LayoutOpts::default());
        let model = online_model(Lang::Cn, 14, 0, true, false);
        let g = geom(&model, &layout);
        let grid = online_mine_grid(&model, &layout, &g);
        assert_eq!(grid.per_page, 12);
        assert_eq!(grid.area.height, g.wall.height - 1, "bottom note row is reserved");
        let hits = row_hits(&model, &layout);
        assert_eq!(hits.len(), 12);
        assert_eq!(hits.iter().map(|(_, i)| *i).collect::<Vec<_>>(), (0..12).collect::<Vec<_>>());
        for (slot, (rect, _)) in hits.iter().enumerate() {
            assert_eq!(*rect, grid.tile_rect(slot), "slot {slot}");
            let art = grid.art_rect(slot);
            assert_eq!((rect.x, rect.y), (art.x, art.y));
            assert!(rect.width >= art.width);
            assert_eq!(rect.height, art.height + 2, "cover + two caption rows");
        }
        let last = hits.last().unwrap().0;
        assert!(last.y + last.height <= g.wall.y + g.wall.height - 1, "tiles never overlap the note row");

        // Moving the selection out of the window slides the window with it.
        let sel_model = online_model(Lang::Cn, 14, 13, true, false);
        let sel_hits = row_hits(&sel_model, &layout);
        assert_eq!(sel_hits.iter().map(|(_, i)| *i).collect::<Vec<_>>(), (2..14).collect::<Vec<_>>());
        assert_eq!(sel_hits[0].0, grid.tile_rect(0));
        assert_eq!(sel_hits[11].0, grid.tile_rect(11));
        assert_eq!(online_row_at(&model, &layout, hits[0].0.y + 1), None, "rect hits replace the y-only fallback");

        // Without the load-more note the full wall height is used.
        let no_more = online_model(Lang::Cn, 14, 0, false, false);
        let full_g = geom(&no_more, &layout);
        let full = online_mine_grid(&no_more, &layout, &full_g);
        assert_eq!(full.area.height, full_g.wall.height);
        assert_eq!(full.per_page, 12);

        // S 80x24: the note shrinks the grid by one row so captions stay clear.
        let s_layout = Layout::compute(80, 24, 7, LayoutOpts::default());
        let s_model = online_model(Lang::Cn, 14, 0, true, false);
        let sg = geom(&s_model, &s_layout);
        let sgrid = online_mine_grid(&s_model, &s_layout, &sg);
        assert!(!sgrid.compact);
        assert_eq!(sgrid.area.height, sg.wall.height - 1);
        assert!(sgrid.per_page == 5);
        let s_hits = row_hits(&s_model, &s_layout);
        assert_eq!(s_hits.len(), 5);
        assert_eq!(s_hits.iter().map(|(_, i)| *i).collect::<Vec<_>>(), (0..5).collect::<Vec<_>>());
        for (slot, (rect, _)) in s_hits.iter().enumerate() {
            assert_eq!(*rect, sgrid.tile_rect(slot));
        }
        let s_last = s_hits.last().unwrap().0;
        assert_eq!(s_last.y + s_last.height, sg.wall.y + sg.wall.height - 1);

        // Loading more also keeps the note row reserved.
        let loading = online_model(Lang::Cn, 14, 0, false, true);
        let lgrid = online_mine_grid(&loading, &layout, &geom(&loading, &layout));
        assert_eq!(lgrid.area.height, g.wall.height - 1);

        // XS 46x12: compact strip of five small square tiles.
        let xs_layout = Layout::compute(46, 12, 7, LayoutOpts::default());
        let xs_model = online_model(Lang::Cn, 14, 0, true, false);
        let xsg = geom(&xs_model, &xs_layout);
        let xgrid = online_mine_grid(&xs_model, &xs_layout, &xsg);
        assert!(xgrid.compact);
        assert_eq!(xgrid.per_page, 5);
        let xs_hits = row_hits(&xs_model, &xs_layout);
        assert_eq!(xs_hits.len(), 5);
        assert_eq!(xs_hits.iter().map(|(_, i)| *i).collect::<Vec<_>>(), (0..5).collect::<Vec<_>>());
        for (slot, (rect, _)) in xs_hits.iter().enumerate() {
            assert_eq!(*rect, xgrid.tile_rect(slot));
            let art = xgrid.art_rect(slot);
            assert_eq!((rect.x, rect.y, rect.height), (art.x, art.y, 1));
            assert_eq!((art.width, art.height), (2, 1));
        }
    }

    #[test]
    fn online_mine_tiles_render_names_meta_and_selection() {
        for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
            let mut model = online_model(Lang::Cn, 3, 0, true, false);
            let buffer = render_buffer(&mut model, cols, rows);
            let text = text_of(&buffer);
            assert!(!text.contains('\u{1b}'), "{cols}x{rows}: escape leaked");
            let c = compact(&text);
            let layout = layout_for(&model, cols, rows);
            let g = geom(&model, &layout);
            let grid = online_mine_grid(&model, &layout, &g);
            assert!(c.contains("我的歌单"), "{cols}x{rows}: tab missing: {c}");
            assert!(c.contains("夜航船"), "{cols}x{rows}: account strip missing: {c}");
            assert!(c.contains("↓更多"), "{cols}x{rows}: load-more note missing: {c}");
            let hits = row_hits(&model, &layout);
            assert_eq!(hits.len(), 3, "{cols}x{rows}");
            let bg_sel = model.palette.color(TokenId::BgSelection);
            for (slot, (rect, index)) in hits.iter().enumerate() {
                assert_eq!(*index, slot, "{cols}x{rows}");
                assert_eq!(*rect, grid.tile_rect(slot), "{cols}x{rows} slot {slot}");
                let art = grid.art_rect(slot);
                let first = buffer[(art.x, art.y)].symbol().to_string();
                assert!(first == "▀" || first == "█", "{cols}x{rows} slot {slot}: cover art missing at {art:?}: {first:?}");
                if grid.compact {
                    let cap_x = grid.off_x + (grid.ncols as u16) * grid.pitch_x + 1;
                    let cap_w = (g.wall.x + g.wall.width).saturating_sub(cap_x);
                    let cap = compact(&cells_text(&buffer, cap_x, grid.y0, cap_w));
                    assert!(cap.starts_with("▍深夜驾驶·14首"), "{cols}x{rows}: compact caption {cap:?}");
                    // The note shares the row at the far right without touching the caption.
                    let note = row_text(&buffer, grid.y0);
                    assert!(note.contains("↓ 更多"), "{cols}x{rows}: note row {note:?}");
                } else {
                    let ty = rect.y + grid.art_h;
                    let cap1 = compact(&cells_text(&buffer, rect.x, ty, rect.width));
                    let cap2 = compact(&cells_text(&buffer, rect.x, ty + 1, rect.width));
                    let expected_title = if slot == 0 { "▍深夜驾驶".to_string() } else { ONLINE_NAMES[slot].to_string() };
                    assert!(cap1.starts_with(&expected_title), "{cols}x{rows} slot {slot}: title {cap1:?}");
                    assert!(cap2.starts_with("夜航船·") && cap2.ends_with('首'), "{cols}x{rows} slot {slot}: meta {cap2:?}");
                    if slot == 0 {
                        assert_eq!(buffer[(rect.x + 1, ty)].style().bg, bg_sel, "{cols}x{rows}: selection band");
                    } else {
                        assert_ne!(buffer[(rect.x, ty)].style().bg, bg_sel, "{cols}x{rows}: unselected band");
                    }
                }
            }
            if !grid.compact {
                for needle in ["深夜驾驶", "通勤钢琴", "雨夜电台", "14首", "16首"] {
                    assert!(c.contains(needle), "{cols}x{rows}: missing {needle}: {c}");
                }
            }
        }
    }

    #[test]
    fn online_mine_tiles_scroll_with_selection_and_truncate_long_names() {
        for (cols, rows) in [(132u16, 44u16), (80, 24), (46, 12)] {
            let mut model = online_model(Lang::Cn, 14, 8, false, false);
            let buffer = render_buffer(&mut model, cols, rows);
            let text = text_of(&buffer);
            assert!(!text.contains('\u{1b}'));
            let c = compact(&text);
            let layout = layout_for(&model, cols, rows);
            let g = geom(&model, &layout);
            let grid = online_mine_grid(&model, &layout, &g);
            let selected_visible = if grid.compact {
                let cap_x = grid.off_x + (grid.ncols as u16) * grid.pitch_x + 1;
                let cap = compact(&cells_text(&buffer, cap_x, grid.y0, (g.wall.x + g.wall.width).saturating_sub(cap_x)));
                cap.contains("清晨")
            } else {
                c.contains("清晨") && c.contains("▍清晨")
            };
            assert!(selected_visible, "{cols}x{rows}: selected tile must stay in the window: {c}");
            let hits: Vec<usize> = row_hits(&model, &layout).into_iter().map(|(_, i)| i).collect();
            assert!(hits.contains(&8), "{cols}x{rows}: hits {hits:?}");
            assert_eq!(hits.len(), grid.per_page.min(14), "{cols}x{rows}");
        }

        // Long names clip to the caption width: no spill into the next tile or the note.
        let mut long = online_model(Lang::Cn, 3, 0, true, false);
        long.online.home.playlists[0].name = "深夜驾驶的漫长歌单名称测试".into();
        let layout = Layout::compute(80, 24, 7, LayoutOpts::default());
        let buffer = render_buffer(&mut long, 80, 24);
        let text = text_of(&buffer);
        assert!(!text.contains('\u{1b}'));
        let c = compact(&text);
        assert!(c.contains("深夜驾驶的漫…"), "{c}");
        assert!(!c.contains("歌单名称测试"), "long name must be clipped: {c}");
        let g = geom(&long, &layout);
        let grid = online_mine_grid(&long, &layout, &g);
        let tile = grid.tile_rect(0);
        let cap = compact(&cells_text(&buffer, tile.x, tile.y + grid.art_h, grid.text_w));
        assert_eq!(text::width(&cap), grid.text_w as usize, "caption is clipped to the tile width: {cap:?}");
        assert_eq!(buffer[(tile.x + grid.text_w, tile.y + grid.art_h)].symbol(), " ", "caption overflow");
        let note_y = g.wall.y + g.wall.height - 1;
        assert!(row_text(&buffer, note_y).contains("↓ 更多"), "note survives long names");
    }

    fn online_recommended_model(lang: Lang, guest: bool, count: usize) -> Model {
        let mut model = online_model(lang, 0, 0, false, false);
        if guest {
            model.online.auth = OnlineAuthState::LoggedOut;
        }
        model.online.home.tab = crate::tui::online::ONLINE_TAB_RECOMMENDED;
        model.online.home.recommended = (0..count)
            .map(|i| OnlinePlaylistDto {
                id: 500 + i as i64,
                name: if i == 0 { "每日雷达".to_string() } else { format!("推荐歌单{}", i + 1) },
                creator: Some("网易云".into()),
                track_count: 20 + i as u32,
                cover_url: Some(format!("https://p1.music.126.net/{}.jpg", 500 + i)),
                ..Default::default()
            })
            .collect();
        model.online.home.rec_loaded = true;
        model.online.home.rec_generation = 1;
        model
    }

    #[test]
    fn online_recommended_tab_renders_guest_wall_matches_hits_and_breakpoints() {
        for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
            let mut model = online_recommended_model(Lang::Cn, true, 3);
            let buffer = render_buffer(&mut model, cols, rows);
            let text = text_of(&buffer);
            assert!(!text.contains('\u{1b}'), "{cols}x{rows}: escape leaked");
            let c = compact(&text);
            assert!(c.contains("推荐歌单"), "{cols}x{rows}: tab missing: {c}");
            assert!(c.contains("每日雷达"), "{cols}x{rows}: recommended name missing: {c}");
            assert!(
                !c.contains("尚未接入") && !c.contains("暂未接入") && !c.contains("接口尚未提供"),
                "{cols}x{rows}: old placeholder copy: {c}"
            );
            assert!(!c.contains("网易云未登录（游客）"), "{cols}x{rows}: guest wall replaced by gate: {c}");
            let layout = layout_for(&model, cols, rows);
            let g = geom(&model, &layout);
            let grid = online_mine_grid(&model, &layout, &g);
            let hits = row_hits(&model, &layout);
            assert_eq!(hits.len(), 3, "{cols}x{rows}");
            for (slot, (rect, index)) in hits.iter().enumerate() {
                assert_eq!(*index, slot);
                assert_eq!(*rect, grid.tile_rect(slot), "{cols}x{rows} slot {slot}");
            }
            // Every tile falls back to the clef icon when no thumbnail exists.
            for slot in 0..3 {
                let art = grid.art_rect(slot);
                let first = buffer[(art.x, art.y)].symbol().to_string();
                assert!(
                    matches!(first.as_str(), "▀" | "█" | "▄" | "░"),
                    "{cols}x{rows} slot {slot}: {first:?}"
                );
            }
            if cols >= 60 {
                for needle in ["每日雷达", "推荐歌单2", "推荐歌单3", "网易云·20首", "网易云·21首"] {
                    assert!(c.contains(needle), "{cols}x{rows}: missing {needle}: {c}");
                }
            } else {
                assert!(c.contains("20首"), "{cols}x{rows}: compact count missing: {c}");
            }
        }
        // Disabled online: the disabled view wins and tiles are not clickable.
        let mut disabled = online_recommended_model(Lang::Cn, true, 3);
        disabled.online.enabled = false;
        let layout = Layout::compute(132, 44, 7, LayoutOpts::default());
        let c = compact(&text_of(&render_buffer(&mut disabled, 132, 44)));
        assert!(c.contains("网易云音乐未启用"), "{c}");
        assert!(row_hits(&disabled, &layout).is_empty());
    }

    #[test]
    fn online_playlist_tiles_draw_truecolor_thumbnails_or_clef_fallback() {
        let layout = Layout::compute(80, 24, 7, LayoutOpts::default());
        let mut model = online_model(Lang::Cn, 1, 0, false, false);
        model.online.playlist_thumbs.insert(
            100,
            crate::tui::online::PlaylistThumb {
                width: 24,
                height: 24,
                pixels: vec![[12, 34, 56]; 24 * 24],
            },
        );
        let g = geom(&model, &layout);
        let grid = online_mine_grid(&model, &layout, &g);
        let art = grid.art_rect(0);
        let buffer = render_buffer(&mut model, 80, 24);
        for y in art.y..art.y + art.height {
            for x in art.x..art.x + art.width {
                let style = buffer[(x, y)].style();
                assert_eq!(buffer[(x, y)].symbol(), "▀", "thumb cell ({x},{y})");
                assert_eq!(style.fg, Some(Color::Rgb(12, 34, 56)), "thumb fg ({x},{y})");
                assert_eq!(style.bg, Some(Color::Rgb(12, 34, 56)), "thumb bg ({x},{y})");
            }
        }
        // Without a thumbnail the same tile falls back to the clef icon.
        let mut plain = online_model(Lang::Cn, 1, 0, false, false);
        let buffer = render_buffer(&mut plain, 80, 24);
        let mut differs = false;
        for y in art.y..art.y + art.height {
            for x in art.x..art.x + art.width {
                let style = buffer[(x, y)].style();
                if style.fg != Some(Color::Rgb(12, 34, 56)) || style.bg != Some(Color::Rgb(12, 34, 56)) {
                    differs = true;
                }
            }
        }
        assert!(differs, "clef fallback should not paint the thumbnail colour");
        let mut glyphs = String::new();
        for y in art.y..art.y + art.height {
            for x in art.x..art.x + art.width {
                glyphs.push_str(buffer[(x, y)].symbol());
            }
        }
        assert!(glyphs.chars().any(|ch| matches!(ch, '▀' | '█' | '▄' | '░')), "clef glyphs missing: {glyphs:?}");
        // A 2x2 thumbnail is resampled across the art rect (all four pixels used).
        let mut small = online_model(Lang::Cn, 1, 0, false, false);
        small.online.playlist_thumbs.insert(
            100,
            crate::tui::online::PlaylistThumb {
                width: 2,
                height: 2,
                pixels: vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]],
            },
        );
        let buffer = render_buffer(&mut small, 80, 24);
        let mut colors = std::collections::HashSet::new();
        for y in art.y..art.y + art.height {
            for x in art.x..art.x + art.width {
                if let Some(Color::Rgb(r, gg, b)) = buffer[(x, y)].style().fg {
                    colors.insert((r, gg, b));
                }
            }
        }
        assert!(colors.len() >= 3, "2x2 thumb should be resampled: {colors:?}");
    }

    #[test]
    fn online_daily_and_radio_tabs_show_real_prompts_without_old_placeholder_copy() {
        // Logged in, CN: daily tab shows title, schedule and Enter action.
        let mut cn = online_model(Lang::Cn, 3, 0, false, false);
        cn.online.home.tab = crate::tui::online::ONLINE_TAB_DAILY;
        let c = compact(&text_of(&render_buffer(&mut cn, 132, 44)));
        assert!(c.contains("每日推荐") && c.contains("每日6:00更新") && c.contains("Enter打开今日推荐"), "{c}");
        assert!(c.contains("曲目在打开页面中查看与播放"), "{c}");
        assert!(!c.contains("尚未接入") && !c.contains("暂未接入") && !c.contains("接口尚未提供"), "{c}");
        // Guest, CN: locked copy with schedule + Enter sign-in hint (no auto login modal).
        cn.online.auth = OnlineAuthState::LoggedOut;
        let c = compact(&text_of(&render_buffer(&mut cn, 132, 44)));
        assert!(c.contains("每日推荐") && c.contains("登录后解锁") && c.contains("每日6:00更新·Enter登录"), "{c}");
        assert!(!c.contains("尚未接入") && !c.contains("暂未接入"), "{c}");
        // Logged in, EN: radio tab.
        let mut en = online_model(Lang::En, 3, 0, false, false);
        en.online.home.tab = crate::tui::online::ONLINE_TAB_RADIO;
        let c = compact(&text_of(&render_buffer(&mut en, 132, 44)));
        assert!(
            c.contains("Personalradio") && c.contains("Endlessrecommendations") && c.contains("Entertostartradio"),
            "{c}"
        );
        assert!(!c.contains("Notwiredyet") && !c.contains("APIpending"), "{c}");
        // Guest, EN: radio locked copy.
        en.online.auth = OnlineAuthState::LoggedOut;
        let c = compact(&text_of(&render_buffer(&mut en, 132, 44)));
        assert!(
            c.contains("Personalradio") && c.contains("Signintounlock") && c.contains("Endlessrecommendations·Entertosignin"),
            "{c}"
        );
        assert!(!c.contains("Notwiredyet"), "{c}");
        // Every breakpoint renders the tabs without overflowing or old copy.
        for (cols, rows) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
            for tab in [crate::tui::online::ONLINE_TAB_DAILY, crate::tui::online::ONLINE_TAB_RADIO] {
                let mut m = online_model(Lang::Cn, 3, 0, false, false);
                m.online.home.tab = tab;
                let text = text_of(&render_buffer(&mut m, cols, rows));
                assert!(!text.contains('\u{1b}'));
                let c = compact(&text);
                let title = if tab == crate::tui::online::ONLINE_TAB_DAILY { "每日推荐" } else { "私人漫游" };
                assert!(c.contains(title), "{cols}x{rows} tab {tab}: {c}");
                assert!(
                    !c.contains("尚未接入") && !c.contains("暂未接入") && !c.contains("接口尚未提供"),
                    "{cols}x{rows} tab {tab}: {c}"
                );
            }
        }
    }

    #[test]
    fn online_recommended_states_render_loading_error_empty_and_retry_hint() {
        let mut model = online_recommended_model(Lang::Cn, true, 0);
        model.online.home.rec_loading = true;
        let c = compact(&text_of(&render_buffer(&mut model, 132, 44)));
        assert!(c.contains("正在加载推荐歌单"), "{c}");
        model.online.home.rec_loading = false;
        model.online.home.rec_error = Some(crate::tui::online::OnlineFailure {
            code: "online_offline".into(),
            message: "网络不可用 · 请检查网络后重试".into(),
            needs_login: false,
            not_enabled: false,
            retryable: true,
        });
        let c = compact(&text_of(&render_buffer(&mut model, 132, 44)));
        assert!(c.contains("网络不可用·请检查网络后重试") && c.contains("r重试") && c.contains("R刷新"), "{c}");
        model.online.home.rec_error = None;
        let c = compact(&text_of(&render_buffer(&mut model, 132, 44)));
        assert!(c.contains("暂无推荐歌单"), "{c}");
        // Cards show the real copy (logged in / guest), never the old placeholder.
        let mut logged = online_model(Lang::Cn, 3, 0, false, false);
        let c = compact(&text_of(&render_buffer(&mut logged, 132, 44)));
        assert!(
            c.contains("今日推荐")
                && c.contains("为你定制·Enter打开今日推荐")
                && c.contains("开始漫游")
                && c.contains("持续推荐·Enter开始漫游"),
            "{c}"
        );
        assert!(!c.contains("暂未接入") && !c.contains("尚未接入"), "{c}");
        logged.online.auth = OnlineAuthState::LoggedOut;
        let c = compact(&text_of(&render_buffer(&mut logged, 132, 44)));
        assert!(
            c.contains("登录后解锁") && c.contains("每日6:00更新") && c.contains("持续推荐·越听越准"),
            "{c}"
        );
        assert!(!c.contains("暂未接入") && !c.contains("尚未接入"), "{c}");
    }

    fn library_with_albums(count: usize) -> LibraryView {
        let tracks = (0..count)
            .map(|i| LibraryTrack {
                path: format!("/music/demo/artist-{i:02}/album-{i:02}.flac"),
                title: format!("Track {i:02}"),
                artist: format!("Artist {i:02}"),
                album_artist: format!("Artist {i:02}"),
                album: format!("Album {i:02}"),
                disc_no: Some(1),
                track_no: Some(1),
                year: Some(2024),
                duration_ms: 180_000,
                cover_ref: CoverRef::None,
                error: None,
            })
            .collect();
        LibraryView {
            session: "test".into(),
            roots: vec!["/music/demo".into()],
            tracks,
            scanning: false,
            errors: 0,
        }
    }

    #[test]
    fn home_art_tiles_local_wall_matches_draw_geometry_and_artist_clef() {
        for view in [BrowseView::Albums, BrowseView::Artists, BrowseView::Folders] {
            let mut model = test_model(Lang::Cn);
            model.set_library(library_with_albums(40), Instant::now());
            model.set_view(view);
            let layout = layout_for(&model, 132, 44);
            let g = geom(&model, &layout);
            let wg = g.wall_geom.expect("wall geometry");
            assert!(wg.per_page > 0 && wg.per_page < 40, "{view:?}: wall page {}", wg.per_page);
            let tiles = home_art_tiles(&model, &layout);
            assert_eq!(tiles.len(), wg.per_page, "{view:?}");
            for (slot, tile) in tiles.iter().enumerate() {
                assert_eq!(tile.source, HomeArtSource::Clef, "{view:?} slot {slot}");
                let row = slot / wg.ncols;
                let col = slot % wg.ncols;
                let x = wg.x0 + (col as u16) * (wg.card_w + wg.gap);
                let y = g.wall.y + (row as u16) * (wg.card_h + 1);
                assert_eq!(
                    tile.rect,
                    Rect::new(x, y, wg.card_w, wg.art_h),
                    "{view:?} slot {slot}"
                );
                assert_eq!(
                    card_at(&model, &layout, tile.rect.x, tile.rect.y),
                    Some(slot),
                    "{view:?} slot {slot} top-left hit"
                );
                assert_eq!(
                    card_at(
                        &model,
                        &layout,
                        tile.rect.x + tile.rect.width - 1,
                        tile.rect.y + tile.rect.height - 1
                    ),
                    Some(slot),
                    "{view:?} slot {slot} bottom-right hit"
                );
            }
            // Every drawn tile (artists included) is the clef half-block icon,
            // never the geometric placeholder glyphs.
            let buffer = render_buffer(&mut model, 132, 44);
            for (slot, tile) in tiles.iter().enumerate() {
                for y in tile.rect.y..tile.rect.y + tile.rect.height {
                    for x in tile.rect.x..tile.rect.x + tile.rect.width {
                        let symbol = buffer[(x, y)].symbol();
                        assert_eq!(
                            symbol, "▀",
                            "{view:?} slot {slot} cell ({x},{y}) must be clef half-block, got {symbol:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn home_art_tiles_local_paging_skips_tracks_and_non_wall_modes() {
        let mut model = test_model(Lang::Cn);
        model.set_library(library_with_albums(40), Instant::now());
        model.set_view(BrowseView::Artists);
        let layout = layout_for(&model, 132, 44);
        let g = geom(&model, &layout);
        let wg = g.wall_geom.expect("wall geometry");
        assert!(wg.per_page > 0 && wg.per_page < 40, "wall page {}", wg.per_page);

        // Second page follows the selected artist (first = sel / per_page * per_page).
        let sel = wg.per_page + 1;
        model.sel = sel;
        let first = (sel / wg.per_page) * wg.per_page;
        let expected = (40 - first).min(wg.per_page);
        let tiles = home_art_tiles(&model, &layout);
        assert_eq!(tiles.len(), expected, "second page window");
        for (slot, tile) in tiles.iter().enumerate() {
            let row = slot / wg.ncols;
            let col = slot % wg.ncols;
            let x = wg.x0 + (col as u16) * (wg.card_w + wg.gap);
            let y = g.wall.y + (row as u16) * (wg.card_h + 1);
            assert_eq!(tile.source, HomeArtSource::Clef);
            assert_eq!(tile.rect, Rect::new(x, y, wg.card_w, wg.art_h));
            assert_eq!(
                card_at(&model, &layout, tile.rect.x, tile.rect.y),
                Some(first + slot)
            );
        }

        // Row::Track keeps the geometric pixel art and gets no Kitty tile.
        let mut tracks = test_model(Lang::Cn);
        tracks.set_library(library_with_albums(2), Instant::now());
        tracks.set_view(BrowseView::Albums);
        tracks.rows = vec![crate::tui::model::Row::Track(0)];
        assert!(home_art_tiles(&tracks, &layout).is_empty());
        let buffer = render_buffer(&mut tracks, 132, 44);
        let mut glyphs = String::new();
        for y in g.wall.y..g.wall.y + wg.art_h {
            for x in wg.x0..wg.x0 + wg.card_w {
                glyphs.push_str(buffer[(x, y)].symbol());
            }
        }
        assert!(
            glyphs.chars().any(|c| c == '░' || c == '▓'),
            "track tile stays geometric: {glyphs:?}"
        );

        // Local playlist grid keeps its pixel style (no Kitty tiles).
        let playlists = local_model(6, 0);
        assert!(home_art_tiles(&playlists, &layout).is_empty());
        // List mode (All view) and empty library yield no tiles.
        let mut all_view = test_model(Lang::Cn);
        all_view.set_library(library_with_albums(3), Instant::now());
        all_view.set_view(BrowseView::All);
        assert!(home_art_tiles(&all_view, &layout).is_empty());
        let mut empty = test_model(Lang::Cn);
        empty.set_library(library_with_albums(0), Instant::now());
        empty.set_view(BrowseView::Albums);
        assert!(home_art_tiles(&empty, &layout).is_empty());
    }

    #[test]
    fn home_art_tiles_online_grid_matches_wall_geometry_and_cover_fallback() {
        let layout = Layout::compute(132, 44, 7, LayoutOpts::default());
        let mut model = online_model(Lang::Cn, 14, 0, true, false);
        model.online.playlist_cover_paths.insert(100, "/covers/100.png".into());
        model.online.playlist_cover_paths.insert(101, "   ".into());
        model.online.playlist_cover_paths.insert(102, "/covers/102.png".into());
        model.online.playlist_cover_failed.insert(102);

        let g = geom(&model, &layout);
        let grid = online_mine_grid(&model, &layout, &g);
        let hits = row_hits(&model, &layout);
        let tiles = home_art_tiles(&model, &layout);
        assert_eq!(tiles.len(), 12);
        assert_eq!(hits.len(), tiles.len());
        for (slot, tile) in tiles.iter().enumerate() {
            assert_eq!(tile.rect, grid.art_rect(slot), "slot {slot}");
            assert_eq!(hits[slot].0, grid.tile_rect(slot), "slot {slot} hit rect");
            assert_eq!(hits[slot].1, slot, "slot {slot} playlist index");
            assert!(
                tile.rect.x >= hits[slot].0.x
                    && tile.rect.x + tile.rect.width <= hits[slot].0.x + hits[slot].0.width
                    && tile.rect.y >= hits[slot].0.y
                    && tile.rect.y + tile.rect.height <= hits[slot].0.y + hits[slot].0.height,
                "slot {slot}: art {:?} escapes hit {:?}",
                tile.rect,
                hits[slot].0
            );
        }
        assert_eq!(
            tiles[0].source,
            HomeArtSource::Cover {
                playlist_id: 100,
                path: std::path::PathBuf::from("/covers/100.png")
            }
        );
        assert_eq!(
            tiles[1].source,
            HomeArtSource::Clef,
            "blank path falls back to the crisp clef"
        );
        assert_eq!(
            tiles[2].source,
            HomeArtSource::Clef,
            "failed cover falls back to the crisp clef"
        );
        assert!(tiles[3..].iter().all(|tile| tile.source == HomeArtSource::Clef));

        // Page window follows home.sel (offset = sel + 1 - per_page).
        model.online.home.sel = 13;
        let hits = row_hits(&model, &layout);
        let tiles = home_art_tiles(&model, &layout);
        assert_eq!(tiles.len(), 12);
        assert_eq!(hits.len(), 12);
        assert_eq!(hits[0].1, 2, "window starts at playlist 2");
        for (slot, tile) in tiles.iter().enumerate() {
            assert_eq!(tile.rect, grid.art_rect(slot), "page 2 slot {slot}");
            assert_eq!(hits[slot].0, grid.tile_rect(slot));
            assert_eq!(hits[slot].1, 2 + slot);
        }
        assert_eq!(tiles[0].source, HomeArtSource::Clef, "playlist 102 failed");
        model.online.playlist_cover_paths.insert(105, "/covers/105.png".into());
        let tiles = home_art_tiles(&model, &layout);
        assert_eq!(
            tiles[3].source,
            HomeArtSource::Cover {
                playlist_id: 105,
                path: std::path::PathBuf::from("/covers/105.png")
            }
        );

        // Recommended tab (guest, public grid) matches the same grid/offset.
        let mut rec = online_recommended_model(Lang::Cn, true, 5);
        rec.online.playlist_cover_paths.insert(500, "/covers/500.png".into());
        let rg = geom(&rec, &layout);
        let rgrid = online_mine_grid(&rec, &layout, &rg);
        let rhits = row_hits(&rec, &layout);
        let rtiles = home_art_tiles(&rec, &layout);
        assert_eq!(rtiles.len(), 5);
        assert_eq!(rhits.len(), 5);
        for (slot, tile) in rtiles.iter().enumerate() {
            assert_eq!(tile.rect, rgrid.art_rect(slot));
            assert_eq!(rhits[slot].0, rgrid.tile_rect(slot));
            assert_eq!(rhits[slot].1, slot);
        }
        assert_eq!(
            rtiles[0].source,
            HomeArtSource::Cover {
                playlist_id: 500,
                path: std::path::PathBuf::from("/covers/500.png")
            }
        );
        assert!(rtiles[1..].iter().all(|tile| tile.source == HomeArtSource::Clef));

        // Expired session still browses public recommendations below the
        // warning row; the reduced grid is matched exactly.
        rec.online.auth = OnlineAuthState::Expired {
            account: OnlineAccountInfo::default(),
        };
        let eg = geom(&rec, &layout);
        let rgrid_expired = online_mine_grid(&rec, &layout, &eg);
        let etiles = home_art_tiles(&rec, &layout);
        assert_eq!(etiles.len(), 5);
        for (slot, tile) in etiles.iter().enumerate() {
            assert_eq!(tile.rect, rgrid_expired.art_rect(slot), "expired slot {slot}");
        }

        // Recommended empty: no tiles (center state is drawn instead).
        rec.online.home.recommended.clear();
        assert!(home_art_tiles(&rec, &layout).is_empty());
    }

    #[test]
    fn home_art_tiles_online_skips_gates_disabled_and_empty_states() {
        let layout = Layout::compute(132, 44, 7, LayoutOpts::default());
        // Guest on Mine: gate panel, no wall.
        let mut mine_guest = online_model(Lang::Cn, 6, 0, false, false);
        mine_guest.online.auth = OnlineAuthState::LoggedOut;
        assert!(home_art_tiles(&mine_guest, &layout).is_empty());
        // Daily / radio prompt pages: no playlist wall.
        for tab in [
            crate::tui::online::ONLINE_TAB_DAILY,
            crate::tui::online::ONLINE_TAB_RADIO,
        ] {
            let mut daily = online_model(Lang::Cn, 6, 0, false, false);
            daily.online.home.tab = tab;
            assert!(home_art_tiles(&daily, &layout).is_empty(), "tab {tab}");
        }
        // Online disabled: the disabled view wins over every tab.
        let mut disabled = online_recommended_model(Lang::Cn, true, 4);
        disabled.online.enabled = false;
        assert!(home_art_tiles(&disabled, &layout).is_empty());
        // Expired session on Mine: paused banner instead of the grid.
        let mut expired_mine = online_model(Lang::Cn, 6, 0, false, false);
        expired_mine.online.auth = OnlineAuthState::Expired {
            account: OnlineAccountInfo::default(),
        };
        assert!(home_art_tiles(&expired_mine, &layout).is_empty());
        // Loading an empty list: loading placeholder instead of the grid.
        let mut loading = online_model(Lang::Cn, 0, 0, false, true);
        assert!(home_art_tiles(&loading, &layout).is_empty());
        // Loading more with existing playlists keeps the wall (note row reserved).
        loading.online.home.loading = true;
        loading.online.home.has_more = false;
        loading.online.home.playlists = online_model(Lang::Cn, 6, 0, false, false)
            .online
            .home
            .playlists;
        let g = geom(&loading, &layout);
        let grid = online_mine_grid(&loading, &layout, &g);
        let tiles = home_art_tiles(&loading, &layout);
        assert_eq!(tiles.len(), 6);
        for (slot, tile) in tiles.iter().enumerate() {
            assert_eq!(tile.rect, grid.art_rect(slot), "slot {slot}");
        }
        // Local playlist grid is never driven by the online wall.
        let local = local_model(4, 0);
        assert!(home_art_tiles(&local, &layout).is_empty());
    }
}
