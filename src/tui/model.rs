//! UI state for the new TUI (design §2, §4).
//!
//! The model is pure data plus pure transitions: it never touches the
//! terminal, the socket or the file system (lyrics loading is the one
//! exception, and it is delegated to `core::lyrics`). Everything the renderer
//! needs is here, so every state can be built in a test.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::{Config, LibrarySort};
use crate::core::view::{artist_albums, build_view, filter_track_indices, BrowseView, Group};
use crate::core::{CoverRef, LibrarySnapshot, Track};
use crate::daemon::{
    LibraryTrack, LibraryView, NoticeKind, PlaybackState, PlaylistInfo, QueueSnapshot,
    ShutdownReason, StatusSnapshot, TrackInfo,
};
use crate::graphics::CoverId;
use crate::i18n::Lang;
use crate::theme::{BackgroundSpec, ThemeSource};

use super::anim::Anim;
use super::input::KeyMap;
use super::online::OnlineState;
use super::overlay::{Overlay, OverlayKind, OverlayStack};
use super::settings::SettingsState;
use super::strings::tr_owned;
use super::spectrum::Spectrum;
use super::style::{Glyphs, Palette};

/// Music source shown in the top bar capsule (design §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Local,
    Online,
}

impl Source {
    pub fn other(self) -> Source {
        match self {
            Source::Local => Source::Online,
            Source::Online => Source::Local,
        }
    }
}

/// Stage lyric display state (design §10): `y` cycles these four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricMode {
    /// Word-by-word (YRC) + translation.
    Both,
    /// Word-by-word only.
    Word,
    /// Whole-line sweep, no translation.
    Line,
    /// Hidden.
    Off,
}

impl LyricMode {
    pub fn next(self) -> Self {
        match self {
            Self::Both => Self::Word,
            Self::Word => Self::Line,
            Self::Line => Self::Off,
            Self::Off => Self::Both,
        }
    }

    pub fn translation(self) -> bool {
        matches!(self, Self::Both)
    }

    pub fn words(self) -> bool {
        matches!(self, Self::Both | Self::Word)
    }

    pub fn label(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Both, Lang::Cn) => "逐字 + 翻译",
            (Self::Both, Lang::En) => "words + translation",
            (Self::Word, Lang::Cn) => "逐字",
            (Self::Word, Lang::En) => "words",
            (Self::Line, Lang::Cn) => "整行",
            (Self::Line, Lang::En) => "whole line",
            (Self::Off, Lang::Cn) => "关闭",
            (Self::Off, Lang::En) => "off",
        }
    }
}

/// Connection state shown in the header (design §2.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    Reconnecting { attempts: u32 },
    Lost,
    Ended { reason: Option<ShutdownReason> },
}

/// How the UI leaves (design §2.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// `q` / `ctrl+c`: the daemon keeps playing.
    Detach,
    /// `ctrl+q`: stop and end the session.
    Quit,
    /// The install guide was dismissed with `q` (exit code 4).
    GuideQuit,
    /// Runtime failure (exit code 1).
    Failed,
}

/// One visible list row (design §4.4 / §4.5).
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    /// Index into `Model::snapshot.tracks`.
    Track(usize),
    Group(Group),
}

#[derive(Debug, Clone, PartialEq)]
pub enum DrillKind {
    Tracks(Vec<usize>),
    Groups(Vec<Group>),
}

/// Breadcrumb state after entering a group (design §4.3).
#[derive(Debug, Clone, PartialEq)]
pub struct Drill {
    pub title: String,
    pub subtitle: String,
    pub kind: DrillKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub kind: NoticeKind,
    pub message: String,
    pub born: Instant,
    pub until: Instant,
}

/// Persistent error banner in the first list row (design §4.16).
#[derive(Debug, Clone, PartialEq)]
pub struct Banner {
    pub message: String,
    pub born: Instant,
}

pub struct ModelInit {
    pub cfg: Config,
    pub lang: Lang,
    pub session: String,
    pub palette: Palette,
    pub glyphs: Glyphs,
    pub keymap: KeyMap,
    pub theme_name: String,
    pub theme_source: ThemeSource,
    pub theme_warnings: Vec<String>,
    pub animations: bool,
    pub spectrum_bands: usize,
    /// Theme names offered by the command palette.
    pub themes: Vec<String>,
    /// Terminal capabilities (needed by the install-guide overlay).
    pub caps: crate::term::Caps,
    /// Background image configured by the resolved theme (if any).
    pub background: Option<BackgroundSpec>,
}

/// Backdrop-only preview mode (settings › appearance › 预览背景): the whole
/// window shows nothing but the active background slot so position, scale,
/// fit and dim can be tuned without any chrome in the way.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BgPreviewState {
    pub active: bool,
    /// 0 = normal slot, 1 = stage slot.
    pub slot: usize,
    /// True while the preview is held open by a mouse press (release exits).
    pub held: bool,
    /// Transient one-line bottom hint (values, or why a key did nothing).
    pub hint: Option<String>,
    pub hint_until: Option<Instant>,
}

