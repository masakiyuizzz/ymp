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
use super::overlay::{Overlay, OverlayStack};
use super::settings::{SettingsState, SliderKind};
use super::spectrum::Spectrum;
use super::style::{Glyphs, Palette};

/// Layout facts the input layer needs (refreshed once per frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutHint {
    pub left_visible: bool,
    pub stage_visible: bool,
    /// Queue panel is expanded and visible (not hidden by view).
    pub queue_visible: bool,
    /// Current view allows the queue panel at all.
    pub queue_available: bool,
    pub left_collapsed: bool,
    pub stage_collapsed: bool,
}

/// What a mouse drag is currently moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DragHandle {
    #[default]
    None,
    /// Left pane width divider (also the edge handle when collapsed).
    LeftDivider,
    /// Horizontal divider above the queue panel (or its collapsed bar).
    QueueDivider,
    /// A settings page slider.
    SettingsSlider(SliderKind),
}

/// Focus areas (design §2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    List,
    Stage,
    Queue,
}

impl Focus {
    pub fn next(self, has_queue: bool) -> Focus {
        match self {
            Focus::List => Focus::Stage,
            Focus::Stage => {
                if has_queue {
                    Focus::Queue
                } else {
                    Focus::List
                }
            }
            Focus::Queue => Focus::List,
        }
    }

