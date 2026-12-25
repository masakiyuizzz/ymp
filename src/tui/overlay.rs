//! Overlay stack, classification and rectangles (design §6.8).

use ratatui::layout::Rect;

use crate::daemon::{PlaylistDetail, PlaylistInfo, ShutdownReason};

use super::file_picker::{FilePicker, PickerInput};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    Modal,
    Drawer,
    Popover,
    Palette,
}

/// Quick menu entries (the header `≡` button): every overlay/shortcut has a
/// clickable entry regardless of terminal width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    Search,
    PlaylistOpen,
    PlaylistSave,
    OpenDir,
    Palette,
    Help,
    TerminalGuide,
    Settings,
    ToggleQueue,
    ToggleStage,
    ToggleLyrics,
    ToggleCover,
}

impl MenuAction {
    pub const ALL: [MenuAction; 12] = [
        MenuAction::Search,
        MenuAction::PlaylistOpen,
        MenuAction::PlaylistSave,
        MenuAction::OpenDir,
        MenuAction::Palette,
        MenuAction::Help,
        MenuAction::TerminalGuide,
        MenuAction::Settings,
        MenuAction::ToggleQueue,
        MenuAction::ToggleStage,
        MenuAction::ToggleLyrics,
        MenuAction::ToggleCover,
    ];

    pub fn label(self, lang: crate::i18n::Lang) -> &'static str {
        use crate::tui::strings::tr;
        match self {
            MenuAction::Search => tr(lang, "搜索过滤", "Search / filter"),
            MenuAction::PlaylistOpen => tr(lang, "播放列表", "Playlists"),
            MenuAction::PlaylistSave => tr(lang, "保存播放列表", "Save playlist"),
            MenuAction::OpenDir => tr(lang, "选择曲库文件夹", "Library folders"),
            MenuAction::Palette => tr(lang, "命令面板", "Command palette"),
            MenuAction::Help => tr(lang, "按键帮助", "Key help"),
            MenuAction::TerminalGuide => tr(lang, "终端安装引导", "Terminal guide"),
            MenuAction::Settings => tr(lang, "设置", "Settings"),
            MenuAction::ToggleQueue => tr(lang, "展开/收起队列", "Toggle queue panel"),
            MenuAction::ToggleStage => tr(lang, "折叠/恢复舞台", "Collapse / restore stage"),
            MenuAction::ToggleLyrics => tr(lang, "歌词列显隐", "Toggle lyrics column"),
            MenuAction::ToggleCover => tr(lang, "封面显隐", "Toggle cover"),
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerKind {
    Queue,
    Lyrics,
    Cover,
}

/// Narrow-tier full-body drawers (design §2.3.4).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    Help {
        scroll: usize,
    },
    Guide,
    PlaylistOpen {
        playlists: Vec<PlaylistInfo>,
        sel: usize,
        detail: Option<PlaylistDetail>,
        confirm_delete: bool,
        /// Scroll offset of the right-hand detail pane.
        detail_scroll: usize,
        /// Scroll offset of the left-hand playlist list.
        list_scroll: usize,
    },
    PlaylistSave {
        name: String,
        from_library: bool,
        error: Option<String>,
        exists: bool,
    },
    OpenDir {
        input: String,
        error: Option<String>,
        /// Directory / history suggestions for the current input.
        candidates: Vec<String>,
        sel: usize,
        /// Scroll offset of the candidate list.
        scroll: usize,
    },
    Palette {
        query: String,
        sel: usize,
        category: usize,
        /// Scroll offset of the filtered item list.
        scroll: usize,
    },
    Error {
        title: String,
        message: String,
    },
    SessionEnded {
        reason: Option<ShutdownReason>,
        message: String,
    },
    Drawer {
        what: DrawerKind,
    },
    /// Header quick menu popover.
    Menu {
        sel: usize,
        scroll: usize,
    },
    /// yazi-style file / folder tree picker.
    FilePicker(FilePicker),
}

impl Overlay {
    pub fn kind(&self) -> OverlayKind {
        match self {
            Overlay::PlaylistOpen { .. } | Overlay::Menu { .. } => OverlayKind::Popover,
            Overlay::Palette { .. } => OverlayKind::Palette,
            Overlay::Drawer { .. } => OverlayKind::Drawer,
            _ => OverlayKind::Modal,
        }
    }

    /// Modals and drawers take a scrim over the body (design §6.7 L5).
    pub fn wants_scrim(&self) -> bool {
        matches!(
            self.kind(),
            OverlayKind::Modal | OverlayKind::Drawer | OverlayKind::Palette
        )
    }

    /// Text input state: every character key belongs to the overlay
    /// (design §6.8 rule 3).
    pub fn takes_text(&self) -> bool {
        match self {
            Overlay::PlaylistSave { .. } | Overlay::OpenDir { .. } | Overlay::Palette { .. } => true,
            Overlay::FilePicker(state) => state.input != PickerInput::None,
            _ => false,
        }
    }