pub struct Model {
    pub cfg: Config,
    pub lang: Lang,
    pub session: String,
    pub palette: Palette,
    pub glyphs: Glyphs,
    pub keymap: KeyMap,
    pub theme_name: String,
    pub theme_source: ThemeSource,
    pub theme_warnings: Vec<String>,
    /// Theme names offered by the command palette.
    pub themes: Vec<String>,
    /// Playlist summaries offered by the command palette (refreshed on demand).
    pub playlists: Vec<PlaylistInfo>,
    /// Terminal capabilities (needed by the install-guide overlay).
    pub caps: crate::term::Caps,

    pub conn: ConnState,
    pub status: Option<StatusSnapshot>,
    pub queue: QueueSnapshot,
    pub library: LibraryView,
    pub snapshot: LibrarySnapshot,

    pub rows: Vec<Row>,
    pub view: BrowseView,
    /// Drill-down stack: entering a group pushes, Esc/back pops one level.
    /// `drill.last()` is the current (deepest) level.
    pub drill: Vec<Drill>,
    pub query: String,
    pub searching: bool,
    pub filter_active: bool,
    pub sel: usize,
    pub offset: usize,
    pub list_height: u16,
    pub follow: bool,
    pub sort: Option<LibrarySort>,

    pub show_cover: bool,
    pub show_spectrum: bool,
    pub show_lyrics: bool,

    pub settings: SettingsState,
    /// Last folder confirmed in a file picker (fallback starting folder).
    pub file_picker_last_dir: Option<PathBuf>,

    pub queue_sel: usize,
    pub queue_offset: usize,
    pub queue_height: u16,

    pub lyrics: crate::core::lyrics::Lyrics,
    pub lyrics_path: Option<String>,

    pub spectrum: Spectrum,
    /// Cloud II view state (top bar source, home tab, stage lyrics).
    pub source: Source,
    pub home_playlists: bool,
    pub home_playlist_sel: usize,
    pub lyric_mode: LyricMode,
    pub lyric_follow: bool,
    pub stage_auto_scroll: usize,
    pub stage_cover: bool,
    pub visual_phase: f32,
    pub pulse_at: Option<Instant>,
    /// Online provider UI state (auth, catalog pages, downloads, outbox).
    pub online: OnlineState,
    pub toasts: Vec<Toast>,
    pub banner: Option<Banner>,
    /// Background image from the active theme (raw spec, resolved at render).
    pub background: Option<BackgroundSpec>,
    /// True while the Kitty background image is actually shown this frame
    /// (the renderer then leaves base cells at the terminal default bg).
    pub background_image_active: bool,
    /// True when the launch resolved the Kitty image backend (background
    /// images can show). Non-Kitty / Blocks terminals get a one-shot hint.
    pub bg_supported: bool,
    pub bg_skip_notified_normal: bool,
    pub bg_skip_notified_stage: bool,
    /// Backdrop-only preview mode (whole window = active background slot).
    pub bg_preview: BgPreviewState,
    /// True while the progress bar is being dragged (preview only, commit on
    /// mouse release).
    pub dragging_progress: bool,
    /// True while the transport volume readout is being dragged (preview only,
    /// commit on mouse release).
    pub dragging_volume: bool,
    /// Previewed volume (0..=100, snapped to 5% steps) while dragging.
    pub drag_volume: Option<u8>,
    /// Volume slider widget rect shared by the transport bar and the stage
    /// page (the rect the pointer started dragging on; see
    /// `footer::draw_volume_widget`). Cleared on release.
    pub volume_drag_rect: Option<ratatui::layout::Rect>,
    /// Settings slider being dragged: (section, row); commit on mouse release.
    pub dragging_slider: Option<(usize, usize)>,
    /// True once the dragged settings slider value actually changed.
    pub drag_slider_changed: bool,
    pub overlays: OverlayStack,
    pub anim: Anim,
    pub new_tags: HashMap<String, Instant>,
    pub dirty: bool,
    pub exit: Option<Exit>,
    pub pending_library_refresh: bool,
    pub guide_marker: Option<String>,
    pub drag_seek: Option<u64>,
    pub last_click: Option<(Instant, u16, u16)>,
    pub status_seen_at: Option<Instant>,
}

