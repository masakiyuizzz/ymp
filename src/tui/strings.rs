//! Bilingual strings for the Cloud II TUI (design §9).
//!
//! Every user-facing label goes through `tr(lang, cn, en)`; the help page and
//! command palette read the same action table as the key map.

use crate::i18n::Lang;

/// Pick the string for `lang`.
pub fn tr(lang: Lang, cn: &'static str, en: &'static str) -> &'static str {
    match lang {
        Lang::Cn => cn,
        Lang::En => en,
    }
}

/// Pick between two owned strings.
pub fn tr_owned(lang: Lang, cn: String, en: String) -> String {
    match lang {
        Lang::Cn => cn,
        Lang::En => en,
    }
}

/// Help / palette groups (design §3.9: six groups, two columns on wide).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionGroup {
    Playback,
    Stage,
    Layers,
    List,
    Session,
    Pointer,
}

impl ActionGroup {
    pub const ALL: [ActionGroup; 6] = [
        ActionGroup::Playback,
        ActionGroup::Stage,
        ActionGroup::Layers,
        ActionGroup::List,
        ActionGroup::Session,
        ActionGroup::Pointer,
    ];

    pub fn title(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (ActionGroup::Playback, Lang::Cn) => "播放",
            (ActionGroup::Playback, Lang::En) => "Playback",
            (ActionGroup::Stage, Lang::Cn) => "舞台与右栏",
            (ActionGroup::Stage, Lang::En) => "Stage & side column",
            (ActionGroup::Layers, Lang::Cn) => "呼出层（热键 = 弹窗）",
            (ActionGroup::Layers, Lang::En) => "Layers (hotkey = panel)",
            (ActionGroup::List, Lang::Cn) => "层内与列表",
            (ActionGroup::List, Lang::En) => "Inside lists",
            (ActionGroup::Session, Lang::Cn) => "会话",
            (ActionGroup::Session, Lang::En) => "Session",
            (ActionGroup::Pointer, Lang::Cn) => "焦点与鼠标",
            (ActionGroup::Pointer, Lang::En) => "Focus & mouse",
        }
    }

    pub fn group_of(action: &str) -> ActionGroup {
        match action {
            "play_pause" | "seek_backward" | "seek_forward" | "seek_backward_long"
            | "seek_forward_long" | "next" | "prev" | "volume_down" | "volume_up" | "mute"
            | "mode_seq" | "mode_rev" | "mode_shuffle" | "mode_one" | "mode_all"
            | "cycle_mode" | "cycle_repeat" => ActionGroup::Playback,
            "toggle_spectrum" | "spectrum_style_next" | "toggle_lyrics" | "toggle_cover"
            | "stage_cycle" | "lyrics_options" | "stage" => ActionGroup::Stage,
            "search" | "queue_view" | "cycle_view" | "menu" | "help" | "command_palette"
            | "playlist_open" | "playlist_save" | "open_dir" | "downloads"
            | "terminal_guide" | "source_switch" => ActionGroup::Layers,
            "move_down" | "move_up" | "page_down" | "page_up" | "home" | "end"
            | "play_selected" | "play_next" | "add_to_queue" | "remove_from_queue"
            | "queue_move_up" | "queue_move_down" | "clear_queue" | "goto_now"
            | "toggle_follow" | "cycle_sort" | "rescan" | "refresh_covers" | "view_all"
            | "view_albums" | "view_artists" | "view_folders" | "search_scope_next" => {
                ActionGroup::List
            }
            "detach" | "quit" | "back" => ActionGroup::Session,
            _ => ActionGroup::Pointer,
        }
    }
}