    /// Error and session-end modals outrank every other modal.
    pub fn is_priority(&self) -> bool {
        matches!(self, Overlay::Error { .. } | Overlay::SessionEnded { .. })
    }
}

/// At most one modal plus one toast; a new modal replaces the old one and an
/// error modal clears everything below it (design §6.8 rules 1 and 7).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayStack {
    items: Vec<Overlay>,
}

impl OverlayStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn top(&self) -> Option<&Overlay> {
        self.items.last()
    }

    pub fn top_mut(&mut self) -> Option<&mut Overlay> {
        self.items.last_mut()
    }

    pub fn items(&self) -> &[Overlay] {
        &self.items
    }

    #[allow(dead_code)]
    pub fn has_modal(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.kind() == OverlayKind::Modal)
    }

    pub fn has_text_input(&self) -> bool {
        self.items.iter().any(Overlay::takes_text)
    }

    #[allow(dead_code)]
    pub fn contains_drawer(&self) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, Overlay::Drawer { .. }))
    }

    /// Push with the documented replacement rules.
    pub fn push(&mut self, overlay: Overlay) {
        if overlay.is_priority() {
            self.items.clear();
            self.items.push(overlay);
            return;
        }
        if overlay.kind() == OverlayKind::Modal {
            self.items.retain(|item| item.kind() != OverlayKind::Modal);
            // A modal also hides popovers: only one focus trap at a time.
            self.items
                .retain(|item| item.kind() != OverlayKind::Popover);
        }
        if overlay.kind() == OverlayKind::Palette {
            self.items.retain(|item| item.kind() != OverlayKind::Palette);
        }
        self.items.push(overlay);
    }

    pub fn pop(&mut self) -> Option<Overlay> {
        self.items.pop()
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.items.clear();
    }

    #[allow(dead_code)]
    pub fn top_kind(&self) -> Option<OverlayKind> {
        self.top().map(Overlay::kind)
    }
}

/// Centre `want` inside `area`, never leaving it.
pub fn centered(area: Rect, want_w: u16, want_h: u16) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let width = want_w.min(area.width);
    let height = want_h.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Large modal rectangle: the whole body minus one column on each side, so
/// help, the palette and path input fill the available area while the header
/// and footer stay readable.
pub fn modal_rect(area: Rect) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let margin = if area.width > 2 { 1 } else { 0 };
    let width = area.width.saturating_sub(margin * 2).max(1);
    Rect::new(area.x + (area.width - width) / 2, area.y, width, area.height)
}

/// Command palette rectangle: as large as the body area allows.
pub fn palette_rect(area: Rect) -> Rect {
    modal_rect(area)
}

/// Save-playlist modal: nearly full-body (inset one column per side, capped at
/// 128x30) so it is never cramped on large terminals and still fits the whole
/// body on short ones.
pub fn save_modal_rect(area: Rect) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let margin = if area.width > 2 { 1 } else { 0 };
    let width = area.width.saturating_sub(margin * 2).min(128).max(1);
    let height = area.height.min(30).max(1);
    centered(area, width, height)
}

/// Playlist popover: anchored to the top-right of the body and expanded to a
/// comfortable reading size.
pub fn playlist_rect(area: Rect) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    popover_rect(
        area,
        area.width.saturating_sub(2).min(110).max(1),
        area.height.min(24).max(1),
    )
}

/// Popover anchored below the header, right aligned (design §4.13).
pub fn popover_rect(area: Rect, want_w: u16, want_h: u16) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let width = want_w.min(area.width);
    let height = want_h.min(area.height);
    let x = area.x + area.width.saturating_sub(width);
    Rect::new(x, area.y, width, height)
}

/// Drawer covers the whole body (design §2.3.4).
pub fn drawer_rect(area: Rect) -> Rect {
    area
}

/// Quick-menu popover: anchored to the top-right of the body, tall enough for
/// all entries when there is room, otherwise scrollable.
pub fn menu_rect(area: Rect) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let width = area.width.saturating_sub(2).min(38).max(1);
    let height = area.height.min(15).max(1);
    popover_rect(area, width, height)
}

/// Do two rectangles intersect (used for the plan-B cover intersection test)?
pub fn intersects(a: Rect, b: Rect) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    a.x < b.x + b.width
        && b.x < a.x + a.width
        && a.y < b.y + b.height
        && b.y < a.y + a.height
}

/// Cover rectangle grown by the one-cell margin of design §6.3 H2.
pub fn with_margin(rect: Rect) -> Rect {
    Rect::new(
        rect.x.saturating_sub(1),
        rect.y.saturating_sub(1),
        rect.width.saturating_add(2),
        rect.height.saturating_add(2),
    )
}