impl Model {
    pub fn new(init: ModelInit) -> Model {
        let ModelInit {
            cfg,
            lang,
            session,
            palette,
            glyphs,
            keymap,
            theme_name,
            theme_source,
            theme_warnings,
            animations,
            spectrum_bands,
            themes,
            caps,
            background,
        } = init;
        let spectrum = Spectrum::new(spectrum_bands, cfg.graphics.spectrum_smoothing);
        let bg_supported = caps.kitty;
        let show_cover = cfg.graphics.cover;
        let show_spectrum = cfg.graphics.spectrum;
        let show_lyrics = cfg.lyrics.enabled;
        let cfg_follow = cfg.ui.lyrics_follow;
        Model {
            cfg,
            lang,
            session,
            palette,
            glyphs,
            keymap,
            theme_name,
            theme_source,
            theme_warnings,
            themes,
            caps,
            background,
            playlists: Vec::new(),
            conn: ConnState::Connecting,
            status: None,
            queue: QueueSnapshot {
                session: String::new(),
                queue_len: 0,
                queue_pos: None,
                order: crate::core::PlaybackOrder::Seq,
                repeat: crate::core::Repeat::Off,
                shuffle: false,
                items: Vec::new(),
            },
            library: LibraryView {
                session: String::new(),
                roots: Vec::new(),
                tracks: Vec::new(),
                scanning: false,
                errors: 0,
            },
            snapshot: LibrarySnapshot::default(),
            rows: Vec::new(),
            view: BrowseView::All,
            drill: Vec::new(),
            query: String::new(),
            searching: false,
            filter_active: false,
            sel: 0,
            offset: 0,
            list_height: 0,
            follow: true,
            sort: None,
            show_cover,
            show_spectrum,
            show_lyrics,
            settings: SettingsState::default(),
            file_picker_last_dir: None,
            queue_sel: 0,
            queue_offset: 0,
            queue_height: 0,
            lyrics: crate::core::lyrics::Lyrics::empty(0),
            lyrics_path: None,
            spectrum,
            source: Source::Local,
            home_playlists: false,
            home_playlist_sel: 0,
            lyric_mode: LyricMode::Both,
            lyric_follow: cfg_follow,
            stage_auto_scroll: 0,
            stage_cover: show_cover,
            visual_phase: 0.0,
            pulse_at: None,
            online: OnlineState::default(),
            toasts: Vec::new(),
            banner: None,
            background_image_active: false,
            bg_supported,
            bg_skip_notified_normal: false,
            bg_skip_notified_stage: false,
            bg_preview: BgPreviewState::default(),
            dragging_progress: false,
            dragging_volume: false,
            drag_volume: None,
            volume_drag_rect: None,
            dragging_slider: None,
            drag_slider_changed: false,
            overlays: OverlayStack::new(),
            anim: Anim::new(animations),
            new_tags: HashMap::new(),
            dirty: true,
            exit: None,
            pending_library_refresh: false,
            guide_marker: None,
            drag_seek: None,
            last_click: None,
            status_seen_at: None,
        }
    }

    // ---- data ------------------------------------------------------------

    pub fn set_library(&mut self, view: LibraryView, now: Instant) {
        let previous: HashSet<String> = self
            .library
            .tracks
            .iter()
            .map(|track| track.path.clone())
            .collect();
        let selected_path = self.selected_track_path();
        let selected_group = self.selected_group_key();
        if !previous.is_empty() {
            for track in &view.tracks {
                if !previous.contains(&track.path) {
                    self.new_tags
                        .insert(track.path.clone(), now + Duration::from_secs(3));
                }
            }
        }
        // Drilled levels store track indices into the snapshot; if a rescan
        // reordered or replaced the tracks those indices would point at the
        // wrong songs, so leave the drill stack instead of showing stale data.
        let structure_changed: Vec<String> = view.tracks.iter().map(|t| t.path.clone()).collect();
        let previous_order: Vec<String> = self.library.tracks.iter().map(|t| t.path.clone()).collect();
        if structure_changed != previous_order && !self.drill.is_empty() {
            self.drill.clear();
            self.sel = 0;
            self.offset = 0;
        }
        self.library = view;
        self.snapshot = snapshot_from_library(&self.library);
        self.rebuild_rows();
        if let Some(path) = selected_path {
            if let Some(index) = self.rows.iter().position(|row| match row {
                Row::Track(i) => self
                    .snapshot
                    .tracks
                    .get(*i)
                    .map(|t| t.path.to_string_lossy() == path)
                    .unwrap_or(false),
                Row::Group(_) => false,
            }) {
                self.sel = index;
            }
        } else if let Some(key) = selected_group {
            if let Some(index) = self.rows.iter().position(|row| match row {
                Row::Group(group) => group.key == key,
                Row::Track(_) => false,
            }) {
                self.sel = index;
            }
        }
        self.clamp_sel();
        self.dirty = true;
    }

