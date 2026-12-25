//! Action dispatch: every configurable action of `KEY_ACTIONS` lands here
//! (design §4, §9.1).

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::core::{PlaybackOrder, Preset, Repeat};
use crate::daemon::{
    ClientError, MuteSpec, NoticeKind, PlaylistAction, QueueAction, QueueSnapshot, RpcCommand,
    RpcResult, SeekSpec, SessionClient, VolumeSpec,
};
use crate::theme::expand_home_path;

use super::cover::CoverEngine;
use super::file_picker::{self, FilePicker, PickerMode};
use super::model::{Exit, Focus, Model};
use super::overlay::{DrawerKind, Overlay};
use super::strings::tr;

/// The RPC surface used by action dispatch. Implemented by the real
/// `SessionClient` and by in-memory test doubles, so every UI interaction can
/// be exercised without a daemon.
pub trait RpcClient {
    fn request(&mut self, command: RpcCommand) -> Result<RpcResult, ClientError>;
    fn queue_snapshot(&mut self) -> Result<QueueSnapshot, ClientError>;
}

impl RpcClient for SessionClient {
    fn request(&mut self, command: RpcCommand) -> Result<RpcResult, ClientError> {
        SessionClient::request(self, command)
    }

    fn queue_snapshot(&mut self) -> Result<QueueSnapshot, ClientError> {
        SessionClient::queue_snapshot(self)
    }
}

/// Everything an action may touch.
pub struct Ctx<'a> {
    pub model: &'a mut Model,
    pub client: &'a mut dyn RpcClient,
    pub cover: &'a mut CoverEngine,
    pub now: Instant,
}

fn report(ctx: &mut Ctx, message: String) {
    let now = ctx.now;
    ctx.model.push_toast(NoticeKind::Error, message.clone(), now);
    ctx.model.set_banner(message, now);
}

fn info(ctx: &mut Ctx, message: String) {
    let now = ctx.now;
    ctx.model.push_toast(NoticeKind::Info, message, now);
}

fn send(ctx: &mut Ctx, command: RpcCommand) -> Option<RpcResult> {
    match ctx.client.request(command) {
        Ok(result) => Some(result),
        Err(error) => {
            report(ctx, error.message());
            None
        }
    }
}

fn current_preset(model: &Model) -> Preset {
    let Some(status) = model.status.as_ref() else {
        return Preset::Seq;
    };
    match (status.order, status.repeat) {
        (PlaybackOrder::Shuffle, _) => Preset::Shuffle,
        (_, Repeat::One) => Preset::One,
        (PlaybackOrder::Rev, Repeat::Off) => Preset::Rev,
        (_, Repeat::All) => Preset::All,
        _ => Preset::Seq,
    }
}

fn seek_relative(ctx: &mut Ctx, seconds: i64) {
    let command = RpcCommand::Seek {
        target: SeekSpec::relative(seconds.saturating_mul(1000)),
    };
    send(ctx, command);
}

pub fn seek_absolute(ctx: &mut Ctx, ms: u64) {
    let command = RpcCommand::Seek {
        target: SeekSpec::absolute(ms),
    };
    send(ctx, command);
}

/// True when the queue panel has the keyboard focus (or a queue drawer is
/// open).
pub fn queue_context(model: &Model) -> bool {
    (model.focus == Focus::Queue && (model.queue_visible() || model.layout_hint.queue_visible))
        || model
            .overlays
            .items()
            .iter()
            .any(|item| matches!(item, Overlay::Drawer { what: DrawerKind::Queue }))
}

/// `play_selected`: the visible list becomes the queue and playback starts at
/// the selected entry (design §2.6, ymp.md §4.2).
pub fn play_selected(ctx: &mut Ctx) {
    let paths = ctx.model.visible_track_paths();
    if paths.is_empty() {
        let message = tr(ctx.model.lang, "没有可播放的曲目", "nothing to play").to_string();
        info(ctx, message);
        return;
    }
    let wanted = ctx
        .model
        .selected_track_path()
        .unwrap_or_else(|| paths[0].clone());
    let command = RpcCommand::Play {
        paths,
        autoplay: false,
    };
    if send(ctx, command).is_none() {
        return;
    }
    match ctx.client.queue_snapshot() {
        Ok(queue) => {
            let index = queue
                .items
                .iter()
                .position(|entry| entry.track.path == wanted)
                .unwrap_or(0);
            ctx.model.apply_queue(queue);
            let jump = RpcCommand::Queue {
                action: QueueAction::Play { index },
            };
            send(ctx, jump);
        }
        Err(error) => report(ctx, error.message()),
    }
}