/// Human label for one configurable action.
pub fn action_label(lang: Lang, action: &str) -> Option<&'static str> {
    let label = match (action, lang) {
        ("detach", Lang::Cn) => "脱离（后台继续）",
        ("detach", Lang::En) => "detach (keep playing)",
        ("quit", Lang::Cn) => "停止并结束会话",
        ("quit", Lang::En) => "stop and end the session",
        ("back", Lang::Cn) => "关闭顶层 / 返回 / 逐级收起",
        ("back", Lang::En) => "close top layer / back / pop",
        ("help", Lang::Cn) => "键位帮助",
        ("help", Lang::En) => "key help",
        ("play_pause", Lang::Cn) => "播放 / 暂停",
        ("play_pause", Lang::En) => "play / pause",
        ("play_selected", Lang::Cn) => "播放选中（可见列表为队列）",
        ("play_selected", Lang::En) => "play selection with the visible list as queue",
        ("next", Lang::Cn) => "下一首",
        ("next", Lang::En) => "next track",
        ("prev", Lang::Cn) => "上一首",
        ("prev", Lang::En) => "previous track",
        ("seek_backward", Lang::Cn) => "后退 5 秒",
        ("seek_backward", Lang::En) => "seek back 5s",
        ("seek_forward", Lang::Cn) => "前进 5 秒",
        ("seek_forward", Lang::En) => "seek forward 5s",
        ("seek_backward_long", Lang::Cn) => "后退 30 秒",
        ("seek_backward_long", Lang::En) => "seek back 30s",
        ("seek_forward_long", Lang::Cn) => "前进 30 秒",
        ("seek_forward_long", Lang::En) => "seek forward 30s",
        ("volume_down", Lang::Cn) => "音量减",
        ("volume_down", Lang::En) => "volume down",
        ("volume_up", Lang::Cn) => "音量加",
        ("volume_up", Lang::En) => "volume up",
        ("mute", Lang::Cn) => "静音切换",
        ("mute", Lang::En) => "mute toggle",
        ("move_down", Lang::Cn) => "下移选择",
        ("move_down", Lang::En) => "move selection down",
        ("move_up", Lang::Cn) => "上移选择",
        ("move_up", Lang::En) => "move selection up",
        ("page_down", Lang::Cn) => "翻页",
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
        ("mode_shuffle", Lang::Cn) => "模式：洗牌",
        ("mode_shuffle", Lang::En) => "mode: shuffle",
        ("mode_one", Lang::Cn) => "模式：单曲循环",
        ("mode_one", Lang::En) => "mode: repeat one",
        ("mode_all", Lang::Cn) => "模式：列表循环",
        ("mode_all", Lang::En) => "mode: repeat all",
        ("cycle_mode", Lang::Cn) => "循环播放模式（预设）",
        ("cycle_mode", Lang::En) => "cycle playback mode",
        ("cycle_repeat", Lang::Cn) => "循环重复方式",
        ("cycle_repeat", Lang::En) => "cycle repeat",
        ("cycle_view", Lang::Cn) => "设置",
        ("cycle_view", Lang::En) => "settings",
        ("cycle_sort", Lang::Cn) => "切换排序",
        ("cycle_sort", Lang::En) => "cycle sort",
        ("search", Lang::Cn) => "搜索",
        ("search", Lang::En) => "search",
        ("queue_view", Lang::Cn) => "队列",
        ("queue_view", Lang::En) => "queue",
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
        ("clear_queue", Lang::Cn) => "清空队列（需确认）",
        ("clear_queue", Lang::En) => "clear queue (confirm)",
        ("goto_now", Lang::Cn) => "跳到当前曲",
        ("goto_now", Lang::En) => "jump to the current track",
        ("toggle_follow", Lang::Cn) => "歌词跟随 / 列表跟随",
        ("toggle_follow", Lang::En) => "lyric follow / follow playing",
        ("toggle_cover", Lang::Cn) => "封面显隐",
        ("toggle_cover", Lang::En) => "toggle cover",
        ("toggle_spectrum", Lang::Cn) => "频谱选项",
        ("toggle_spectrum", Lang::En) => "spectrum options",
        ("spectrum_style_next", Lang::Cn) => "循环频谱样式（8 种）",
        ("spectrum_style_next", Lang::En) => "cycle spectrum style (8)",
        ("toggle_lyrics", Lang::Cn) => "歌词：逐字 + 翻译 / 逐字 / 整行 / 关",
        ("toggle_lyrics", Lang::En) => "lyrics: words + translation / words / line / off",
        ("lyrics_options", Lang::Cn) => "歌词选项",
        ("lyrics_options", Lang::En) => "lyric options",
        ("playlist_open", Lang::Cn) => "播放列表",
        ("playlist_open", Lang::En) => "playlists",
        ("playlist_save", Lang::Cn) => "保存队列",
        ("playlist_save", Lang::En) => "save queue",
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
        ("stage_cycle", Lang::Cn) => "右栏切换（已移除）",
        ("stage_cycle", Lang::En) => "side column cycle (removed)",
        ("stage", Lang::Cn) => "舞台（整窗）",
        ("stage", Lang::En) => "stage (full window)",
        ("source_switch", Lang::Cn) => "切换来源（本地 / 网易云）",
        ("source_switch", Lang::En) => "switch source (Local / NetEase)",
        ("menu", Lang::Cn) => "快捷菜单",
        ("menu", Lang::En) => "menu",
        ("downloads", Lang::Cn) => "下载与缓存（首页 / 舞台）",
        ("downloads", Lang::En) => "downloads & cache (home / stage)",
        ("search_scope_next", Lang::Cn) => "搜索页：切换范围",
        ("search_scope_next", Lang::En) => "search: next scope",
        ("command_palette", Lang::Cn) => "命令面板",
        ("command_palette", Lang::En) => "command palette",
        ("open_dir", Lang::Cn) => "选择曲库文件夹",
        ("open_dir", Lang::En) => "choose library folder",
        ("view_all", Lang::Cn) => "馆藏：全部曲目",
        ("view_all", Lang::En) => "shelf: all tracks",
        ("view_albums", Lang::Cn) => "馆藏：专辑",
        ("view_albums", Lang::En) => "shelf: albums",
        ("view_artists", Lang::Cn) => "馆藏：艺术家",
        ("view_artists", Lang::En) => "shelf: artists",
        ("view_folders", Lang::Cn) => "馆藏：文件夹",
        ("view_folders", Lang::En) => "shelf: folders",
        _ => return None,
    };
    Some(label)
}

