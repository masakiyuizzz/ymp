//! Action dispatch: playback, queue and data actions mapped onto daemon RPCs.
//! Layer / panel actions are handled by the controller (`app::Ui::run_action`).

use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::core::{PlaybackOrder, Preset, Repeat};
use crate::daemon::{
    ClientError, MuteSpec, NoticeKind, PlaylistAction, QueueAction, QueueSnapshot, RpcCommand,
    RpcResult, SessionClient, SeekSpec, VolumeSpec,
};
use crate::theme::expand_home_path;

use super::model::Model;
use super::overlay::Overlay;
use super::strings::tr;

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

pub struct Ctx<'a> {
    pub model: &'a mut Model,
    pub client: &'a mut dyn RpcClient,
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

fn preset_parts(preset: Preset) -> (PlaybackOrder, Repeat) {
    match preset {
        Preset::Seq => (PlaybackOrder::Seq, Repeat::Off),
        Preset::Rev => (PlaybackOrder::Rev, Repeat::Off),
        Preset::Shuffle => (PlaybackOrder::Shuffle, Repeat::Off),
        Preset::One => (PlaybackOrder::Seq, Repeat::One),
        Preset::All => (PlaybackOrder::Seq, Repeat::All),
    }
}

/// Apply the target preset to the cached status before the RPC round-trip so
/// rapid mode clicks still cycle 1→2→3→4→5 before the daemon status arrives.
fn apply_mode_optimistic(model: &mut Model, preset: Preset) {
    let (order, repeat) = preset_parts(preset);
    if let Some(status) = model.status.as_mut() {
        status.order = order;
        status.repeat = repeat;
    }
    model.queue.order = order;
    model.queue.repeat = repeat;
}

fn current_preset(model: &Model) -> Preset {
    let (order, repeat) = match model.status.as_ref() {
        Some(status) => (status.order, status.repeat),
        None => (model.queue.order, model.queue.repeat),
    };
    match (order, repeat) {
        (PlaybackOrder::Shuffle, _) => Preset::Shuffle,
        (_, Repeat::One) => Preset::One,
        (PlaybackOrder::Rev, Repeat::Off) => Preset::Rev,
        (_, Repeat::All) => Preset::All,
        _ => Preset::Seq,
    }
}

fn seek_relative(ctx: &mut Ctx, seconds: i64) {
    let command = RpcCommand::Seek { target: SeekSpec::relative(seconds.saturating_mul(1000)) };
    send(ctx, command);
}

pub fn seek_absolute(ctx: &mut Ctx, ms: u64) {
    let command = RpcCommand::Seek { target: SeekSpec::absolute(ms) };
    send(ctx, command);
}

/// True when the queue sheet is open.
pub fn queue_context(model: &Model) -> bool {
    model.overlays.items().iter().any(|item| matches!(item, Overlay::Queue))
}

/// `play_selected`: the visible list becomes the queue and playback starts at
/// the selected entry.
pub fn play_selected(ctx: &mut Ctx) {
    let paths = ctx.model.visible_track_paths();
    if paths.is_empty() {
        let message = tr(ctx.model.lang, "没有可播放的曲目", "nothing to play").to_string();
        info(ctx, message);
        return;
    }
    let wanted = ctx.model.selected_track_path().unwrap_or_else(|| paths[0].clone());
    let command = RpcCommand::Play { paths, autoplay: false };
    if send(ctx, command).is_none() {
        return;
    }
    match ctx.client.queue_snapshot() {
        Ok(queue) => {
            let index = queue.items.iter().position(|entry| entry.track.path == wanted).unwrap_or(0);
            ctx.model.apply_queue(queue);
            let jump = RpcCommand::Queue { action: QueueAction::Play { index } };
            send(ctx, jump);
        }
        Err(error) => report(ctx, error.message()),
    }
}

pub fn playlist_show(ctx: &mut Ctx, name: String) -> Option<crate::daemon::PlaylistDetail> {
    let command = RpcCommand::Playlist { action: PlaylistAction::Show { name } };
    match ctx.client.request(command) {
        Ok(RpcResult::PlaylistShow(detail)) => Some(detail),
        _ => None,
    }
}

/// Refresh the detail preview of the playlists sheet for its selection.
pub fn playlist_refresh_detail(ctx: &mut Ctx) {
    let name = match ctx.model.overlays.top() {
        Some(Overlay::PlaylistOpen { playlists, sel, .. }) => playlists.get(*sel).map(|item| item.name.clone()),
        _ => None,
    };
    let Some(name) = name else {
        return;
    };
    let detail = playlist_show(ctx, name);
    if let Some(Overlay::PlaylistOpen { detail: slot, detail_scroll, .. }) = ctx.model.overlays.top_mut() {
        *slot = detail;
        *detail_scroll = 0;
    }
    ctx.model.mark_dirty();
}