fn playlist_list(ctx: &mut Ctx) -> Option<Vec<crate::daemon::PlaylistInfo>> {
    let command = RpcCommand::Playlist {
        action: PlaylistAction::List,
    };
    match ctx.client.request(command) {
        Ok(RpcResult::PlaylistList { playlists }) => Some(playlists),
        Ok(_) => None,
        Err(error) => {
            report(ctx, error.message());
            None
        }
    }
}

fn playlist_show(ctx: &mut Ctx, name: String) -> Option<crate::daemon::PlaylistDetail> {
    let command = RpcCommand::Playlist {
        action: PlaylistAction::Show { name },
    };
    match ctx.client.request(command) {
        Ok(RpcResult::PlaylistShow(detail)) => Some(detail),
        _ => None,
    }
}

fn playlist_open(ctx: &mut Ctx) {
    let Some(playlists) = playlist_list(ctx) else {
        return;
    };
    let detail = match playlists.first() {
        Some(first) => playlist_show(ctx, first.name.clone()),
        None => None,
    };
    let now = ctx.now;
    ctx.model.open_overlay(
        Overlay::PlaylistOpen {
            playlists,
            sel: 0,
            detail,
            confirm_delete: false,
            detail_scroll: 0,
            list_scroll: 0,
        },
        now,
    );
}

/// Refresh the detail pane of the playlist popover for its selection.
pub fn playlist_refresh_detail(ctx: &mut Ctx) {
    let name = match ctx.model.overlays.top() {
        Some(Overlay::PlaylistOpen { playlists, sel, .. }) => {
            playlists.get(*sel).map(|item| item.name.clone())
        }
        _ => None,
    };
    let Some(name) = name else {
        return;
    };
    let detail = playlist_show(ctx, name);
    if let Some(Overlay::PlaylistOpen {
        detail: slot,
        confirm_delete,
        detail_scroll,
        ..
    }) = ctx.model.overlays.top_mut()
    {
        *slot = detail;
        *confirm_delete = false;
        *detail_scroll = 0;
    }
    ctx.model.mark_dirty();
}

pub fn playlist_play_selected(ctx: &mut Ctx) {
    let name = match ctx.model.overlays.top() {
        Some(Overlay::PlaylistOpen { playlists, sel, .. }) => {
            playlists.get(*sel).map(|item| item.name.clone())
        }
        _ => None,
    };
    let Some(name) = name else {
        return;
    };
    let command = RpcCommand::Playlist {
        action: PlaylistAction::Play { name },
    };
    if send(ctx, command).is_some() {
        let now = ctx.now;
        ctx.model.close_overlay(now);
    }
}

pub fn playlist_remove_selected(ctx: &mut Ctx) {
    let (name, confirmed) = match ctx.model.overlays.top() {
        Some(Overlay::PlaylistOpen {
            playlists,
            sel,
            confirm_delete,
            ..
        }) => (
            playlists.get(*sel).map(|item| item.name.clone()),
            *confirm_delete,
        ),
        _ => (None, false),
    };
    let Some(name) = name else {
        return;
    };
    if !confirmed {
        if let Some(Overlay::PlaylistOpen { confirm_delete, .. }) = ctx.model.overlays.top_mut() {
            *confirm_delete = true;
        }
        ctx.model.mark_dirty();
        return;
    }
    let command = RpcCommand::Playlist {
        action: PlaylistAction::Remove { name },
    };
    if send(ctx, command).is_some() {
        playlist_open(ctx);
    }
}

pub fn playlist_save_submit(ctx: &mut Ctx, name: String, from_library: bool, force: bool) {
    if !valid_playlist_name(&name) {
        let message = tr(
            ctx.model.lang,
            "允许字符：A-Z a-z 0-9 . _ -",
            "allowed characters: A-Z a-z 0-9 . _ -",
        )
        .to_string();
        if let Some(Overlay::PlaylistSave { error, .. }) = ctx.model.overlays.top_mut() {
            *error = Some(message);
        }
        ctx.model.mark_dirty();
        return;
    }
    let command = RpcCommand::Playlist {
        action: PlaylistAction::Save {
            name,
            force,
            from_library,
        },
    };
    match ctx.client.request(command) {
        Ok(_) => {
            let now = ctx.now;
            ctx.model.close_overlay(now);
            let message = tr(ctx.model.lang, "播放列表已保存", "playlist saved").to_string();
            info(ctx, message);
        }
        Err(error) => {
            let message = error.message();
            if let Some(Overlay::PlaylistSave {
                error: slot,
                exists,
                ..
            }) = ctx.model.overlays.top_mut()
            {
                *exists = true;
                *slot = Some(message);
            }
            ctx.model.mark_dirty();
        }
    }
}

