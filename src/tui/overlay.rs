//! Layer stack: full-window pages, centred modals and right sheets (design §2.2, §4.2).

use crate::daemon::{OnlineTrackDto, PlaylistDetail, PlaylistInfo, ShutdownReason};

use super::file_picker::{FilePicker, PickerInput};
use super::online::{LoginState, OnlineErrorModal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    /// Whole-window page (stage, settings, help, search, guide, file picker).
    FullPage,
    /// Centred opaque panel over a scrim.
    Modal,
    /// Right-hand sheet; the transport stays visible.
    Sheet,
}

/// ≡ menu entries: every hotkey layer has a clickable row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    Stage,
    Search,
    Queue,
    Settings,
    Help,
    Palette,
    PlaylistOpen,
    PlaylistSave,
    OpenDir,
    Downloads,
    LyricsOptions,
    SpectrumOptions,
    Login,
    SourceSwitch,
    Guide,
    Detach,
    Quit,
}

impl MenuAction {
    pub const ALL: [MenuAction; 17] = [
        MenuAction::Stage,
        MenuAction::Search,
        MenuAction::Queue,
        MenuAction::Settings,
        MenuAction::Help,
        MenuAction::Palette,
        MenuAction::PlaylistOpen,
        MenuAction::PlaylistSave,
        MenuAction::OpenDir,
        MenuAction::Downloads,
        MenuAction::LyricsOptions,
        MenuAction::SpectrumOptions,
        MenuAction::Login,
        MenuAction::SourceSwitch,
        MenuAction::Guide,
        MenuAction::Detach,
        MenuAction::Quit,
    ];