    pub fn rebuild_rows(&mut self) {
        let query = self.query.trim().to_string();
        let filter: Option<HashSet<usize>> = if query.is_empty() {
            None
        } else {
            Some(
                filter_track_indices(&self.snapshot, &query)
                    .into_iter()
                    .collect(),
            )
        };
        let keep = |index: usize| match &filter {
            None => true,
            Some(set) => set.contains(&index),
        };

        let mut rows: Vec<Row> = Vec::new();
        match self.drill.last().cloned() {
            Some(drill) => match drill.kind {
                DrillKind::Tracks(indices) => {
                    for index in indices {
                        if keep(index) {
                            rows.push(Row::Track(index));
                        }
                    }
                }
                DrillKind::Groups(groups) => {
                    for group in groups {
                        if group.track_indices.iter().copied().any(&keep) {
                            rows.push(Row::Group(group));
                        }
                    }
                }
            },
            None => match self.view {
                BrowseView::Settings => {}
                BrowseView::All => {
                    for index in 0..self.snapshot.tracks.len() {
                        if keep(index) {
                            rows.push(Row::Track(index));
                        }
                    }
                    if let Some(sort) = self.sort {
                        let tracks = &self.snapshot.tracks;
                        rows.sort_by(|a, b| {
                            let (Row::Track(a), Row::Track(b)) = (a, b) else {
                                return std::cmp::Ordering::Equal;
                            };
                            let (ta, tb) = (&tracks[*a], &tracks[*b]);
                            match sort {
                                LibrarySort::Title => ta
                                    .display_title()
                                    .to_lowercase()
                                    .cmp(&tb.display_title().to_lowercase()),
                                LibrarySort::Artist => ta
                                    .artist
                                    .to_lowercase()
                                    .cmp(&tb.artist.to_lowercase()),
                                LibrarySort::Album => ta
                                    .album
                                    .to_lowercase()
                                    .cmp(&tb.album.to_lowercase()),
                                LibrarySort::Year => ta.year.cmp(&tb.year),
                                LibrarySort::Path => ta.path.cmp(&tb.path),
                                LibrarySort::Track => ta.track_no.cmp(&tb.track_no),
                            }
                        });
                    }
                }
                view => {
                    for group in build_view(&self.snapshot, view) {
                        if group.track_indices.iter().copied().any(&keep) {
                            rows.push(Row::Group(group));
                        }
                    }
                }
            },
        }
        self.rows = rows;
        self.clamp_sel();
        self.dirty = true;
    }

    pub fn apply_status(&mut self, status: StatusSnapshot, now: Instant) {
        let track_changed = self
            .status
            .as_ref()
            .and_then(|s| s.track.as_ref().map(|t| t.path.clone()))
            != status.track.as_ref().map(|t| t.path.clone());
        self.status = Some(status);
        self.status_seen_at = Some(now);
        // Once a drag is released the optimistic preview stays until the next
        // status frame confirms the seek, then status wins again.
        if !self.dragging_progress {
            self.drag_seek = None;
        }
        if track_changed {
            self.reload_lyrics();
            self.online_on_track_changed(now);
            if self.follow {
                self.select_current_track();
            }
        }
        self.dirty = true;
    }

    pub fn apply_queue(&mut self, queue: QueueSnapshot) {
        let current = queue
            .items
            .iter()
            .position(|entry| entry.current)
            .unwrap_or(self.queue_sel);
        self.queue = queue;
        self.queue_sel = current.min(self.queue.items.len().saturating_sub(1));
        self.sync_queue_offset(self.queue_height);
        self.dirty = true;
    }

    pub fn reload_lyrics(&mut self) {
        let path = self
            .status
            .as_ref()
            .and_then(|status| status.track.as_ref().map(|track| track.path.clone()));
        self.lyrics_path = path.clone();
        self.lyrics = match self.current_track() {
            Some(track) => crate::core::lyrics::load_lyrics_for_track(&track, &self.cfg.lyrics),
            None => crate::core::lyrics::Lyrics::empty(self.cfg.lyrics.offset_ms),
        };
    }

    // ---- selection -------------------------------------------------------