pub fn valid_playlist_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn set_library_roots(ctx: &mut Ctx, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    let command = RpcCommand::SetLibraryRoots { paths };
    if send(ctx, command).is_some() {
        let now = ctx.now;
        ctx.model.close_overlay(now);
    }
}

/// Dispatch one action name. Returns false when the action is unknown.
pub fn dispatch(ctx: &mut Ctx, action: &str) -> bool {
    let lang = ctx.model.lang;
    match action {
        "detach" => {
            let now = ctx.now;
            ctx.model.anim.detach_flash = Some(now);
            ctx.model.exit = Some(Exit::Detach);
        }
        "quit" => {
            let _ = ctx.client.request(RpcCommand::Quit { all: false });
            ctx.model.exit = Some(Exit::Quit);
        }
        "back" => {
            let now = ctx.now;
            if ctx.model.close_overlay(now) {
                return true;
            }
            if ctx.model.searching || ctx.model.filter_active {
                ctx.model.clear_filter();
                return true;
            }
            if ctx.model.view == crate::core::view::BrowseView::Settings {
                let back = ctx.model.settings_return_view();
                ctx.model.set_view(back);
                return true;
            }
            if ctx.model.leave_drill() {
                return true;
            }
            ctx.model.anim.detach_flash = Some(now);
            ctx.model.exit = Some(Exit::Detach);
        }
        "help" => {
            let now = ctx.now;
            if matches!(ctx.model.overlays.top(), Some(Overlay::Help { .. })) {
                ctx.model.close_overlay(now);
            } else {
                ctx.model.open_overlay(Overlay::Help { scroll: 0 }, now);
            }
        }
        "play_pause" => {
            let idle = ctx
                .model
                .status
                .as_ref()
                .map(|status| status.track.is_none() && status.queue_len == 0)
                .unwrap_or(true);
            if idle {
                play_selected(ctx);
            } else {
                send(ctx, RpcCommand::Toggle);
            }
        }
        "play_selected" => {
            if !ctx.model.enter_selected_group() {
                play_selected(ctx);
            }
        }
        "next" => {
            send(ctx, RpcCommand::Next);
        }
        "prev" => {
            send(ctx, RpcCommand::Prev);
        }
        "seek_backward" => {
            let step = ctx.model.cfg.playback.seek_step_secs as i64;
            seek_relative(ctx, -step);
        }
        "seek_forward" => {
            let step = ctx.model.cfg.playback.seek_step_secs as i64;
            seek_relative(ctx, step);
        }
        "seek_backward_long" => {
            let step = ctx.model.cfg.playback.seek_long_step_secs as i64;
            seek_relative(ctx, -step);
        }
        "seek_forward_long" => {
            let step = ctx.model.cfg.playback.seek_long_step_secs as i64;
            seek_relative(ctx, step);
        }
        "volume_down" => {
            let step = ctx.model.cfg.playback.volume_step as i16;
            let command = RpcCommand::Volume {
                value: VolumeSpec::adjust(-step),
            };
            send(ctx, command);
        }
        "volume_up" => {
            let step = ctx.model.cfg.playback.volume_step as i16;
            let command = RpcCommand::Volume {
                value: VolumeSpec::adjust(step),
            };
            send(ctx, command);
        }
        "mute" => {
            let command = RpcCommand::Mute {
                state: MuteSpec::Toggle,
            };
            send(ctx, command);
        }
        "move_down" | "move_up" | "page_down" | "page_up" | "home" | "end" => {
            let delta = match action {
                "move_down" => 1,
                "move_up" => -1,
                _ => 0,
            };
            if queue_context(ctx.model) {
                let height = ctx.model.queue_height as i32;
                let len = ctx.model.queue.items.len();
                match action {
                    "home" => {
                        ctx.model.queue_sel = 0;
                        let current_height = ctx.model.queue_height;
                        ctx.model.sync_queue_offset(current_height);
                    }
                    "end" => {
                        ctx.model.queue_sel = len.saturating_sub(1);
                        let current_height = ctx.model.queue_height;
                        ctx.model.sync_queue_offset(current_height);
                    }
                    "page_down" => ctx.model.move_queue_sel(height),
                    "page_up" => ctx.model.move_queue_sel(-height),
                    _ => ctx.model.move_queue_sel(delta),
                }
                ctx.model.mark_dirty();
            } else if ctx.model.focus == Focus::Stage && ctx.model.show_lyrics {
                let total = ctx.model.lyrics.lines.len().max(ctx.model.lyrics.plain.len());
                if total == 0 {
                    ctx.model.mark_dirty();
                    return true;
                }
                let total = ctx.model.lyrics.lines.len().max(ctx.model.lyrics.plain.len());
                let last = total.saturating_sub(1);
                match action {
                    "home" => ctx.model.lyrics_scroll = 0,
                    "end" => ctx.model.lyrics_scroll = last,
                    "page_up" => {
                        ctx.model.lyrics_scroll = ctx.model.lyrics_scroll.saturating_sub(3)
                    }
                    "page_down" => {
                        ctx.model.lyrics_scroll = (ctx.model.lyrics_scroll + 3).min(last)
                    }
                    "move_up" => {
                        ctx.model.lyrics_scroll = ctx.model.lyrics_scroll.saturating_sub(1)
                    }
                    _ => ctx.model.lyrics_scroll = (ctx.model.lyrics_scroll + 1).min(last),
                }
                ctx.model.lyrics_manual_until = Some(ctx.now + std::time::Duration::from_secs(3));
                ctx.model.mark_dirty();
            } else {
                match action {
                    "page_down" => ctx.model.page(1),
                    "page_up" => ctx.model.page(-1),
                    "home" => ctx.model.home(),
                    "end" => ctx.model.end(),
                    _ => ctx.model.move_sel(delta),
                }
            }
        }
        "mode_seq" => {
            send(ctx, RpcCommand::Mode { preset: Preset::Seq });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_rev" => {
            send(ctx, RpcCommand::Mode { preset: Preset::Rev });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_shuffle" => {
            send(ctx, RpcCommand::Mode { preset: Preset::Shuffle });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_one" => {
            send(ctx, RpcCommand::Mode { preset: Preset::One });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_all" => {
            send(ctx, RpcCommand::Mode { preset: Preset::All });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "cycle_mode" => {
            let next = current_preset(ctx.model).next();
            let command = RpcCommand::Mode { preset: next };
            send(ctx, command);
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "cycle_repeat" => {
            let next = ctx
                .model
                .status
                .as_ref()
                .map(|status| status.repeat.next())
                .unwrap_or(Repeat::All);
            let command = RpcCommand::Repeat { repeat: next };
            send(ctx, command);
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "cycle_view" => {
            // s restores a collapsed left pane first (without changing the
            // view); the next press cycles views.
            if ctx.model.left_collapsed {
                ctx.model.left_collapsed = false;
                ctx.model.mark_dirty();
                return true;
            }
            let next = ctx.model.view.next();
            ctx.model.set_view(next);
        }
        "view_all" => {
            if ctx.model.left_collapsed {
                ctx.model.left_collapsed = false;
            }
            ctx.model.set_view(crate::core::view::BrowseView::All)
        }
        "view_albums" => {
            if ctx.model.left_collapsed {
                ctx.model.left_collapsed = false;
            }
            ctx.model.set_view(crate::core::view::BrowseView::Albums)
        }
        "view_artists" => {
            if ctx.model.left_collapsed {
                ctx.model.left_collapsed = false;
            }
            ctx.model.set_view(crate::core::view::BrowseView::Artists)
        }
        "view_folders" => {
            if ctx.model.left_collapsed {
                ctx.model.left_collapsed = false;
            }
            ctx.model.set_view(crate::core::view::BrowseView::Folders)
        }
        "cycle_sort" => {
            ctx.model.cycle_sort();
            let message =
                tr(lang, "排序已切换（仅本次界面）", "sort changed (this UI only)").to_string();
            info(ctx, message);
        }
        "search" => {
            ctx.model.start_search();
        }
        "queue_view" => {
            if ctx.model.view_hides_queue() {
                let message = tr(
                    lang,
                    "当前视图不显示队列（切回全部 / 专辑 / 艺术家）",
                    "the queue is hidden in this view (switch to All / Albums / Artists)",
                )
                .to_string();
                info(ctx, message);
                return true;
            }
            let was_open = ctx.model.queue_expanded && !ctx.model.left_collapsed;
            if ctx.model.toggle_queue() {
                ctx.model.focus = if was_open { Focus::List } else { Focus::Queue };
                ctx.model.mark_dirty();
            }
        }
        "play_next" => {
            let paths = ctx.model.selected_paths();
            if !paths.is_empty() {
                let command = RpcCommand::Queue {
                    action: QueueAction::Next { paths },
                };
                send(ctx, command);
            }
        }
        "add_to_queue" => {
            let paths = ctx.model.selected_paths();
            if !paths.is_empty() {
                let command = RpcCommand::Queue {
                    action: QueueAction::Add { paths },
                };
                send(ctx, command);
            }
        }
        "remove_from_queue" => {
            if !queue_context(ctx.model) {
                let message = tr(lang, "请先打开队列视图", "open the queue view first").to_string();
                info(ctx, message);
                return true;
            }
            let index = ctx.model.queue_sel;
            let command = RpcCommand::Queue {
                action: QueueAction::Remove { index },
            };
            send(ctx, command);
        }
        "queue_move_up" | "queue_move_down" => {
            if !queue_context(ctx.model) {
                let message = tr(lang, "请先打开队列视图", "open the queue view first").to_string();
                info(ctx, message);
                return true;
            }
            let from = ctx.model.queue_sel;
            let len = ctx.model.queue.items.len();
            if len < 2 {
                return true;
            }
            let to = if action == "queue_move_up" {
                from.saturating_sub(1)
            } else {
                (from + 1).min(len - 1)
            };
            if to == from {
                return true;
            }
            let command = RpcCommand::Queue {
                action: QueueAction::Move { from, to },
            };
            send(ctx, command);
            ctx.model.queue_sel = to;
            let height = ctx.model.queue_height;
            ctx.model.sync_queue_offset(height);
        }
        "clear_queue" => {
            let command = RpcCommand::Queue {
                action: QueueAction::Clear,
            };
            send(ctx, command);
        }
        "goto_now" => {
            ctx.model.focus = Focus::List;
            ctx.model.select_current_track();
        }
        "toggle_follow" => {
            ctx.model.follow = !ctx.model.follow;
            if ctx.model.follow {
                ctx.model.select_current_track();
            }
            ctx.model.mark_dirty();
        }
        "toggle_cover" => {
            ctx.model.show_cover = !ctx.model.show_cover;
            ctx.model.mark_dirty();
        }
        "toggle_spectrum" => {
            ctx.model.show_spectrum = !ctx.model.show_spectrum;
            ctx.model.mark_dirty();
        }
        "toggle_lyrics" => {
            ctx.model.show_lyrics = !ctx.model.show_lyrics;
            if ctx.model.show_lyrics {
                ctx.model.focus = Focus::Stage;
            }
            ctx.model.mark_dirty();
        }
        "playlist_open" => playlist_open(ctx),
        "playlist_save" => {
            let name = default_playlist_name();
            let now = ctx.now;
            ctx.model.open_overlay(
                Overlay::PlaylistSave {
                    name,
                    from_library: false,
                    error: None,
                    exists: false,
                },
                now,
            );
        }
        "rescan" => {
            let roots = ctx.model.library.roots.clone();
            if roots.is_empty() {
                let message = tr(lang, "还没有曲库目录", "no library root yet").to_string();
                info(ctx, message);
                return true;
            }
            let command = RpcCommand::SetLibraryRoots { paths: roots };
            if send(ctx, command).is_some() {
                let message = tr(lang, "已重新扫描", "rescan started").to_string();
                info(ctx, message);
            }
        }
        "refresh_covers" => {
            ctx.cover.invalidate();
            ctx.model.mark_dirty();
            let message = tr(lang, "封面缓存已清空", "cover cache cleared").to_string();
            info(ctx, message);
        }
        "terminal_guide" => {
            let now = ctx.now;
            ctx.model.open_overlay(Overlay::Guide, now);
        }
        "focus_cycle" => {
            let has_queue = ctx.model.queue_visible();
            ctx.model.focus = ctx.model.focus.next(has_queue);
            ctx.model.anim.focus = Some(ctx.now);
            ctx.model.mark_dirty();
        }
        "focus_prev" => {
            let has_queue = ctx.model.queue_visible();
            ctx.model.focus = ctx.model.focus.prev(has_queue);
            ctx.model.anim.focus = Some(ctx.now);
            ctx.model.mark_dirty();
        }
        "stage_cycle" => {
            // t collapses/restores the right-hand stage pane.
            ctx.model.toggle_stage();
        }
        "command_palette" => {
            let now = ctx.now;
            ctx.model.open_overlay(
                Overlay::Palette {
                    query: String::new(),
                    sel: 0,
                    category: 0,
                    scroll: 0,
                },
                now,
            );
        }
        "open_dir" => {
            // yazi-style folder tree; Ctrl+L inside the picker keeps the old
            // "type / paste a path" fallback available.
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let start = file_picker::initial_dir(
                PickerMode::Folder,
                Path::new(""),
                &ctx.model.library.roots,
                ctx.model.file_picker_last_dir.as_deref(),
                home.as_deref(),
            );
            let quick = file_picker::quick_locations(
                lang,
                PickerMode::Folder,
                Path::new(""),
                &ctx.model.library.roots,
                home.as_deref(),
            );
            let state = FilePicker::new(PickerMode::Folder, &start, lang)
                .with_places(home, quick);
            let now = ctx.now;
            ctx.model.open_overlay(Overlay::FilePicker(state), now);
        }
        _ => return false,
    }
    true
}

/// Directory / history suggestions for the `open_dir` modal.
///
/// The last whitespace-separated token is completed: existing library roots
/// that match the prefix come first (history), followed by subdirectories of
/// the typed parent directory (hidden entries skipped).
pub fn open_dir_candidates(input: &str, roots: &[String]) -> Vec<String> {
    const LIMIT: usize = 64;
    let mut out: Vec<String> = Vec::new();
    let mut push = |value: String| {
        if !value.is_empty() && out.len() < LIMIT && !out.iter().any(|item| item == &value) {
            out.push(value);
        }
    };
    let trimmed = input.trim_end();
    let token_start = trimmed
        .rfind(char::is_whitespace)
        .map(|index| index + 1)
        .unwrap_or(0);
    let prefix_extra = &trimmed[..token_start];
    let token = &trimmed[token_start..];

    let token_lower = token.to_lowercase();
    for root in roots {
        if token.is_empty() || root.to_lowercase().starts_with(&token_lower) {
            push(format!("{prefix_extra}{root}"));
        }
    }

    let (dir_part, name_prefix) = match token.rfind('/') {
        Some(index) => (token[..=index].to_string(), token[index + 1..].to_string()),
        None => (String::new(), token.to_string()),
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let search_dir = if dir_part.is_empty() {
        home.clone().unwrap_or_else(|| PathBuf::from("."))
    } else {
        expand_home_path(&dir_part, home.as_deref())
    };
    let name_lower = name_prefix.to_lowercase();
    if let Ok(entries) = std::fs::read_dir(&search_dir) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.'))
            .filter(|name| name_lower.is_empty() || name.to_lowercase().starts_with(&name_lower))
            .collect();
        names.sort();
        for name in names {
            push(format!("{prefix_extra}{dir_part}{name}/"));
        }
    }
    out
}

/// Replace the last token of the `open_dir` input with a candidate. Directories
/// keep their trailing `/`; complete roots get a trailing space so another
/// folder can be appended.
pub fn fill_open_dir_candidate(input: &str, candidate: &str) -> String {
    let trimmed = input.trim_end();
    let token_start = trimmed
        .rfind(char::is_whitespace)
        .map(|index| index + 1)
        .unwrap_or(0);
    let mut out = String::from(&trimmed[..token_start]);
    out.push_str(candidate);
    if !candidate.ends_with('/') {
        out.push(' ');
    }
    out
}

/// Queue entry play (queue view Enter).
pub fn queue_play_selected(ctx: &mut Ctx) {
    let index = ctx.model.queue_sel;
    let command = RpcCommand::Queue {
        action: QueueAction::Play { index },
    };
    send(ctx, command);
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as i64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Default playlist name: `mix-YYYYMMDD-HHMM` (design §4.13).
pub fn default_playlist_name() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "mix-{year:04}{month:02}{day:02}-{:02}{:02}",
        rest / 3600,
        (rest % 3600) / 60
    )
}