    pub fn label(self, lang: crate::i18n::Lang) -> &'static str {
        use crate::tui::strings::tr;
        match self {
            MenuAction::Stage => tr(lang, "舞台", "Stage"),
            MenuAction::Search => tr(lang, "搜索", "Search"),
            MenuAction::Queue => tr(lang, "队列", "Queue"),
            MenuAction::Settings => tr(lang, "设置", "Settings"),
            MenuAction::Help => tr(lang, "键位帮助", "Key help"),
            MenuAction::Palette => tr(lang, "命令面板", "Command palette"),
            MenuAction::PlaylistOpen => tr(lang, "播放列表", "Playlists"),
            MenuAction::PlaylistSave => tr(lang, "保存队列", "Save queue"),
            MenuAction::OpenDir => tr(lang, "选择曲库文件夹", "Choose library folder"),
            MenuAction::Downloads => tr(lang, "下载与缓存", "Downloads & cache"),
            MenuAction::LyricsOptions => tr(lang, "歌词选项", "Lyric options"),
            MenuAction::SpectrumOptions => tr(lang, "频谱选项", "Spectrum options"),
            MenuAction::Login => tr(lang, "登录网易云", "Sign in to NetEase"),
            MenuAction::SourceSwitch => tr(lang, "切换来源（本地 / 网易云）", "Switch source (Local / NetEase)"),
            MenuAction::Guide => tr(lang, "终端安装引导", "Terminal guide"),
            MenuAction::Detach => tr(lang, "脱离（后台继续播放）", "Detach (keep playing)"),
            MenuAction::Quit => tr(lang, "停止并结束会话", "Stop and end the session"),
        }
    }

    pub fn key_hint(self, _model: &super::model::Model) -> &'static str {
        match self {
            MenuAction::Stage => "Ctrl+F",
            MenuAction::Search => "/",
            MenuAction::Queue => "v",
            MenuAction::Settings => "s",
            MenuAction::Help => "?",
            MenuAction::Palette => "Ctrl+K",
            MenuAction::PlaylistOpen => "Ctrl+P",
            MenuAction::PlaylistSave => "Ctrl+S",
            MenuAction::OpenDir => "Ctrl+O",
            MenuAction::Downloads => "d",
            MenuAction::LyricsOptions => "l",
            MenuAction::SpectrumOptions => "z",
            MenuAction::Login => "",
            MenuAction::SourceSwitch => "Tab",
            MenuAction::Guide => "Ctrl+T",
            MenuAction::Detach => "q",
            MenuAction::Quit => "Ctrl+Q",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmAction {
    ClearQueue,
    DeletePlaylist(String),
    CleanDownloads,
    CleanCache,
    /// Download every track of the open detail page after confirmation.
    DownloadAll { title: String, tracks: Vec<OnlineTrackDto> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmState {
    pub title: String,
    pub body: Vec<String>,
    pub action: ConfirmAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    /// Stage: special full-window page (room with background).
    Stage,
    Settings,
    Search {
        scope: usize,
        /// true = list focus (j/k/e/a/i act on results); false = typing.
        list: bool,
    },
    Help {
        scroll: usize,
    },
    Guide,
    Queue,
    Downloads {
        sel: usize,
        scroll: usize,
    },
    LyricsOptions {
        sel: usize,
    },
    SpectrumOptions {
        sel: usize,
    },
    PlaylistOpen {
        playlists: Vec<PlaylistInfo>,
        sel: usize,
        detail: Option<PlaylistDetail>,
        detail_scroll: usize,
    },
    Palette {
        query: String,
        sel: usize,
        category: usize,
        scroll: usize,
    },
    PlaylistSave {
        name: String,
        from_library: bool,
        error: Option<String>,
        exists: bool,
    },
    #[allow(dead_code)]
    OpenDir {
        input: String,
        error: Option<String>,
        candidates: Vec<String>,
        sel: usize,
        scroll: usize,
    },
    /// Login modal (QR / email / SMS / cookie); field state lives in LoginState.
    Login(LoginState),
    /// Online detail full page (playlist / album / artist); data lives in
    /// Model::online.detail.
    OnlineDetail,
    /// Centred playback error modal for online notices (design §3.6).
    OnlineError(OnlineErrorModal),
    Confirm(ConfirmState),
    Error {
        title: String,
        message: String,
    },
    SessionEnded {
        reason: Option<ShutdownReason>,
        message: String,
    },
    Menu {
        sel: usize,
        scroll: usize,
    },
    FilePicker(FilePicker),
}

impl Overlay {
    pub fn kind(&self) -> OverlayKind {
        match self {
            Overlay::Stage
            | Overlay::Settings
            | Overlay::Search { .. }
            | Overlay::OnlineDetail
            | Overlay::Help { .. }
            | Overlay::Guide
            | Overlay::FilePicker(_) => OverlayKind::FullPage,
            Overlay::Queue
            | Overlay::Downloads { .. }
            | Overlay::LyricsOptions { .. }
            | Overlay::SpectrumOptions { .. }
            | Overlay::PlaylistOpen { .. }
            | Overlay::Menu { .. } => OverlayKind::Sheet,
            _ => OverlayKind::Modal,
        }
    }

    /// Stable identity used for toggling (pressing the same hotkey closes).
    pub fn toggle_key(&self) -> Option<&'static str> {
        match self {
            Overlay::Stage => Some("stage"),
            Overlay::Settings => Some("settings"),
            Overlay::Search { .. } => Some("search"),
            Overlay::Help { .. } => Some("help"),
            Overlay::Guide => Some("guide"),
            Overlay::Queue => Some("queue"),
            Overlay::Downloads { .. } => Some("downloads"),
            Overlay::LyricsOptions { .. } => Some("lyrics_options"),
            Overlay::SpectrumOptions { .. } => Some("spectrum_options"),
            Overlay::PlaylistOpen { .. } => Some("playlists"),
            Overlay::Menu { .. } => Some("menu"),
            Overlay::Palette { .. } => Some("palette"),
            Overlay::PlaylistSave { .. } => Some("playlist_save"),
            Overlay::OpenDir { .. } => Some("open_dir"),
            Overlay::Login(_) => Some("login"),
            Overlay::FilePicker(_) => Some("file_picker"),
            Overlay::OnlineDetail
            | Overlay::OnlineError(_)
            | Overlay::Error { .. }
            | Overlay::Confirm(_)
            | Overlay::SessionEnded { .. } => None,
        }
    }

    /// Text input state: every character key belongs to the layer.
    pub fn takes_text(&self) -> bool {
        match self {
            Overlay::PlaylistSave { .. } | Overlay::OpenDir { .. } | Overlay::Palette { .. } => true,
            Overlay::Login(login) => login.tab != 0,
            Overlay::FilePicker(state) => state.input != PickerInput::None,
            _ => false,
        }
    }

}

/// Ordered layer stack, bottom first. The home room is never in the stack.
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

    pub fn has_modal(&self) -> bool {
        self.items.iter().any(|item| item.kind() == OverlayKind::Modal)
    }

    pub fn has_full_page(&self) -> bool {
        self.items.iter().any(|item| item.kind() == OverlayKind::FullPage)
    }

    pub fn has_text_input(&self) -> bool {
        self.top().map(Overlay::takes_text).unwrap_or(false)
    }

    /// Plain append (confirm dialogs stack on top of whatever opened them).
    pub fn push(&mut self, overlay: Overlay) {
        self.items.push(overlay);
    }

    /// Push a layer, replacing a top layer of the same shape (full page / sheet)
    /// so switching pages keeps the layer height (design §4.2).
    pub fn push_layer(&mut self, overlay: Overlay) {
        let kind = overlay.kind();
        if matches!(kind, OverlayKind::FullPage | OverlayKind::Sheet) {
            if let Some(top) = self.items.last() {
                if top.kind() == kind {
                    self.items.pop();
                }
            }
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

    pub fn first_full_page(&self) -> Option<&Overlay> {
        self.items
            .iter()
            .find(|item| item.kind() == OverlayKind::FullPage)
    }
}