    pub fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.sel)
    }

    pub fn selected_track_index(&self) -> Option<usize> {
        match self.selected_row()? {
            Row::Track(index) => Some(*index),
            Row::Group(_) => None,
        }
    }

    pub fn selected_track_path(&self) -> Option<String> {
        let index = self.selected_track_index()?;
        self.snapshot
            .tracks
            .get(index)
            .map(|track| track.path.to_string_lossy().into_owned())
    }

    pub fn selected_group_key(&self) -> Option<String> {
        match self.selected_row()? {
            Row::Group(group) => Some(group.key.clone()),
            Row::Track(_) => None,
        }
    }

    pub fn clamp_sel(&mut self) {
        if self.rows.is_empty() {
            self.sel = 0;
            self.offset = 0;
            return;
        }
        if self.sel >= self.rows.len() {
            self.sel = self.rows.len() - 1;
        }
        self.sync_offset(self.list_height);
    }

    pub fn set_sel(&mut self, index: usize) {
        if self.rows.is_empty() {
            self.sel = 0;
            return;
        }
        self.sel = index.min(self.rows.len() - 1);
        self.sync_offset(self.list_height);
        self.dirty = true;
    }

    pub fn move_sel(&mut self, delta: i32) {
        if self.rows.is_empty() {
            return;
        }
        let max = self.rows.len() as i64 - 1;
        let next = (self.sel as i64 + delta as i64).clamp(0, max);
        self.set_sel(next as usize);
    }

    pub fn page(&mut self, direction: i32) {
        let page = self.list_height.max(1) as i32;
        self.move_sel(direction * page);
    }

    pub fn home(&mut self) {
        self.set_sel(0);
    }

    pub fn end(&mut self) {
        if !self.rows.is_empty() {
            self.set_sel(self.rows.len() - 1);
        }
    }

    pub fn sync_offset(&mut self, height: u16) {
        self.list_height = height;
        let height = height.max(1) as usize;
        if self.rows.is_empty() {
            self.offset = 0;
            return;
        }
        if self.sel < self.offset {
            self.offset = self.sel;
        }
        if self.sel >= self.offset + height {
            self.offset = self.sel + 1 - height;
        }
        let max_offset = self.rows.len().saturating_sub(height);
        if self.offset > max_offset {
            self.offset = max_offset;
        }
    }

    pub fn sync_queue_offset(&mut self, height: u16) {
        self.queue_height = height;
        let height = height.max(1) as usize;
        let len = self.queue.items.len();
        if len == 0 {
            self.queue_offset = 0;
            return;
        }
        if self.queue_sel < self.queue_offset {
            self.queue_offset = self.queue_sel;
        }
        if self.queue_sel >= self.queue_offset + height {
            self.queue_offset = self.queue_sel + 1 - height;
        }
        let max_offset = len.saturating_sub(height);
        if self.queue_offset > max_offset {
            self.queue_offset = max_offset;
        }
    }

    pub fn move_queue_sel(&mut self, delta: i32) {
        if self.queue.items.is_empty() {
            return;
        }
        let max = self.queue.items.len() as i64 - 1;
        let next = (self.queue_sel as i64 + delta as i64).clamp(0, max);
        self.queue_sel = next as usize;
        self.sync_queue_offset(self.queue_height);
        self.dirty = true;
    }

    pub fn select_current_track(&mut self) {
        let Some(path) = self
            .status
            .as_ref()
            .and_then(|status| status.track.as_ref().map(|track| track.path.clone()))
        else {
            return;
        };
        if let Some(index) = self.rows.iter().position(|row| match row {
            Row::Track(i) => self
                .snapshot
                .tracks
                .get(*i)
                .map(|track| track.path.to_string_lossy() == path)
                .unwrap_or(false),
            Row::Group(_) => false,
        }) {
            self.set_sel(index);
        }
    }

    // ---- search / drill-down --------------------------------------------

    pub fn start_search(&mut self) {
        self.searching = true;
        self.filter_active = true;
        self.dirty = true;
    }

    pub fn set_query(&mut self, query: String) {
        self.query = query;
        self.rebuild_rows();
    }

    pub fn clear_filter(&mut self) {
        self.searching = false;
        self.filter_active = false;
        if !self.query.is_empty() {
            self.query.clear();
            self.rebuild_rows();
        }
        self.dirty = true;
    }

    /// Enter the selected group (design §2.6). Every level is pushed onto the
    /// drill stack, so Artists -> album -> tracks shows the full path
    /// `view / artist / album` and `Esc` walks back one level at a time.
    pub fn enter_selected_group(&mut self) -> bool {
        let Some(Row::Group(group)) = self.selected_row().cloned() else {
            return false;
        };
        let at_root = self.drill.is_empty();
        let drill = match (self.view, at_root) {
            // Top-level artist group: list the albums that belong to this
            // artist only (artist_albums filters by effective artist).
            (BrowseView::Artists, true) => Drill {
                title: group.title.clone(),
                subtitle: String::new(),
                kind: DrillKind::Groups(artist_albums(&self.snapshot, &group.key)),
            },
            // Any nested group (e.g. an album inside an artist) is a plain
            // track list of that group's own tracks.
            _ => Drill {
                title: group.title.clone(),
                subtitle: group.subtitle.clone(),
                kind: DrillKind::Tracks(group.track_indices.clone()),
            },
        };
        self.drill.push(drill);
        self.sel = 0;
        self.offset = 0;
        self.rebuild_rows();
        true
    }

    pub fn leave_drill(&mut self) -> bool {
        if self.drill.pop().is_some() {
            self.sel = 0;
            self.offset = 0;
            self.rebuild_rows();
            return true;
        }
        false
    }

    #[allow(dead_code)]
    pub fn drill_top(&self) -> Option<&Drill> {
        self.drill.last()
    }

    #[allow(dead_code)]
    pub fn drill_depth(&self) -> usize {
        self.drill.len()
    }

    pub fn breadcrumb(&self) -> Vec<String> {
        let mut parts = vec![super::strings::view_name(self.lang, self.view).to_string()];
        for drill in &self.drill {
            parts.push(drill.title.clone());
        }
        parts
    }

    // ---- queue / paths ---------------------------------------------------

    /// Paths of every visible track row, in display order.
    pub fn visible_track_paths(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                Row::Track(index) => self
                    .snapshot
                    .tracks
                    .get(*index)
                    .map(|track| track.path.to_string_lossy().into_owned()),
                Row::Group(_) => None,
            })
            .collect()
    }

    /// Position of the selected track inside `visible_track_paths`.
    #[allow(dead_code)]
    pub fn selected_visible_position(&self) -> usize {
        let mut position = 0usize;
        for (index, row) in self.rows.iter().enumerate() {
            match row {
                Row::Track(_) => {
                    if index == self.sel {
                        return position;
                    }
                    position += 1;
                }
                Row::Group(_) => {}
            }
        }
        0
    }

    /// Paths the queue actions operate on (selection or whole group).
    pub fn selected_paths(&self) -> Vec<String> {
        match self.selected_row() {
            Some(Row::Track(index)) => self
                .snapshot
                .tracks
                .get(*index)
                .map(|track| vec![track.path.to_string_lossy().into_owned()])
                .unwrap_or_default(),
            Some(Row::Group(group)) => group
                .track_indices
                .iter()
                .filter_map(|index| self.snapshot.tracks.get(*index))
                .map(|track| track.path.to_string_lossy().into_owned())
                .collect(),
            None => Vec::new(),
        }
    }

    // ---- current track ---------------------------------------------------

    pub fn current_path(&self) -> Option<String> {
        self.status
            .as_ref()
            .and_then(|status| status.track.as_ref().map(|track| track.path.clone()))
    }

    pub fn current_library_track(&self) -> Option<&LibraryTrack> {
        let path = self.current_path()?;
        self.library.tracks.iter().find(|track| track.path == path)
    }

    /// Track used for lyrics / cover lookups (library entry when known).
    pub fn current_track(&self) -> Option<Track> {
        if let Some(library_track) = self.current_library_track() {
            return Some(track_from_library(library_track));
        }
        self.status
            .as_ref()
            .and_then(|status| status.track.as_ref())
            .map(track_from_info)
    }

    pub fn cover_ref(&self) -> Option<CoverRef> {
        if let Some(id) = self.online.current_remote {
            if let Some(path) = self.online.cover_paths.get(&id) {
                return Some(CoverRef::loose(path.clone()));
            }
        }
        if let Some(track) = self.current_library_track() {
            if !track.cover_ref.is_none() {
                return Some(track.cover_ref.clone());
            }
        }
        self.status
            .as_ref()
            .and_then(|status| status.track.as_ref())
            .filter(|track| super::online::remote_song_id(&track.path).is_none())
            .and_then(|_| None)
    }

    #[allow(dead_code)]
    pub fn cover_id(&self) -> Option<CoverId> {
        self.cover_ref().map(|cover| CoverId::from_cover_ref(&cover))
    }

    pub fn is_playing(&self) -> bool {
        self.status
            .as_ref()
            .map(|status| status.state == PlaybackState::Playing)
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        self.status
            .as_ref()
            .map(|status| status.state == PlaybackState::Paused)
            .unwrap_or(false)
    }

    pub fn is_buffering(&self) -> bool {
        self.status
            .as_ref()
            .map(|status| status.buffering)
            .unwrap_or(false)
    }

    pub fn position_ms(&self) -> u64 {
        if let Some(drag) = self.drag_seek {
            return drag;
        }
        self.status
            .as_ref()
            .map(|status| status.position_ms)
            .unwrap_or(0)
    }

    pub fn duration_ms(&self) -> u64 {
        self.status
            .as_ref()
            .and_then(|status| status.track.as_ref().map(|track| track.duration_ms))
            .unwrap_or(0)
    }

    // ---- toasts / banner -------------------------------------------------

    /// Whether the active slot's preset asks for a Kitty background image.
    pub fn bg_preset_active(&self, stage: bool) -> bool {
        let g = &self.cfg.graphics;
        if stage {
            !g.background_stage_image.is_empty()
                || g.background_stage != crate::config::BackgroundStage::None
        } else {
            !g.background_normal_image.is_empty()
                || g.background_normal != crate::config::BackgroundNormal::None
        }
    }

    /// One-shot per-session hint when a non-Kitty / Blocks terminal silently
    /// skips the configured background preset (M-7). Never repeats for the
    /// same slot, and does nothing when the slot is `none` or Kitty is active.
    pub fn maybe_notify_bg_skip(&mut self, stage: bool, now: Instant) -> bool {
        if self.bg_supported || !self.bg_preset_active(stage) {
            return false;
        }
        let notified = if stage {
            &mut self.bg_skip_notified_stage
        } else {
            &mut self.bg_skip_notified_normal
        };
        if *notified {
            return false;
        }
        *notified = true;
        let message = tr_owned(
            self.lang,
            "当前终端不支持背景图 · 已跳过".to_string(),
            "This terminal has no image backdrop · skipped".to_string(),
        );
        self.push_toast(NoticeKind::Info, message, now);
        true
    }

    pub fn push_toast(&mut self, kind: NoticeKind, message: impl Into<String>, now: Instant) {
        let message = message.into();
        if let Some(existing) = self.toasts.last() {
            if existing.message == message
                && now.saturating_duration_since(existing.born) < Duration::from_secs(3)
            {
                return;
            }
        }
        let ttl = Duration::from_millis(self.cfg.ui.toast_ms.max(500) as u64);
        self.toasts.clear();
        self.toasts.push(Toast {
            kind,
            message,
            born: now,
            until: now + ttl,
        });
        self.anim.toast_in = Some(now);
        self.anim.toast_out = None;
        self.dirty = true;
    }

    pub fn active_toast(&self, now: Instant) -> Option<&Toast> {
        self.toasts.last().filter(|toast| now < toast.until)
    }

    pub fn expire_toasts(&mut self, now: Instant) {
        if let Some(toast) = self.toasts.last() {
            if now >= toast.until {
                self.toasts.clear();
                self.anim.toast_out = Some(now);
                self.dirty = true;
            }
        }
    }

    pub fn set_banner(&mut self, message: impl Into<String>, now: Instant) {
        let message = message.into();
        if self
            .banner
            .as_ref()
            .map(|banner| banner.message == message)
            .unwrap_or(false)
        {
            return;
        }
        self.banner = Some(Banner {
            message,
            born: now,
        });
        self.anim.shake = Some(now);
        self.dirty = true;
    }

    pub fn clear_banner(&mut self) {
        if self.banner.take().is_some() {
            self.dirty = true;
        }
    }

    pub fn cycle_sort(&mut self) {
        let next = match self.sort {
            None => Some(LibrarySort::Title),
            Some(LibrarySort::Title) => Some(LibrarySort::Artist),
            Some(LibrarySort::Artist) => Some(LibrarySort::Album),
            Some(LibrarySort::Album) => Some(LibrarySort::Year),
            Some(LibrarySort::Year) => Some(LibrarySort::Path),
            Some(LibrarySort::Path) => Some(LibrarySort::Track),
            Some(LibrarySort::Track) => None,
        };
        self.sort = next;
        self.rebuild_rows();
    }

    pub fn set_view(&mut self, view: BrowseView) {
        if self.view != view {
            self.view = view;
            self.drill.clear();
            self.sel = 0;
            self.offset = 0;
            self.home_playlists = false;
        }
        self.rebuild_rows();
    }

    // ---- Cloud II layers -------------------------------------------------

    /// The stage is the base room when it is the topmost full-window layer
    /// (including a stage stacked over another full page such as online detail).
    pub fn stage_is_base(&self) -> bool {
        if self.overlays.first_full_page().is_none() {
            return false;
        }
        self.overlays
            .items()
            .iter()
            .rev()
            .find(|overlay| overlay.kind() == OverlayKind::FullPage)
            .map(|overlay| matches!(overlay, Overlay::Stage))
            .unwrap_or(false)
    }

    /// Transport bar visibility matrix (design §3.4): home and right sheets
    /// keep it; full-window pages and modals hand over to the playing bar.
    pub fn transport_visible(&self) -> bool {
        !self.overlays.has_full_page() && !self.overlays.has_modal()
    }

    /// 1-based layer number for headers (home is layer 1).
    pub fn layer_number(&self) -> usize {
        1 + self.overlays.len()
    }

    pub fn layer_total(&self) -> usize {
        1 + self.overlays.len()
    }

    /// Open a full page or sheet, replacing a top layer of the same shape.
    pub fn open_overlay(&mut self, overlay: Overlay, now: Instant) {
        self.overlays.push_layer(overlay);
        self.anim.overlay_in = Some(now);
        self.anim.overlay_out = None;
        self.pulse_at = Some(now);
        self.dirty = true;
    }

    /// Stack a layer on top without replacing same-shaped layers (confirms).
    pub fn push_overlay(&mut self, overlay: Overlay, now: Instant) {
        self.overlays.push(overlay);
        self.anim.overlay_in = Some(now);
        self.anim.overlay_out = None;
        self.dirty = true;
    }

    pub fn close_overlay(&mut self, now: Instant) -> bool {
        if self.overlays.pop().is_some() {
            self.anim.overlay_out = Some(now);
            self.anim.overlay_in = None;
            self.dirty = true;
            return true;
        }
        false
    }

    // ---- Cloud II home / stage state ------------------------------------

    /// True when the current playback track is a remote (online://) track.
    pub fn current_is_remote(&self) -> bool {
        self.online.current_remote.is_some()
    }

    /// Cover wall shows albums / artists / folders when browsing at the root.
    pub fn wall_mode(&self) -> bool {
        self.source == Source::Local
            && !self.home_playlists
            && self.drill.is_empty()
            && self.query.trim().is_empty()
            && !matches!(self.view, BrowseView::All | BrowseView::Settings)
    }

    /// Number of selectable home items (playlists tab vs rows).
    pub fn home_count(&self) -> usize {
        if self.source == Source::Online {
            self.online.home_row_count()
        } else if self.home_playlists {
            self.playlists.len()
        } else {
            self.rows.len()
        }
    }

    pub fn home_sel(&self) -> usize {
        if self.source == Source::Online {
            self.online.home.sel
        } else if self.home_playlists {
            self.home_playlist_sel
        } else {
            self.sel
        }
    }

    pub fn set_home_sel(&mut self, index: usize) {
        let count = self.home_count();
        let clamped = if count == 0 { 0 } else { index.min(count - 1) };
        if self.source == Source::Online {
            self.online.home.sel = clamped;
            if clamped < self.online.home.offset {
                self.online.home.offset = clamped;
            }
        } else if self.home_playlists {
            self.home_playlist_sel = clamped;
        } else {
            self.sel = clamped;
        }
        self.dirty = true;
    }

    pub fn move_home_sel(&mut self, delta: i32) {
        let count = self.home_count();
        if count == 0 {
            return;
        }
        let next = (self.home_sel() as i64 + delta as i64).clamp(0, count as i64 - 1);
        self.set_home_sel(next as usize);
    }

    pub fn home_first(&mut self) {
        self.set_home_sel(0);
    }

    pub fn home_last(&mut self) {
        let count = self.home_count();
        self.set_home_sel(count.saturating_sub(1));
    }

    /// Distinct albums in the current library (summary + cards).
    pub fn album_count(&self) -> usize {
        let mut seen: HashSet<&str> = HashSet::new();
        for track in &self.library.tracks {
            if !track.album.trim().is_empty() {
                seen.insert(track.album.as_str());
            }
        }
        seen.len()
    }

    pub fn next_queue_track(&self) -> Option<&crate::daemon::TrackInfo> {
        let pos = self.queue.queue_pos?;
        self.queue.items.get(pos + 1).map(|entry| &entry.track)
    }

    /// Local format badge from the track path extension (e.g. `FLAC`).
    pub fn format_badge(&self) -> String {
        if self.current_is_remote() {
            return tr_owned(self.lang, "在线".to_string(), "Online".to_string());
        }
        let ext = self
            .status
            .as_ref()
            .and_then(|status| status.track.as_ref())
            .and_then(|track| std::path::Path::new(&track.path).extension())
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        if ext.is_empty() {
            tr_owned(self.lang, "本地".to_string(), "Local".to_string())
        } else {
            ext
        }
    }

    /// Transport status chip: source · format / state.
    pub fn transport_chip_text(&self) -> String {
        let lang = self.lang;
        if self.is_buffering() {
            return tr_owned(lang, "◌ 缓冲中".to_string(), "◌ Buffering".to_string());
        }
        if let Some(status) = self.status.as_ref() {
            if status.state == PlaybackState::Paused {
                return tr_owned(lang, "已暂停".to_string(), "Paused".to_string());
            }
            if status.state == PlaybackState::Stopped {
                return tr_owned(lang, "已停止".to_string(), "Stopped".to_string());
            }
        }
        if self.status.as_ref().and_then(|s| s.track.as_ref()).is_none() {
            return tr_owned(lang, "空闲".to_string(), "Idle".to_string());
        }
        if let Some(id) = self.online.current_remote {
            return super::online::remote_transport_chip(lang, self, id);
        }
        let format = self.format_badge();
        tr_owned(lang, format!("本地 · {format}"), format!("Local · {format}"))
    }

    pub fn cycle_lyric_mode(&mut self) {
        self.lyric_mode = self.lyric_mode.next();
        self.dirty = true;
    }

    pub fn toggle_source(&mut self) {
        self.source = self.source.other();
        self.dirty = true;
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }
}

/// Build a core snapshot from the protocol library view.
pub fn snapshot_from_library(view: &LibraryView) -> LibrarySnapshot {
    LibrarySnapshot::new(
        view.roots.iter().map(PathBuf::from).collect(),
        view.tracks.iter().map(track_from_library).collect(),
    )
}

pub fn track_from_library(track: &LibraryTrack) -> Track {
    let mut out = Track::new(PathBuf::from(&track.path));
    out.title = track.title.clone();
    out.artist = track.artist.clone();
    out.album_artist = track.album_artist.clone();
    out.album = track.album.clone();
    out.disc_no = track.disc_no;
    out.track_no = track.track_no;
    out.year = track.year;
    out.duration_ms = track.duration_ms;
    out.cover_ref = track.cover_ref.clone();
    out.error = track.error.clone();
    out
}

pub fn track_from_info(info: &TrackInfo) -> Track {
    let mut out = Track::new(PathBuf::from(&info.path));
    out.title = info.title.clone();
    out.artist = info.artist.clone();
    out.album = info.album.clone();
    out.duration_ms = info.duration_ms;
    out
}