pub fn playlist_play_selected(ctx: &mut Ctx) {
    let name = match ctx.model.overlays.top() {
        Some(Overlay::PlaylistOpen { playlists, sel, .. }) => playlists.get(*sel).map(|item| item.name.clone()),
        _ => None,
    };
    let Some(name) = name else {
        return;
    };
    let command = RpcCommand::Playlist { action: PlaylistAction::Play { name } };
    if send(ctx, command).is_some() {
        let now = ctx.now;
        ctx.model.close_overlay(now);
    }
}

pub fn playlist_save_submit(ctx: &mut Ctx, name: String, from_library: bool, force: bool) {
    if !valid_playlist_name(&name) {
        let message = tr(ctx.model.lang, "允许字符：A-Z a-z 0-9 . _ -", "allowed characters: A-Z a-z 0-9 . _ -").to_string();
        if let Some(Overlay::PlaylistSave { error, .. }) = ctx.model.overlays.top_mut() {
            *error = Some(message);
        }
        ctx.model.mark_dirty();
        return;
    }
    let command = RpcCommand::Playlist {
        action: PlaylistAction::Save { name, force, from_library },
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
            if let Some(Overlay::PlaylistSave { error: slot, exists, .. }) = ctx.model.overlays.top_mut() {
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
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn set_library_roots(ctx: &mut Ctx, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    let command = RpcCommand::SetLibraryRoots { paths };
    if send(ctx, command).is_some() {
        let now = ctx.now;
        ctx.model.overlays.pop();
        ctx.model.anim.overlay_out = Some(now);
        ctx.model.mark_dirty();
    }
}

/// Dispatch one data/playback action. Returns false only for unknown names;
/// UI-layer actions are accepted silently (the controller handles them).
pub fn dispatch(ctx: &mut Ctx, action: &str) -> bool {
    let lang = ctx.model.lang;
    match action {
        "detach" => {
            let now = ctx.now;
            ctx.model.anim.detach_flash = Some(now);
            ctx.model.exit = Some(super::model::Exit::Detach);
        }
        "quit" => {
            let _ = ctx.client.request(RpcCommand::Quit { all: false });
            ctx.model.exit = Some(super::model::Exit::Quit);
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
        "play_selected" => play_selected(ctx),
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
            send(ctx, RpcCommand::Volume { value: VolumeSpec::adjust(-step) });
        }
        "volume_up" => {
            let step = ctx.model.cfg.playback.volume_step as i16;
            send(ctx, RpcCommand::Volume { value: VolumeSpec::adjust(step) });
        }
        "mute" => {
            send(ctx, RpcCommand::Mute { state: MuteSpec::Toggle });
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
                        let h = ctx.model.queue_height;
                        ctx.model.sync_queue_offset(h);
                    }
                    "end" => {
                        ctx.model.queue_sel = len.saturating_sub(1);
                        let h = ctx.model.queue_height;
                        ctx.model.sync_queue_offset(h);
                    }
                    "page_down" => ctx.model.move_queue_sel(height),
                    "page_up" => ctx.model.move_queue_sel(-height),
                    _ => ctx.model.move_queue_sel(delta),
                }
                ctx.model.mark_dirty();
            } else {
                // Home / cover wall / list selection.
                match action {
                    "home" => ctx.model.home_first(),
                    "end" => ctx.model.home_last(),
                    "move_down" => ctx.model.move_home_sel(1),
                    "move_up" => ctx.model.move_home_sel(-1),
                    _ => {}
                }
                let sel = ctx.model.home_sel();
                let h = ctx.model.list_height.max(1) as usize;
                if sel < ctx.model.offset {
                    ctx.model.offset = sel;
                }
                if sel >= ctx.model.offset + h {
                    ctx.model.offset = sel + 1 - h;
                }
                ctx.model.mark_dirty();
            }
        }
        "mode_seq" => {
            apply_mode_optimistic(ctx.model, Preset::Seq);
            send(ctx, RpcCommand::Mode { preset: Preset::Seq });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_rev" => {
            apply_mode_optimistic(ctx.model, Preset::Rev);
            send(ctx, RpcCommand::Mode { preset: Preset::Rev });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_shuffle" => {
            apply_mode_optimistic(ctx.model, Preset::Shuffle);
            send(ctx, RpcCommand::Mode { preset: Preset::Shuffle });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_one" => {
            apply_mode_optimistic(ctx.model, Preset::One);
            send(ctx, RpcCommand::Mode { preset: Preset::One });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "mode_all" => {
            apply_mode_optimistic(ctx.model, Preset::All);
            send(ctx, RpcCommand::Mode { preset: Preset::All });
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "cycle_mode" => {
            let next = current_preset(ctx.model).next();
            apply_mode_optimistic(ctx.model, next);
            let command = RpcCommand::Mode { preset: next };
            if send(ctx, command).is_some() {
                let (order, repeat) = preset_parts(next);
                let label = super::strings::mode_label(lang, order, repeat);
                info(ctx, format!("{}：{label}", tr(lang, "模式", "Mode")));
            }
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "cycle_repeat" => {
            let next = ctx.model.status.as_ref().map(|status| status.repeat.next()).unwrap_or(Repeat::All);
            let command = RpcCommand::Repeat { repeat: next };
            if send(ctx, command).is_some() {
                info(ctx, format!("repeat: {}", next.as_str()));
            }
            ctx.model.anim.mode_flash = Some(ctx.now);
        }
        "view_all" => ctx.model.set_view(crate::core::view::BrowseView::All),
        "view_albums" => ctx.model.set_view(crate::core::view::BrowseView::Albums),
        "view_artists" => ctx.model.set_view(crate::core::view::BrowseView::Artists),
        "view_folders" => ctx.model.set_view(crate::core::view::BrowseView::Folders),
        "cycle_sort" => {
            ctx.model.cycle_sort();
            let message = tr(lang, "排序已切换（仅本次界面）", "sort changed (this UI only)").to_string();
            info(ctx, message);
        }
        "play_next" => {
            let paths = ctx.model.selected_paths();
            if !paths.is_empty() {
                let command = RpcCommand::Queue { action: QueueAction::Next { paths } };
                if send(ctx, command).is_some() {
                    info(ctx, tr(lang, "已设为下一首", "Queued next").to_string());
                }
            }
        }
        "add_to_queue" => {
            let paths = ctx.model.selected_paths();
            if !paths.is_empty() {
                let command = RpcCommand::Queue { action: QueueAction::Add { paths } };
                if send(ctx, command).is_some() {
                    info(ctx, tr(lang, "已加入队尾", "Added to queue").to_string());
                }
            }
        }
        "remove_from_queue" => {
            if !queue_context(ctx.model) {
                info(ctx, tr(lang, "请先打开队列（v）", "Open the queue first (v)").to_string());
                return true;
            }
            let index = ctx.model.queue_sel;
            let command = RpcCommand::Queue { action: QueueAction::Remove { index } };
            send(ctx, command);
        }
        "queue_move_up" | "queue_move_down" => {
            let delta = if action == "queue_move_up" { -1 } else { 1 };
            let from = ctx.model.queue_sel;
            let len = ctx.model.queue.items.len();
            if len < 2 {
                return true;
            }
            let to = ((from as i32) + delta).clamp(0, len as i32 - 1) as usize;
            if to != from {
                send(ctx, RpcCommand::Queue { action: QueueAction::Move { from, to } });
                ctx.model.queue_sel = to;
                let h = ctx.model.queue_height;
                ctx.model.sync_queue_offset(h);
            }
        }
        "goto_now" => {
            ctx.model.select_current_track();
            ctx.model.mark_dirty();
        }
        // UI-layer actions handled by the controller: accept quietly.
        "back" | "help" | "cycle_view" | "search" | "queue_view" | "stage" | "source_switch"
        | "menu" | "downloads" | "lyrics_options" | "spectrum_style_next" | "toggle_spectrum"
        | "toggle_lyrics" | "toggle_cover" | "toggle_follow" | "stage_cycle" | "playlist_open"
        | "playlist_save" | "command_palette" | "open_dir" | "terminal_guide" | "clear_queue"
        | "rescan" | "refresh_covers" | "focus_cycle" | "focus_prev" | "search_scope_next" => {}
        _ => return false,
    }
    true
}

/// Directory / history suggestions for the `open_dir` modal.
pub fn open_dir_candidates(input: &str, roots: &[String]) -> Vec<String> {
    const LIMIT: usize = 64;
    let mut out: Vec<String> = Vec::new();
    let mut push = |value: String| {
        if !value.is_empty() && out.len() < LIMIT && !out.iter().any(|item| item == &value) {
            out.push(value);
        }
    };
    let trimmed = input.trim_end();
    let token_start = trimmed.rfind(char::is_whitespace).map(|index| index + 1).unwrap_or(0);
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

pub fn fill_open_dir_candidate(input: &str, candidate: &str) -> String {
    let trimmed = input.trim_end();
    let token_start = trimmed.rfind(char::is_whitespace).map(|index| index + 1).unwrap_or(0);
    let mut out = String::from(&trimmed[..token_start]);
    out.push_str(candidate);
    if !candidate.ends_with('/') {
        out.push(' ');
    }
    out
}

/// Queue entry play (queue sheet Enter / double click).
pub fn queue_play_selected(ctx: &mut Ctx) {
    let index = ctx.model.queue_sel;
    let command = RpcCommand::Queue { action: QueueAction::Play { index } };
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

/// Default playlist name: `mix-YYYYMMDD-HHMM`.
pub fn default_playlist_name() -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("mix-{year:04}{month:02}{day:02}-{:02}{:02}", rest / 3600, (rest % 3600) / 60)
}
