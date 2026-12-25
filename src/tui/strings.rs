//! Bilingual strings for the new TUI (design §3.1, §4).
//!
//! The CLI keeps its own copy in `cli.rs`; the shared pieces (action names,
//! config paths) are generated from the same tables so the help overlay and
//! the command palette never drift from the key map.

use crate::i18n::Lang;

/// Pick the string for `lang`.
pub fn tr(lang: Lang, cn: &'static str, en: &'static str) -> &'static str {
    match lang {
        Lang::Cn => cn,
        Lang::En => en,
    }
}

/// Pick between two owned strings.
#[allow(dead_code)]
pub fn tr_owned(lang: Lang, cn: String, en: String) -> String {
    match lang {
        Lang::Cn => cn,
        Lang::En => en,
    }
}

/// Help / palette groups in the fixed order of design §4.14.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionGroup {
    Playback,
    List,
    Queue,
    Interface,
    Session,
}

impl ActionGroup {
    pub const ALL: [ActionGroup; 5] = [
        ActionGroup::Playback,
        ActionGroup::List,
        ActionGroup::Queue,
        ActionGroup::Interface,
        ActionGroup::Session,
    ];

    pub fn title(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (ActionGroup::Playback, Lang::Cn) => "播放",
            (ActionGroup::Playback, Lang::En) => "Playback",
            (ActionGroup::List, Lang::Cn) => "列表",
            (ActionGroup::List, Lang::En) => "List",
            (ActionGroup::Queue, Lang::Cn) => "队列与播放列表",
            (ActionGroup::Queue, Lang::En) => "Queue & playlists",
            (ActionGroup::Interface, Lang::Cn) => "界面",
            (ActionGroup::Interface, Lang::En) => "Interface",
            (ActionGroup::Session, Lang::Cn) => "会话",
            (ActionGroup::Session, Lang::En) => "Session",
        }
    }

    pub fn group_of(action: &str) -> ActionGroup {
        match action {
            "play_pause" | "next" | "prev" | "seek_backward" | "seek_forward"
            | "seek_backward_long" | "seek_forward_long" | "volume_down" | "volume_up" | "mute"
            | "mode_seq" | "mode_rev" | "mode_shuffle" | "mode_one" | "mode_all" | "cycle_mode"
            | "cycle_repeat" => ActionGroup::Playback,
            "queue_view" | "queue_move_up" | "queue_move_down" | "remove_from_queue"
            | "clear_queue" | "playlist_open" | "playlist_save" => ActionGroup::Queue,
            "detach" | "quit" => ActionGroup::Session,
            "focus_cycle" | "focus_prev" | "stage_cycle" | "command_palette" | "open_dir"
            | "toggle_cover" | "toggle_spectrum" | "toggle_lyrics" | "rescan" | "refresh_covers"
            | "terminal_guide" | "help" | "back" => ActionGroup::Interface,
            _ => ActionGroup::List,
        }
    }
}