    pub fn prev(self, has_queue: bool) -> Focus {
        match self {
            Focus::List => {
                if has_queue {
                    Focus::Queue
                } else {
                    Focus::Stage
                }
            }
            Focus::Stage => Focus::List,
            Focus::Queue => Focus::Stage,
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

    pub focus: Focus,
    pub layout_hint: LayoutHint,
    pub show_cover: bool,
    pub show_spectrum: bool,
    pub show_lyrics: bool,

    /// Left pane collapsed to its edge handle (s button restores it).
    pub left_collapsed: bool,
    /// Last user-chosen left width (None = responsive default).
    pub left_pref: Option<u16>,
    /// Stage pane collapsed to its edge handle (t restores it).
    pub stage_collapsed: bool,
    /// Queue panel expanded below the list (v toggles it).
    pub queue_expanded: bool,
    /// Last user-chosen expanded queue height (rows incl. header).
    pub queue_pref_height: Option<u16>,
    pub drag_handle: DragHandle,
    pub settings: SettingsState,
    /// Background image candidates found in backgrounds/ (refreshed on entry).
    pub backgrounds: Vec<String>,
    /// Last folder confirmed in a file picker (fallback starting folder).
    pub file_picker_last_dir: Option<PathBuf>,

    pub queue_sel: usize,
    pub queue_offset: usize,
    pub queue_height: u16,

    pub lyrics: crate::core::lyrics::Lyrics,
    pub lyrics_path: Option<String>,
    pub lyrics_manual_until: Option<Instant>,
    pub lyrics_scroll: usize,

    pub spectrum: Spectrum,
    pub toasts: Vec<Toast>,
    pub banner: Option<Banner>,
    /// Background image from the active theme (raw spec, resolved at render).
    pub background: Option<BackgroundSpec>,
    /// True while the Kitty background image is actually shown this frame
    /// (the renderer then leaves base cells at the terminal default bg).
    pub background_image_active: bool,
    /// True while the progress bar is being dragged (preview only, commit on
    /// mouse release).
    pub dragging_progress: bool,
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
        let show_cover = cfg.graphics.cover;
        let show_spectrum = cfg.graphics.spectrum;
        let show_lyrics = cfg.lyrics.enabled;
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
            focus: Focus::List,
            layout_hint: LayoutHint::default(),
            show_cover,
            show_spectrum,
            show_lyrics,
            left_collapsed: false,
            left_pref: None,
            stage_collapsed: false,
            queue_expanded: false,
            queue_pref_height: None,
            drag_handle: DragHandle::None,
            settings: SettingsState::default(),
            backgrounds: Vec::new(),
            file_picker_last_dir: None,
            queue_sel: 0,
            queue_offset: 0,
            queue_height: 0,
            lyrics: crate::core::lyrics::Lyrics::empty(0),
            lyrics_path: None,
            lyrics_manual_until: None,
            lyrics_scroll: 0,
            spectrum,
            toasts: Vec::new(),
            banner: None,
            background_image_active: false,
            dragging_progress: false,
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
            self.lyrics_scroll = 0;
            self.lyrics_manual_until = None;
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
        self.lyrics_scroll = 0;
    }

    // ---- selection -------------------------------------------------------

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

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

    pub fn commit_search(&mut self) {
        self.searching = false;
        self.filter_active = !self.query.trim().is_empty();
        self.dirty = true;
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

    /// Wheel scrolling over the lyrics panel: starts from the currently
    /// displayed top line, clamps to the last line and switches to manual
    /// scrolling for three seconds.
    pub fn scroll_lyrics_from(&mut self, base: usize, delta: i32, now: Instant) {
        let total = self.lyrics.lines.len().max(self.lyrics.plain.len());
        if total == 0 {
            return;
        }
        let last = total.saturating_sub(1);
        let next = (base as i64 + delta as i64).clamp(0, last as i64) as usize;
        self.lyrics_scroll = next;
        self.lyrics_manual_until = Some(now + Duration::from_secs(3));
        self.dirty = true;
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

    pub fn queue_entry(&self, index: usize) -> Option<&crate::daemon::QueueEntry> {
        self.queue.items.get(index)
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
        self.current_library_track()
            .map(|track| track.cover_ref.clone())
            .filter(|cover| !cover.is_none())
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

    // ---- toggles ---------------------------------------------------------

    /// Views that hide the lower queue panel and its collapsed bar entirely.
    pub fn view_hides_queue(&self) -> bool {
        matches!(self.view, BrowseView::Settings | BrowseView::Folders)
    }

    /// Queue panel is expanded and actually on screen.
    pub fn queue_visible(&self) -> bool {
        self.queue_expanded
            && !self.left_collapsed
            && !self.view_hides_queue()
    }

    pub fn toggle_left(&mut self) {
        if self.left_collapsed {
            self.left_collapsed = false;
        } else {
            self.left_collapsed = true;
            // Keep at least one pane visible: collapsing the left pane when
            // the stage was collapsed brings the stage back.
            self.stage_collapsed = false;
            if self.focus == Focus::Queue {
                self.focus = Focus::List;
            }
        }
        self.dirty = true;
    }

    pub fn toggle_stage(&mut self) {
        if self.stage_collapsed {
            self.stage_collapsed = false;
        } else {
            self.stage_collapsed = true;
            if self.left_collapsed {
                self.left_collapsed = false;
            }
        }
        self.dirty = true;
    }

    /// Toggle the left queue panel; returns false when the current view hides
    /// it. Expanding also restores a collapsed left pane.
    pub fn toggle_queue(&mut self) -> bool {
        if self.view_hides_queue() {
            return false;
        }
        if self.left_collapsed {
            self.left_collapsed = false;
            self.queue_expanded = true;
        } else {
            self.queue_expanded = !self.queue_expanded;
            if !self.queue_expanded && self.focus == Focus::Queue {
                self.focus = Focus::List;
            }
        }
        self.dirty = true;
        true
    }

    /// Settings helpers kept out of actions.rs.
    pub fn settings_return_view(&self) -> BrowseView {
        self.settings.return_view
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
        if self.view == BrowseView::Settings && view != BrowseView::Settings {
            self.settings.edit = None;
            self.settings.message = None;
        }
        if view == BrowseView::Settings && self.view != BrowseView::Settings {
            self.settings.return_view = self.view;
        }
        if self.view != view {
            self.view = view;
            self.drill.clear();
            self.sel = 0;
            self.offset = 0;
            if view == BrowseView::Settings {
                self.settings.sel = 0;
                self.settings.scroll = 0;
                self.query.clear();
                self.filter_active = false;
                self.searching = false;
            }
            if self.view_hides_queue() && self.focus == Focus::Queue {
                self.focus = Focus::List;
            }
        }
        self.rebuild_rows();
    }

    pub fn open_overlay(&mut self, overlay: Overlay, now: Instant) {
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