/// Browse view names.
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

/// Playback order / repeat label for the transport and queue header.
pub fn mode_label(lang: Lang, order: crate::core::PlaybackOrder, repeat: crate::core::Repeat) -> &'static str {
    use crate::core::{PlaybackOrder, Repeat};
    match (order, repeat) {
        (PlaybackOrder::Shuffle, _) => tr(lang, "洗牌", "Shuffle"),
        (_, Repeat::One) => tr(lang, "单曲循环", "Repeat one"),
        (PlaybackOrder::Rev, _) => tr(lang, "倒序", "Reverse"),
        (_, Repeat::All) => tr(lang, "列表循环", "Repeat all"),
        _ => tr(lang, "顺序", "Sequential"),
    }
}

/// Greeting + question for the local hour (7 brackets, design §3.2).
pub fn greeting(lang: Lang, hour: u32) -> (&'static str, &'static str) {
    match (lang, hour) {
        (Lang::Cn, 5..=7) => ("清晨好，夜航船。", "今天从哪首歌开始？"),
        (Lang::Cn, 8..=10) => ("上午好，夜航船。", "今天想听点什么？"),
        (Lang::Cn, 11..=12) => ("中午好，夜航船。", "午休来一首？"),
        (Lang::Cn, 13..=16) => ("下午好，夜航船。", "来点下午茶音乐？"),
        (Lang::Cn, 17..=18) => ("傍晚好，夜航船。", "暮色配首歌？"),
        (Lang::Cn, 19..=22) => ("晚上好，夜航船。", "今晚想听点什么？"),
        (Lang::Cn, _) => ("夜深了，夜航船。", "还不想睡吗？"),
        (Lang::En, 5..=7) => ("Good early morning.", "Which song starts the day?"),
        (Lang::En, 8..=10) => ("Good morning.", "What would you like to hear?"),
        (Lang::En, 11..=12) => ("Good noon.", "A song for the break?"),
        (Lang::En, 13..=16) => ("Good afternoon.", "Some afternoon music?"),
        (Lang::En, 17..=18) => ("Good dusk.", "A track for the dusk?"),
        (Lang::En, 19..=22) => ("Good evening.", "What shall we play tonight?"),
        (Lang::En, _) => ("Late night.", "Not sleepy yet?"),
    }
}