/// Human label for one configurable action (design §4.14 / §8.4).
pub fn action_label(lang: Lang, action: &str) -> Option<&'static str> {
    let label = match (action, lang) {
        ("detach", Lang::Cn) => "脱离（后台继续）",
        ("detach", Lang::En) => "detach (keep playing)",
        ("quit", Lang::Cn) => "停止并结束会话",
        ("quit", Lang::En) => "stop and end the session",
        ("back", Lang::Cn) => "关闭浮层 / 清过滤 / 脱离",
        ("back", Lang::En) => "close overlay / clear filter / detach",
        ("help", Lang::Cn) => "帮助",
        ("help", Lang::En) => "help",
        ("play_pause", Lang::Cn) => "播放/暂停",
        ("play_pause", Lang::En) => "play / pause",
        ("play_selected", Lang::Cn) => "以可见列表为队列播放选中项",
        ("play_selected", Lang::En) => "play selection with the visible list as queue",
        ("next", Lang::Cn) => "下一首",
        ("next", Lang::En) => "next track",
        ("prev", Lang::Cn) => "上一首",
        ("prev", Lang::En) => "previous track",
        ("seek_backward", Lang::Cn) => "后退",
        ("seek_backward", Lang::En) => "seek back",
        ("seek_forward", Lang::Cn) => "前进",
        ("seek_forward", Lang::En) => "seek forward",
        ("seek_backward_long", Lang::Cn) => "长后退",
        ("seek_backward_long", Lang::En) => "long seek back",
        ("seek_forward_long", Lang::Cn) => "长前进",
        ("seek_forward_long", Lang::En) => "long seek forward",
        ("volume_down", Lang::Cn) => "音量减",
        ("volume_down", Lang::En) => "volume down",
        ("volume_up", Lang::Cn) => "音量加",
        ("volume_up", Lang::En) => "volume up",
        ("mute", Lang::Cn) => "静音",
        ("mute", Lang::En) => "mute",
        ("move_down", Lang::Cn) => "下移",
        ("move_down", Lang::En) => "move down",
        ("move_up", Lang::Cn) => "上移",
        ("move_up", Lang::En) => "move up",
        ("page_down", Lang::Cn) => "下一页",
        ("page_down", Lang::En) => "page down",
        ("page_up", Lang::Cn) => "上一页",
        ("page_up", Lang::En) => "page up",
        ("home", Lang::Cn) => "跳到首项",
        ("home", Lang::En) => "go to first",
        ("end", Lang::Cn) => "跳到末项",
        ("end", Lang::En) => "go to last",
        ("mode_seq", Lang::Cn) => "模式：顺序",
        ("mode_seq", Lang::En) => "mode: sequential",
        ("mode_rev", Lang::Cn) => "模式：倒序",
        ("mode_rev", Lang::En) => "mode: reverse",
        ("mode_shuffle", Lang::Cn) => "模式：随机",
        ("mode_shuffle", Lang::En) => "mode: shuffle",
        ("mode_one", Lang::Cn) => "模式：单曲循环",
        ("mode_one", Lang::En) => "mode: repeat one",
        ("mode_all", Lang::Cn) => "模式：列表循环",
        ("mode_all", Lang::En) => "mode: repeat all",
        ("cycle_mode", Lang::Cn) => "循环模式预设",
        ("cycle_mode", Lang::En) => "cycle mode preset",
        ("cycle_repeat", Lang::Cn) => "循环重复方式",
        ("cycle_repeat", Lang::En) => "cycle repeat",
        ("cycle_view", Lang::Cn) => "切换视图（含设置）",
        ("cycle_view", Lang::En) => "cycle view (incl. settings)",
        ("cycle_sort", Lang::Cn) => "切换排序",
        ("cycle_sort", Lang::En) => "cycle sort",
        ("search", Lang::Cn) => "搜索过滤",
        ("search", Lang::En) => "search / filter",
        ("queue_view", Lang::Cn) => "展开/收起队列",
        ("queue_view", Lang::En) => "toggle queue panel",
        ("play_next", Lang::Cn) => "下一首播放",
        ("play_next", Lang::En) => "play next",
        ("add_to_queue", Lang::Cn) => "加入队尾",
        ("add_to_queue", Lang::En) => "add to queue",
        ("remove_from_queue", Lang::Cn) => "从队列移除",
        ("remove_from_queue", Lang::En) => "remove from queue",
        ("queue_move_up", Lang::Cn) => "队列上移",
        ("queue_move_up", Lang::En) => "move up in queue",
        ("queue_move_down", Lang::Cn) => "队列下移",
        ("queue_move_down", Lang::En) => "move down in queue",
        ("clear_queue", Lang::Cn) => "清空队列并停止",
        ("clear_queue", Lang::En) => "clear queue and stop",
        ("goto_now", Lang::Cn) => "跳到当前曲",
        ("goto_now", Lang::En) => "jump to the current track",
        ("toggle_follow", Lang::Cn) => "跟随当前曲",
        ("toggle_follow", Lang::En) => "follow the current track",
        ("toggle_cover", Lang::Cn) => "封面显隐",
        ("toggle_cover", Lang::En) => "toggle cover",
        ("toggle_spectrum", Lang::Cn) => "频谱开关",
        ("toggle_spectrum", Lang::En) => "toggle spectrum",
        ("toggle_lyrics", Lang::Cn) => "歌词列显隐",
        ("toggle_lyrics", Lang::En) => "toggle lyrics column",
        ("playlist_open", Lang::Cn) => "打开播放列表",
        ("playlist_open", Lang::En) => "open playlists",
        ("playlist_save", Lang::Cn) => "保存播放列表",
        ("playlist_save", Lang::En) => "save playlist",
        ("rescan", Lang::Cn) => "重新扫描曲库",
        ("rescan", Lang::En) => "rescan library",
        ("refresh_covers", Lang::Cn) => "清空封面缓存",
        ("refresh_covers", Lang::En) => "clear the cover cache",
        ("terminal_guide", Lang::Cn) => "终端安装引导",
        ("terminal_guide", Lang::En) => "terminal install guide",
        ("focus_cycle", Lang::Cn) => "切换焦点",
        ("focus_cycle", Lang::En) => "cycle focus",
        ("focus_prev", Lang::Cn) => "反向切换焦点",
        ("focus_prev", Lang::En) => "cycle focus backwards",
        ("stage_cycle", Lang::Cn) => "折叠/恢复舞台",
        ("stage_cycle", Lang::En) => "collapse / restore stage",
        ("command_palette", Lang::Cn) => "命令面板",
        ("command_palette", Lang::En) => "command palette",
        ("open_dir", Lang::Cn) => "选择曲库文件夹",
        ("open_dir", Lang::En) => "choose library folders",
        ("view_all", Lang::Cn) => "视图：全部",
        ("view_all", Lang::En) => "view: all",
        ("view_albums", Lang::Cn) => "视图：专辑",
        ("view_albums", Lang::En) => "view: albums",
        ("view_artists", Lang::Cn) => "视图：艺术家",
        ("view_artists", Lang::En) => "view: artists",
        ("view_folders", Lang::Cn) => "视图：文件夹",
        ("view_folders", Lang::En) => "view: folders",
        _ => return None,
    };
    Some(label)
}

/// Browse view names shown in the header tabs (design §4.1).
pub fn view_name(lang: Lang, view: crate::core::view::BrowseView) -> &'static str {
    use crate::core::view::BrowseView::*;
    match (view, lang) {
        (All, Lang::Cn) => "全部",
        (All, Lang::En) => "All",
        (Albums, Lang::Cn) => "专辑",
        (Albums, Lang::En) => "Albums",
        (Artists, Lang::Cn) => "艺术家",
        (Artists, Lang::En) => "Artists",
        (Folders, Lang::Cn) => "文件夹",
        (Folders, Lang::En) => "Folders",
        (Settings, Lang::Cn) => "设置",
        (Settings, Lang::En) => "Settings",
    }
}

/// STAGE tab names (design §4.6 / §4.11 / §4.12).
#[allow(dead_code)]
pub fn stage_tab_name(lang: Lang, tab: crate::config::StageTab) -> &'static str {
    use crate::config::StageTab::*;
    match (tab, lang) {
        (Cover, Lang::Cn) => "封面",
        (Cover, Lang::En) => "cover",
        (Lyrics, Lang::Cn) => "歌词",
        (Lyrics, Lang::En) => "lyrics",
        (Queue, Lang::Cn) => "队列",
        (Queue, Lang::En) => "queue",
    }
}
