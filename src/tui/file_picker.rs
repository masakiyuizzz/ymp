//! yazi-style file / folder tree picker (background image import and
//! library-folder selection).
//!
//! This module is pure UI state plus read-only filesystem access. Drawing
//! (draw/file_picker.rs) and input routing (app.rs) both use the geometry
//! and hit-test helpers defined here, so mouse coordinates, scroll offsets and
//! rendered rows can never drift apart.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::layout::Rect;

use crate::i18n::Lang;

use super::strings::tr;
use super::text;

/// Images above this size show metadata only (never decode them synchronously).
pub const PICKER_PREVIEW_MAX_BYTES: u64 = 12 * 1024 * 1024;
/// Upper bound for one directory preview scan (keeps selection changes fast).
const PREVIEW_DIR_CAP: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerMode {
    /// Pick a png / jpg / jpeg / webp image to import as background.
    Image,
    /// Pick a folder to use as the library root.
    Folder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerInput {
    None,
    Path,
    Filter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Parent,
    Dir,
    Image,
    Audio,
    File,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// Lower-cased name cached once at load time so filtering stays linear.
    lower: String,
}

impl FileEntry {
    fn parent(path: PathBuf) -> Self {
        Self {
            name: "..".to_string(),
            path,
            kind: EntryKind::Parent,
            is_symlink: false,
            size: 0,
            modified: None,
            lower: String::new(),
        }
    }
}

/// Single-line text field with a caret, used for the path jump and filter
/// inputs. The cursor is always a byte index at a char boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEdit {
    pub text: String,
    pub cursor: usize,
}

impl LineEdit {
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn insert_char(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        let at = self.cursor.min(self.text.len());
        self.text.insert(at, c);
        self.cursor = at + c.len_utf8();
    }

    /// Insert pasted or typed text: tabs and newlines become spaces, other
    /// control characters are dropped, existing spaces are preserved.
    pub fn insert_str(&mut self, value: &str) {
        let mut clean = String::new();
        for ch in value.chars() {
            match ch {
                '\r' => {}
                '\n' | '\t' => clean.push(' '),
                c if c.is_control() => {}
                c => clean.push(c),
            }
        }
        if clean.is_empty() {
            return;
        }
        let at = self.cursor.min(self.text.len());
        self.text.insert_str(at, &clean);
        self.cursor = at + clean.len();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.cursor.min(self.text.len());
        let prev = self.text[..at]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.text.replace_range(prev..at, "");
        self.cursor = prev;
    }

    pub fn delete(&mut self) {
        let at = self.cursor.min(self.text.len());
        if at >= self.text.len() {
            return;
        }
        let next = self.text[at..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| at + index)
            .unwrap_or(self.text.len());
        self.text.replace_range(at..next, "");
    }

    pub fn left(&mut self) {
        let at = self.cursor.min(self.text.len());
        self.cursor = self.text[..at]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
    }

    pub fn right(&mut self) {
        let at = self.cursor.min(self.text.len());
        if at >= self.text.len() {
            self.cursor = self.text.len();
            return;
        }
        self.cursor = self.text[at..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| at + index)
            .unwrap_or(self.text.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirStats {
    pub dirs: usize,
    pub files: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewPixels {
    pub width: u32,
    /// Always even: every terminal cell paints two vertical pixels.
    pub height: u32,
    pub data: Vec<[u8; 3]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewInfo {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub image_dims: Option<(u32, u32)>,
    pub dir_stats: Option<DirStats>,
    pub sub_entries: Vec<String>,
    pub pixels: Option<PreviewPixels>,
    /// Warning shown under the metadata (decode failure, unreadable folder...).
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickLocation {
    pub label: String,
    pub path: PathBuf,
}

/// State of one open file picker.
#[derive(Debug, Clone, PartialEq)]
pub struct FilePicker {
    pub mode: PickerMode,
    pub cwd: PathBuf,
    /// Every child entry of cwd (hidden filter applied, sorted, no parent).
    pub dirs: Vec<FileEntry>,
    /// Rows shown in the list: optional ".." followed by filtered children.
    pub entries: Vec<FileEntry>,
    pub sel: usize,
    /// Stored window top (same contract as the palette: only moves when the
    /// selection leaves the visible window).
    pub scroll: usize,
    pub show_hidden: bool,
    pub filter: LineEdit,
    pub input: PickerInput,
    pub path: LineEdit,
    pub error: Option<String>,
    pub preview: Option<PreviewInfo>,
    pub home: Option<PathBuf>,
    pub quick: Vec<QuickLocation>,
}

impl FilePicker {
    pub fn new(mode: PickerMode, start: &Path, lang: Lang) -> Self {
        let mut picker = Self {
            mode,
            cwd: start.to_path_buf(),
            dirs: Vec::new(),
            entries: Vec::new(),
            sel: 0,
            scroll: 0,
            show_hidden: false,
            filter: LineEdit::default(),
            input: PickerInput::None,
            path: LineEdit::default(),
            error: None,
            preview: None,
            home: None,
            quick: Vec::new(),
        };
        let _ = picker.load_dir(start, lang, None);
        picker
    }

    pub fn with_places(mut self, home: Option<PathBuf>, quick: Vec<QuickLocation>) -> Self {
        self.home = home;
        self.quick = quick;
        self
    }

    pub fn selected(&self) -> Option<&FileEntry> {
        self.entries.get(self.sel)
    }

    pub fn selected_is_image(&self) -> bool {
        matches!(self.selected(), Some(entry) if entry.kind == EntryKind::Image)
    }

    /// First non-parent row when there is one, otherwise the ".." row / 0.
    fn default_selection(&self) -> usize {
        if self.entries.len() > 1 && self.entries[0].kind == EntryKind::Parent {
            1
        } else {
            0
        }
    }

    /// Rebuild the visible rows from the cached directory listing + filter.
    /// Linear in the number of entries (each name was lower-cased at load).
    fn rebuild_entries(&mut self) {
        let needle = self.filter.text.trim().to_lowercase();
        let mut entries = Vec::with_capacity(self.dirs.len() + 1);
        if let Some(parent) = self.cwd.parent() {
            entries.push(FileEntry::parent(parent.to_path_buf()));
        }
        for entry in &self.dirs {
            if needle.is_empty() || entry.lower.contains(&needle) {
                entries.push(entry.clone());
            }
        }
        self.entries = entries;
    }

    fn select_path_or_default(&mut self, previous: Option<PathBuf>) {
        if let Some(path) = previous {
            if let Some(index) = self.entries.iter().position(|entry| entry.path == path) {
                self.sel = index;
                self.scroll = 0;
                return;
            }
        }
        self.sel = self.default_selection();
        self.scroll = 0;
    }

    /// Read path and make it the current folder. On failure the previous
    /// folder and its rows stay intact and error explains what happened.
    pub fn load_dir(&mut self, path: &Path, lang: Lang, select: Option<&Path>) -> bool {
        let canon = match std::fs::canonicalize(path) {
            Ok(canon) => canon,
            Err(error) => {
                self.error = Some(format!(
                    "{}{}: {}",
                    tr(lang, "无法打开文件夹：", "cannot open folder: "),
                    path.display(),
                    error
                ));
                return false;
            }
        };
        if !canon.is_dir() {
            self.error = Some(format!(
                "{}{}",
                tr(lang, "不是文件夹：", "not a folder: "),
                canon.display()
            ));
            return false;
        }
        let list = match read_entries(&canon, self.show_hidden) {
            Ok(list) => list,
            Err(error) => {
                self.error = Some(format!(
                    "{}{}: {}",
                    tr(lang, "无法读取文件夹：", "cannot read folder: "),
                    canon.display(),
                    error
                ));
                return false;
            }
        };
        self.cwd = canon;
        self.dirs = list;
        self.error = None;
        // A filter belongs to the folder it was typed in; entering another
        // folder (or jumping with Ctrl+L) starts from the full listing.
        self.filter.clear();
        self.rebuild_entries();
        let mut chosen = None;
        if let Some(target) = select {
            chosen = self.entries.iter().position(|entry| entry.path == target);
            if chosen.is_none() {
                if let Ok(canon_target) = std::fs::canonicalize(target) {
                    chosen = self.entries.iter().position(|entry| {
                        entry.is_symlink
                            && entry.path.canonicalize().ok().as_deref()
                                == Some(canon_target.as_path())
                    });
                }
            }
        }
        self.sel = chosen.unwrap_or_else(|| self.default_selection());
        if self.sel >= self.entries.len() {
            self.sel = self.entries.len().saturating_sub(1);
        }
        self.scroll = 0;
        self.refresh_preview(lang);
        true
    }

    pub fn go_parent(&mut self, lang: Lang) -> bool {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            return false;
        };
        let old = self.cwd.clone();
        self.load_dir(&parent, lang, Some(&old))
    }

    pub fn move_sel(&mut self, delta: i32, visible: usize, lang: Lang) {
        if self.entries.is_empty() {
            return;
        }
        let last = self.entries.len() - 1;
        let next = (self.sel as i64 + delta as i64).clamp(0, last as i64) as usize;
        self.scroll = selection_window(self.scroll, next, visible.max(1), self.entries.len());
        if next != self.sel {
            self.sel = next;
            self.refresh_preview(lang);
        }
    }

    /// Jump the selection to an absolute row index (keyboard Home/End, click).
    pub fn set_sel(&mut self, index: usize, visible: usize, lang: Lang) {
        if self.entries.is_empty() {
            self.sel = 0;
            self.scroll = 0;
            return;
        }
        let next = index.min(self.entries.len() - 1);
        self.scroll = selection_window(self.scroll, next, visible.max(1), self.entries.len());
        if next != self.sel {
            self.sel = next;
            self.refresh_preview(lang);
        }
    }

    /// Filter text changed: keep the previous row when still visible, else
    /// select the first matching child.
    pub fn apply_filter(&mut self, lang: Lang) {
        let previous = self.entries.get(self.sel).map(|entry| entry.path.clone());
        self.rebuild_entries();
        self.select_path_or_default(previous);
        if self.sel >= self.entries.len() {
            self.sel = self.entries.len().saturating_sub(1);
        }
        self.refresh_preview(lang);
    }

    pub fn clear_filter(&mut self, lang: Lang) {
        self.filter.clear();
        self.apply_filter(lang);
    }

    pub fn toggle_hidden(&mut self, lang: Lang) {
        let previous = self.entries.get(self.sel).map(|entry| entry.path.clone());
        self.show_hidden = !self.show_hidden;
        match read_entries(&self.cwd, self.show_hidden) {
            Ok(list) => {
                self.dirs = list;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!(
                    "{}{}: {}",
                    tr(lang, "无法读取文件夹：", "cannot read folder: "),
                    self.cwd.display(),
                    error
                ));
            }
        }
        self.rebuild_entries();
        self.select_path_or_default(previous);
        if self.sel >= self.entries.len() {
            self.sel = self.entries.len().saturating_sub(1);
        }
        self.refresh_preview(lang);
    }

    pub fn begin_path_input(&mut self) {
        self.input = PickerInput::Path;
        self.path.clear();
        self.error = None;
    }

    pub fn cancel_path_input(&mut self) {
        self.input = PickerInput::None;
        self.path.clear();
        self.error = None;
    }

    pub fn begin_filter_input(&mut self) {
        self.input = PickerInput::Filter;
        self.filter.end();
        self.error = None;
    }

    /// Esc inside the filter input: clear the filter and leave the input.
    pub fn cancel_filter_input(&mut self, lang: Lang) {
        self.input = PickerInput::None;
        self.clear_filter(lang);
    }

    /// Enter inside the filter input: keep the filter, leave the input.
    pub fn commit_filter_input(&mut self) {
        self.input = PickerInput::None;
    }

    /// Enter / l / Right / double-click on the highlighted row.
    pub fn enter_or_confirm(&mut self, lang: Lang) -> PickerActivate {
        let Some(entry) = self.entries.get(self.sel).cloned() else {
            return PickerActivate::Error(
                tr(lang, "没有可选择的项目", "nothing to select").to_string(),
            );
        };
        match entry.kind {
            EntryKind::Parent => {
                let old = self.cwd.clone();
                let _ = self.load_dir(&entry.path, lang, Some(&old));
                PickerActivate::Entered
            }
            EntryKind::Dir => {
                let _ = self.load_dir(&entry.path, lang, None);
                PickerActivate::Entered
            }
            EntryKind::Image if self.mode == PickerMode::Image => PickerActivate::Confirm,
            _ if self.mode == PickerMode::Image => PickerActivate::Error(
                tr(
                    lang,
                    "仅支持 png / jpg / jpeg / webp 图片",
                    "supported formats: png / jpg / jpeg / webp",
                )
                .to_string(),
            ),
            _ => PickerActivate::Error(
                tr(
                    lang,
                    "请选择文件夹（Space 选择当前文件夹）",
                    "choose a folder (Space picks the current folder)",
                )
                .to_string(),
            ),
        }
    }

    /// Build the preview for the highlighted row (cached until selection,
    /// folder, filter or hidden state changes).
    pub fn refresh_preview(&mut self, lang: Lang) {
        self.preview = self.selected().map(|entry| build_preview(entry, lang));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerActivate {
    Entered,
    Confirm,
    Error(String),
}

fn read_entries(dir: &Path, show_hidden: bool) -> Result<Vec<FileEntry>, std::io::Error> {
    let iterator = std::fs::read_dir(dir)?;
    let mut collected: Vec<(bool, String, String, FileEntry)> = Vec::new();
    for item in iterator {
        let Ok(item) = item else {
            continue;
        };
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && !show_hidden {
            continue;
        }
        let path = item.path();
        let file_type = item.file_type().ok();
        let is_symlink = file_type.map(|kind| kind.is_symlink()).unwrap_or(false);
        // DirEntry::metadata does not traverse symlinks; follow them explicitly
        // so a directory link is listed as a directory (and entering it
        // canonicalises the target, preventing loops).
        let meta = if is_symlink {
            std::fs::metadata(&path).ok()
        } else {
            item.metadata().ok()
        };
        let is_dir = file_type.map(|kind| kind.is_dir()).unwrap_or(false)
            || meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let kind = if is_dir {
            EntryKind::Dir
        } else {
            classify_file(&path)
        };
        let size = if is_dir {
            0
        } else {
            meta.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let modified = meta.and_then(|m| m.modified().ok());
        let lower = name.to_lowercase();
        let entry = FileEntry {
            name: name.clone(),
            path,
            kind,
            is_symlink,
            size,
            modified,
            lower: lower.clone(),
        };
        // (is file, lower-cased key, exact name, entry)
        collected.push((!is_dir, lower, name, entry));
    }
    collected.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    Ok(collected.into_iter().map(|(_, _, _, entry)| entry).collect())
}

pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .unwrap_or(false)
}

fn classify_file(path: &Path) -> EntryKind {
    if is_image_path(path) {
        return EntryKind::Image;
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "mp3" | "flac" | "wav" | "m4a" | "aac" | "ogg" | "opus" | "aiff" | "aif" | "ape" | "wv"
        | "dsf" | "dff" => EntryKind::Audio,
        _ => EntryKind::File,
    }
}

fn build_preview(entry: &FileEntry, lang: Lang) -> PreviewInfo {
    let mut info = PreviewInfo {
        name: entry.name.clone(),
        path: entry.path.clone(),
        kind: entry.kind,
        is_symlink: entry.is_symlink,
        size: entry.size,
        modified: entry.modified,
        image_dims: None,
        dir_stats: None,
        sub_entries: Vec::new(),
        pixels: None,
        note: None,
    };
    match entry.kind {
        EntryKind::Dir | EntryKind::Parent => match std::fs::read_dir(&entry.path) {
            Ok(iterator) => {
                let mut dirs = 0usize;
                let mut files = 0usize;
                let mut truncated = false;
                let mut seen = 0usize;
                let mut dir_names: Vec<String> = Vec::new();
                let mut file_names: Vec<String> = Vec::new();
                for item in iterator {
                    if seen >= PREVIEW_DIR_CAP {
                        truncated = true;
                        break;
                    }
                    let Ok(item) = item else {
                        continue;
                    };
                    let name = item.file_name().to_string_lossy().into_owned();
                    let is_dir = match item.file_type() {
                        Ok(kind) if kind.is_symlink() => std::fs::metadata(item.path())
                            .map(|meta| meta.is_dir())
                            .unwrap_or(false),
                        Ok(kind) => kind.is_dir(),
                        Err(_) => false,
                    };
                    seen += 1;
                    if is_dir {
                        dirs += 1;
                        if dir_names.len() < 8 && !name.starts_with('.') {
                            dir_names.push(format!("{name}/"));
                        }
                    } else {
                        files += 1;
                        if file_names.len() < 8 && !name.starts_with('.') {
                            file_names.push(name);
                        }
                    }
                }
                dir_names.extend(file_names);
                dir_names.truncate(8);
                info.sub_entries = dir_names;
                info.dir_stats = Some(DirStats {
                    dirs,
                    files,
                    truncated,
                });
            }
            Err(error) => {
                info.note = Some(format!(
                    "{}{}",
                    tr(lang, "无法读取目录：", "cannot read folder: "),
                    error
                ));
            }
        },
        EntryKind::Image => {
            if let Ok((width, height)) = image::image_dimensions(&entry.path) {
                info.image_dims = Some((width, height));
            }
            if entry.size > PICKER_PREVIEW_MAX_BYTES {
                info.note = Some(
                    tr(lang, "图片过大，仅显示信息", "image too large — info only").to_string(),
                );
                return info;
            }
            let bytes = match std::fs::read(&entry.path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    info.note = Some(format!(
                        "{}: {}",
                        tr(lang, "无法读取图片", "cannot read image"),
                        error
                    ));
                    return info;
                }
            };
            match image::load_from_memory(&bytes) {
                Ok(decoded) => {
                    let rgb = decoded.to_rgb8();
                    let (width, height) = rgb.dimensions();
                    if width > 0 && height > 0 {
                        let (pw, ph) = preview_pixel_size(width, height, 18, 6);
                        let scaled = image::imageops::resize(
                            &rgb,
                            pw,
                            ph,
                            image::imageops::FilterType::Triangle,
                        );
                        let data = scaled
                            .into_raw()
                            .chunks_exact(3)
                            .map(|pixel| [pixel[0], pixel[1], pixel[2]])
                            .collect();
                        info.pixels = Some(PreviewPixels {
                            width: pw,
                            height: ph,
                            data,
                        });
                    }
                }
                Err(_) => {
                    info.note = Some(
                        tr(lang, "无法解码图片预览", "image preview unavailable").to_string(),
                    );
                }
            }
        }
        _ => {}
    }
    info
}

/// Fit an image into max_cols cells x max_rows cell rows. Every cell paints
/// two pixels vertically, so the pixel height is even.
fn preview_pixel_size(width: u32, height: u32, max_cols: u32, max_rows: u32) -> (u32, u32) {
    let max_pw = max_cols.max(1);
    let max_ph = (max_rows.max(1) * 2).max(2);
    let scale = (max_pw as f32 / width as f32).min(max_ph as f32 / height as f32);
    let pw = ((width as f32 * scale).round() as u32).clamp(1, max_pw);
    let mut ph = ((height as f32 * scale).round() as u32).clamp(1, max_ph);
    if ph % 2 == 1 {
        if ph + 1 <= max_ph {
            ph += 1;
        } else {
            ph = ph.saturating_sub(1).max(1);
        }
    }
    (pw, ph)
}

pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < KB * KB {
        format!("{:.1} KB", value / KB)
    } else if value < KB * KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else {
        format!("{:.1} GB", value / (KB * KB * KB))
    }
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

/// Format a modification time in local time as YYYY-MM-DD HH:MM.
pub fn format_modified(time: Option<SystemTime>) -> String {
    let Some(time) = time else {
        return "—".to_string();
    };
    let Ok(duration) = time.duration_since(UNIX_EPOCH) else {
        return "—".to_string();
    };
    let secs = duration.as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    } else {
        let days = secs.div_euclid(86_400);
        let rest = secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02}",
            rest / 3600,
            (rest % 3600) / 60
        )
    }
}

/// First visible index of the scrolling selection list (shared by drawing and
/// hit-testing). scroll only moves when the selection leaves the window.
pub fn selection_window(scroll: usize, selected: usize, visible: usize, total: usize) -> usize {
    if total == 0 || visible == 0 {
        return 0;
    }
    let selected = selected.min(total - 1);
    let max_start = total.saturating_sub(visible);
    let mut start = scroll.min(max_start);
    if selected < start {
        start = selected;
    }
    if selected >= start + visible {
        start = selected + 1 - visible;
    }
    start.min(max_start)
}

/// Display a path with the home prefix shortened to ~.
pub fn display_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(stripped) = path.strip_prefix(home) {
            let suffix = stripped.to_string_lossy();
            if suffix.is_empty() {
                return "~".to_string();
            }
            return format!("~/{suffix}");
        }
    }
    path.to_string_lossy().into_owned()
}

/// Default starting folder for a picker mode.
pub fn initial_dir(
    mode: PickerMode,
    backgrounds: &Path,
    roots: &[String],
    last: Option<&Path>,
    home: Option<&Path>,
) -> PathBuf {
    match mode {
        PickerMode::Image => {
            if backgrounds.is_dir() {
                return backgrounds.to_path_buf();
            }
            if let Some(last) = last.filter(|path| path.is_dir()) {
                return last.to_path_buf();
            }
            if let Some(home) = home.filter(|path| path.is_dir()) {
                return home.to_path_buf();
            }
        }
        PickerMode::Folder => {
            if let Some(root) = roots
                .iter()
                .map(PathBuf::from)
                .find(|path| path.is_dir())
            {
                return root;
            }
            if let Some(home) = home.filter(|path| path.is_dir()) {
                return home.to_path_buf();
            }
            if let Some(last) = last.filter(|path| path.is_dir()) {
                return last.to_path_buf();
            }
        }
    }
    PathBuf::from("/")
}

/// Clickable quick locations shown in the sidebar.
pub fn quick_locations(
    lang: Lang,
    mode: PickerMode,
    backgrounds: &Path,
    roots: &[String],
    home: Option<&Path>,
) -> Vec<QuickLocation> {
    let mut out: Vec<QuickLocation> = Vec::new();
    let mut push = |label: String, path: PathBuf| {
        if !out.iter().any(|item| item.path == path) {
            out.push(QuickLocation { label, path });
        }
    };
    if let Some(home) = home.filter(|path| path.is_dir()) {
        push(
            format!("~ {}", tr(lang, "主目录", "Home")),
            home.to_path_buf(),
        );
    }
    if mode == PickerMode::Image && backgrounds.is_dir() {
        push("backgrounds/".to_string(), backgrounds.to_path_buf());
    }
    if let Some(root) = roots
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_dir())
    {
        push(tr(lang, "曲库目录", "Library").to_string(), root);
    }
    push(
        format!("/ {}", tr(lang, "根目录", "Root")),
        PathBuf::from("/"),
    );
    out
}

/// Resolve a path typed or pasted into the Ctrl+L input. Accepts quotes,
/// backticks, file:// URLs, ~, absolute paths and paths relative to the
/// current picker folder / backgrounds folder / home.
pub fn resolve_path_input(
    raw: &str,
    home: Option<&Path>,
    cwd: &Path,
    backgrounds: &Path,
) -> Option<PathBuf> {
    let normalized = super::app::normalize_background_input(raw);
    if normalized.is_empty() {
        return None;
    }
    let expanded = crate::theme::expand_home_path(&normalized, home);
    if expanded.is_absolute() {
        return Some(expanded);
    }
    let cwd_candidate = cwd.join(&expanded);
    if cwd_candidate.exists() {
        return Some(cwd_candidate);
    }
    let backgrounds_candidate = backgrounds.join(&expanded);
    if backgrounds_candidate.exists() {
        return Some(backgrounds_candidate);
    }
    if let Some(home) = home {
        let home_candidate = home.join(&expanded);
        if home_candidate.exists() {
            return Some(home_candidate);
        }
    }
    Some(cwd_candidate)
}

// ---- geometry / hit-testing ----------------------------------------------

/// Mini picker preview column thresholds: the preview appears when the body is
/// at least 54 columns wide and 4 rows tall, and the list keeps at least 24
/// columns (56-col panel -> inner 54; 72-col panel -> inner 70).
const MINI_PREVIEW_MIN_BODY_WIDTH: u16 = 54;
const MINI_PREVIEW_MIN_BODY_HEIGHT: u16 = 4;
const MINI_PREVIEW_MIN_LIST_WIDTH: u16 = 24;
/// Minimum size of the Kitty preview image rectangle inside the preview column.
const MINI_PREVIEW_MIN_COLS: u16 = 8;
const MINI_PREVIEW_MIN_ROWS: u16 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PickerGeometry {
    pub content: Rect,
    /// First content row: breadcrumb + path button, or the active path input.
    pub top: Rect,
    pub path_button: Option<Rect>,
    /// Filter input / active-filter summary row (when filtering).
    pub filter_row: Option<Rect>,
    /// Dedicated error/warning row (when there is room above the hints row).
    pub error_row: Option<Rect>,
    /// No room for a dedicated error row: the hints row shows the error instead
    /// of the clickable buttons.
    pub error_in_hints: bool,
    pub body: Rect,
    pub sidebar: Option<Rect>,
    pub list: Rect,
    pub preview: Option<Rect>,
    pub hints: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerButton {
    Primary,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintButton {
    pub rect: Rect,
    pub action: PickerButton,
    pub label: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerHit {
    Outside,
    PathButton,
    PathInput,
    FilterInput,
    Sidebar(usize),
    Row(usize),
    PrimaryButton,
    CancelButton,
    Body,
}

fn in_rect(rect: Rect, x: u16, y: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.x + rect.width
        && y >= rect.y
        && y < rect.y + rect.height
}

impl PickerGeometry {
    pub fn hint_text_x(&self, buttons: &[HintButton]) -> u16 {
        buttons
            .iter()
            .last()
            .map(|button| button.rect.x.saturating_add(button.rect.width).saturating_add(3))
            .unwrap_or(self.hints.x)
    }
}

/// Compute every rectangle the picker paints and hit-tests inside. The one
/// function is shared by drawing and mouse routing.
pub fn geometry(rect: Rect, state: &FilePicker, lang: Lang) -> PickerGeometry {
    geometry_impl(rect, state, lang, false)
}

/// Mini in-settings upload picker layout: identical row allocation to
/// [`geometry`], but the sidebar is dropped and the right-hand preview column
/// is enabled from a narrower body so the 56-column (inner 54) and 72-column
/// (inner 70) panels get a real preview. XS panels (inner ~40) fall back to a
/// full-width list with no preview.
#[allow(dead_code)]
pub fn mini_geometry(rect: Rect, state: &FilePicker, lang: Lang) -> PickerGeometry {
    geometry_impl(rect, state, lang, true)
}

fn geometry_impl(
    rect: Rect,
    state: &FilePicker,
    lang: Lang,
    mini: bool,
) -> PickerGeometry {
    let content = Rect::new(
        rect.x.saturating_add(1),
        rect.y.saturating_add(2),
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(3),
    );
    let mut geom = PickerGeometry {
        content,
        ..PickerGeometry::default()
    };
    if content.width == 0 || content.height == 0 {
        return geom;
    }
    geom.top = Rect::new(content.x, content.y, content.width, 1);
    if state.input != PickerInput::Path {
        let label = tr(lang, "[Ctrl+L] 输入路径", "[Ctrl+L] path");
        let label_w = text::width(label) as u16;
        if geom.top.width >= label_w.saturating_add(10) {
            geom.path_button = Some(Rect::new(
                geom.top.x + geom.top.width - label_w,
                geom.top.y,
                label_w,
                1,
            ));
        }
    }
    if content.height == 1 {
        return geom;
    }
    // The last content row is the hint/button bar (or shows the error when
    // there is no room for a dedicated error row).
    geom.hints = Rect::new(
        content.x,
        content.y + content.height - 1,
        content.width,
        1,
    );
    let mid = Rect::new(
        content.x,
        content.y + 1,
        content.width,
        content.height.saturating_sub(2),
    );
    let mut y = mid.y;
    let mut rows = mid.height;
    let has_filter = state.input == PickerInput::Filter || !state.filter.text.is_empty();
    if has_filter && rows > 0 {
        geom.filter_row = Some(Rect::new(mid.x, y, mid.width, 1));
        y += 1;
        rows -= 1;
    }
    if state.error.is_some() {
        if rows >= 2 {
            geom.error_row = Some(Rect::new(mid.x, y, mid.width, 1));
            y += 1;
            rows -= 1;
        } else {
            geom.error_in_hints = true;
        }
    }
    geom.body = Rect::new(mid.x, y, mid.width, rows);
    if geom.body.width == 0 || geom.body.height == 0 {
        return geom;
    }
    let mut list_x = geom.body.x;
    let mut list_right = geom.body.x + geom.body.width;
    if mini {
        // Mini upload panel: no sidebar; preview column on the right when the
        // body is wide and tall enough and the list keeps at least 24 columns.
        if geom.body.width >= MINI_PREVIEW_MIN_BODY_WIDTH
            && geom.body.height >= MINI_PREVIEW_MIN_BODY_HEIGHT
        {
            let pw = ((geom.body.width as u32 * 30 / 100) as u16).clamp(14, 22);
            let list_w = geom.body.width.saturating_sub(pw).saturating_sub(1);
            if list_w >= MINI_PREVIEW_MIN_LIST_WIDTH {
                let px = geom.body.x + geom.body.width - pw;
                geom.preview = Some(Rect::new(px, geom.body.y, pw, geom.body.height));
                list_right = px.saturating_sub(1);
            }
        }
    } else {
        if geom.body.width >= 64 {
            let sw = (geom.body.width / 6)
                .clamp(14, 18)
                .min(geom.body.width.saturating_sub(12));
            if sw >= 8 {
                geom.sidebar = Some(Rect::new(geom.body.x, geom.body.y, sw, geom.body.height));
                list_x = geom.body.x + sw + 1;
            }
        }
        if geom.body.width >= 72 && geom.body.height >= 3 {
            let pw = ((geom.body.width as u32 * 30 / 100) as u16).clamp(22, 38);
            if list_right.saturating_sub(list_x) >= pw + 13 {
                let px = geom.body.x + geom.body.width - pw;
                geom.preview = Some(Rect::new(px, geom.body.y, pw, geom.body.height));
                list_right = px.saturating_sub(1);
            }
        }
    }
    geom.list = Rect::new(
        list_x,
        geom.body.y,
        list_right.saturating_sub(list_x),
        geom.body.height,
    );
    geom
}

/// Rectangle (terminal cells) inside the preview column reserved for the Kitty
/// preview image. Everything above it in the preview column is text (title,
/// selected name and, when there is room, a compact meta line) and must never
/// overlap this area. Returns None when there is no preview column.
pub fn preview_image_rect(geom: &PickerGeometry) -> Option<Rect> {
    let preview = geom.preview?;
    let text_rows = preview_text_rows(preview);
    if preview.width < MINI_PREVIEW_MIN_COLS + 2 || preview.height < text_rows + MINI_PREVIEW_MIN_ROWS
    {
        return None;
    }
    let width = preview.width - 2;
    let height = preview.height - text_rows;
    if width < MINI_PREVIEW_MIN_COLS || height < MINI_PREVIEW_MIN_ROWS {
        return None;
    }
    Some(Rect::new(preview.x + 1, preview.y + text_rows, width, height))
}

/// Number of text rows kept above the preview image inside a preview column:
/// 2 rows (title + name) when the column is only 4 rows tall, otherwise 3 rows
/// (title + name + compact meta/kind line) so the image keeps at least 2 rows.
fn preview_text_rows(preview: Rect) -> u16 {
    if preview.height >= 5 {
        3
    } else {
        2
    }
}

/// Sidebar quick-location row rectangles (row 0 is the section title).
pub fn sidebar_item_rects(geom: &PickerGeometry, count: usize) -> Vec<(Rect, usize)> {
    let Some(sidebar) = geom.sidebar else {
        return Vec::new();
    };
    if sidebar.width < 4 || sidebar.height < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for index in 0..count {
        let row = index as u16;
        if row + 1 >= sidebar.height {
            break;
        }
        out.push((
            Rect::new(sidebar.x, sidebar.y + 1 + row, sidebar.width, 1),
            index,
        ));
    }
    out
}

/// Clickable hint-bar buttons shared by drawing and hit-testing.
pub fn hint_buttons(geom: &PickerGeometry, state: &FilePicker, lang: Lang) -> Vec<HintButton> {
    if geom.hints.width == 0 || geom.hints.height == 0 || geom.error_in_hints {
        return Vec::new();
    }
    let primary_enabled = match state.mode {
        PickerMode::Folder => true,
        PickerMode::Image => state.selected_is_image(),
    };
    let primary_label = match state.mode {
        PickerMode::Image => tr(lang, "[enter] 导入", "[enter] import"),
        PickerMode::Folder => tr(lang, "[space] 选择当前文件夹", "[space] choose folder"),
    };
    let cancel_label = tr(lang, "[esc] 取消", "[esc] cancel");
    let specs = [
        (primary_label, PickerButton::Primary, primary_enabled),
        (cancel_label, PickerButton::Cancel, true),
    ];
    let row = geom.hints;
    let end = row.x + row.width;
    let mut x = row.x;
    let mut out = Vec::new();
    for (label, action, enabled) in specs {
        if x >= end {
            break;
        }
        let full = text::width(label) as u16;
        let width = full.min(end - x);
        out.push(HintButton {
            rect: Rect::new(x, row.y, width, 1),
            action,
            label: label.to_string(),
            enabled,
        });
        x = x.saturating_add(full).saturating_add(3);
    }
    out
}

/// Hit-test a pointer against the full picker rectangle (geometry()).
pub fn hit(rect: Rect, state: &FilePicker, lang: Lang, x: u16, y: u16) -> PickerHit {
    let geom = geometry(rect, state, lang);
    hit_with_geom(&geom, state, lang, x, y)
}

/// Hit-test a pointer against the mini upload picker (mini_geometry()).
#[allow(dead_code)]
pub fn hit_mini(rect: Rect, state: &FilePicker, lang: Lang, x: u16, y: u16) -> PickerHit {
    let geom = mini_geometry(rect, state, lang);
    hit_with_geom(&geom, state, lang, x, y)
}

fn hit_with_geom(
    geom: &PickerGeometry,
    state: &FilePicker,
    lang: Lang,
    x: u16,
    y: u16,
) -> PickerHit {
    if !in_rect(geom.content, x, y) {
        return PickerHit::Outside;
    }
    if in_rect(geom.top, x, y) {
        if state.input == PickerInput::Path {
            return PickerHit::PathInput;
        }
        if let Some(button) = geom.path_button {
            if in_rect(button, x, y) {
                return PickerHit::PathButton;
            }
        }
        return PickerHit::Body;
    }
    if let Some(row) = geom.filter_row {
        if in_rect(row, x, y) {
            return PickerHit::FilterInput;
        }
    }
    if let Some(row) = geom.error_row {
        if in_rect(row, x, y) {
            return PickerHit::Body;
        }
    }
    if in_rect(geom.hints, x, y) {
        if !geom.error_in_hints {
            for button in hint_buttons(&geom, state, lang) {
                if in_rect(button.rect, x, y) {
                    return match button.action {
                        PickerButton::Primary => PickerHit::PrimaryButton,
                        PickerButton::Cancel => PickerHit::CancelButton,
                    };
                }
            }
        }
        return PickerHit::Body;
    }
    if let Some(sidebar) = geom.sidebar {
        if in_rect(sidebar, x, y) {
            for (row, index) in sidebar_item_rects(&geom, state.quick.len()) {
                if in_rect(row, x, y) {
                    return PickerHit::Sidebar(index);
                }
            }
            return PickerHit::Body;
        }
    }
    if in_rect(geom.list, x, y) {
        let visible = geom.list.height as usize;
        let total = state.entries.len();
        let start = selection_window(state.scroll, state.sel, visible, total);
        let index = start + (y - geom.list.y) as usize;
        if index < total {
            return PickerHit::Row(index);
        }
        return PickerHit::Body;
    }
    PickerHit::Body
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, FilePicker) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("alpha.png"), b"x").unwrap();
        fs::write(dir.path().join("beta.jpg"), b"yy").unwrap();
        fs::create_dir_all(dir.path().join("photos")).unwrap();
        let state = FilePicker::new(PickerMode::Image, dir.path(), Lang::Cn);
        (dir, state)
    }

    #[test]
    fn mini_geometry_reserves_preview_at_wide_sizes_and_keeps_xs_full_width_list() {
        let (_dir, state) = fixture();

        // 72x18 panel (inner 70): preview 21 cols, list 48, no sidebar.
        let rect = Rect::new(10, 5, 72, 18);
        let g = mini_geometry(rect, &state, Lang::Cn);
        assert!(g.sidebar.is_none());
        let body = g.body;
        assert_eq!(body.width, 70);
        assert_eq!(body.height, 13);
        let preview = g.preview.expect("wide mini panel gets a preview column");
        assert_eq!(preview.width, 21);
        assert_eq!(preview.height, body.height);
        assert_eq!(preview.x, body.x + body.width - 21);
        assert_eq!(preview.y, body.y);
        assert_eq!(g.list.x, body.x);
        assert_eq!(g.list.y, body.y);
        assert_eq!(g.list.width, 48);
        assert_eq!(g.list.height, body.height);
        assert_eq!(
            g.list.x + g.list.width + 1,
            preview.x,
            "one separator column between list and preview"
        );
        assert_eq!(g.hints.height, 1);
        assert_eq!(g.hints.y, g.content.y + g.content.height - 1);

        // 56x16 panel (inner 54): preview 16 cols, list 37 cols.
        let rect = Rect::new(4, 3, 56, 16);
        let g = mini_geometry(rect, &state, Lang::Cn);
        assert!(g.sidebar.is_none());
        assert_eq!(g.body.width, 54);
        let preview = g.preview.expect("56-col mini panel gets a preview column");
        assert_eq!(preview.width, 16);
        assert_eq!(preview.y, g.body.y);
        assert_eq!(preview.height, g.body.height);
        assert_eq!(g.list.x, g.body.x);
        assert_eq!(g.list.width, 37);
        assert_eq!(g.list.x + g.list.width + 1, preview.x);
        assert_eq!(preview.x + preview.width, g.body.x + g.body.width);

        // 42x8 panel (inner 40): no preview, list spans the body.
        let rect = Rect::new(2, 1, 42, 8);
        let g = mini_geometry(rect, &state, Lang::Cn);
        assert!(g.sidebar.is_none());
        assert!(g.preview.is_none());
        assert_eq!(g.list.x, g.body.x);
        assert_eq!(g.list.width, g.body.width);
        assert_eq!(g.list.height, g.body.height);
        assert_eq!(g.hints.height, 1);

        // Wide but too short body (72x8 -> body height 3): no preview column.
        let g = mini_geometry(Rect::new(0, 0, 72, 8), &state, Lang::Cn);
        assert_eq!(g.body.height, 3);
        assert!(g.preview.is_none());
        assert!(g.sidebar.is_none());
        assert_eq!(g.list.width, g.body.width);
    }

    #[test]
    fn mini_geometry_never_overlaps_and_respects_minimums_for_panel_range() {
        let (_dir, state) = fixture();
        for width in [42u16, 46, 50, 54, 56, 60, 64, 68, 72] {
            for height in [8u16, 9, 10, 12, 16, 18] {
                let rect = Rect::new(3, 2, width, height);
                let g = mini_geometry(rect, &state, Lang::Cn);
                assert!(g.sidebar.is_none(), "mini never shows a sidebar");
                assert!(g.content.x >= rect.x && g.content.y >= rect.y);
                if let Some(p) = g.preview {
                    assert!(p.width >= 14 && p.width <= 22, "preview width {}", p.width);
                    assert!(g.list.width >= 24, "list keeps >= 24 cols");
                    assert_eq!(g.list.x, g.body.x);
                    assert_eq!(g.list.y, g.body.y);
                    assert_eq!(g.list.height, g.body.height);
                    assert_eq!(g.list.x + g.list.width + 1, p.x);
                    assert_eq!(p.x + p.width, g.body.x + g.body.width);
                    assert_eq!(p.y, g.body.y);
                    assert_eq!(p.height, g.body.height);
                    assert!(p.height >= 4);
                    let img = preview_image_rect(&g).expect("preview image rect");
                    assert!(img.width >= 8 && img.height >= 2);
                    assert!(img.x > p.x && img.x + img.width < p.x + p.width);
                    let expected_rows = if p.height >= 5 { 3 } else { 2 };
                    assert_eq!(img.y, p.y + expected_rows);
                    assert_eq!(img.y + img.height, p.y + p.height);
                } else {
                    assert_eq!(g.list.x, g.body.x);
                    assert_eq!(g.list.width, g.body.width);
                    assert_eq!(g.list.height, g.body.height);
                }
                // 56-col panel has inner 54 (>= 54); height >= 9 leaves body >= 4.
                if width >= 56 && height >= 9 {
                    assert!(g.preview.is_some(), "width={width} height={height}");
                } else {
                    assert!(g.preview.is_none(), "width={width} height={height}");
                }
                assert_eq!(g.hints.height, 1);
                assert_eq!(g.hints.y, g.content.y + g.content.height - 1);
            }
        }
    }

    #[test]
    fn preview_image_rect_sits_below_text_rows_and_is_none_without_preview() {
        let (_dir, state) = fixture();

        let g = mini_geometry(Rect::new(10, 5, 72, 18), &state, Lang::Cn);
        let p = g.preview.unwrap();
        let img = preview_image_rect(&g).expect("72x18 preview image rect");
        assert_eq!(img, Rect::new(p.x + 1, p.y + 3, 19, 10));

        let g = mini_geometry(Rect::new(4, 3, 56, 16), &state, Lang::Cn);
        let p = g.preview.unwrap();
        let img = preview_image_rect(&g).expect("56x16 preview image rect");
        assert_eq!(img, Rect::new(p.x + 1, p.y + 3, 14, 8));

        let g = mini_geometry(Rect::new(2, 1, 42, 8), &state, Lang::Cn);
        assert!(preview_image_rect(&g).is_none());

        // 4-row preview column: only title + name above the image.
        let short = PickerGeometry {
            preview: Some(Rect::new(1, 2, 14, 4)),
            ..PickerGeometry::default()
        };
        assert_eq!(
            preview_image_rect(&short),
            Some(Rect::new(2, 4, 12, 2))
        );
        // Too small preview columns yield no image rectangle.
        let narrow = PickerGeometry {
            preview: Some(Rect::new(1, 2, 9, 6)),
            ..PickerGeometry::default()
        };
        assert!(preview_image_rect(&narrow).is_none());
        let flat = PickerGeometry {
            preview: Some(Rect::new(1, 2, 14, 3)),
            ..PickerGeometry::default()
        };
        assert!(preview_image_rect(&flat).is_none());
    }

    #[test]
    fn mini_and_full_geometry_share_row_allocation_and_full_layout_is_unchanged() {
        let (_dir, mut state) = fixture();
        let cases = [
            (Rect::new(0, 0, 72, 18), false, false),
            (Rect::new(4, 3, 56, 16), false, false),
            (Rect::new(2, 1, 42, 8), false, false),
            (Rect::new(0, 0, 72, 18), true, false),
            (Rect::new(4, 3, 56, 16), true, true),
        ];
        for (rect, filter, error) in cases {
            state.filter = LineEdit::default();
            state.input = PickerInput::None;
            state.error = None;
            if filter {
                state.filter.text = "a".to_string();
                state.filter.cursor = 1;
                state.input = PickerInput::Filter;
                state.apply_filter(Lang::Cn);
            }
            if error {
                state.error = Some("boom".to_string());
            }
            let full = geometry(rect, &state, Lang::Cn);
            let mini = mini_geometry(rect, &state, Lang::Cn);
            assert_eq!(mini.content, full.content);
            assert_eq!(mini.top, full.top);
            assert_eq!(mini.path_button, full.path_button);
            assert_eq!(mini.filter_row, full.filter_row);
            assert_eq!(mini.error_row, full.error_row);
            assert_eq!(mini.error_in_hints, full.error_in_hints);
            assert_eq!(mini.body, full.body);
            assert_eq!(mini.hints, full.hints);
            assert!(mini.sidebar.is_none());
        }

        // Full picker behavior kept: 72x18 body width 70 still shows a sidebar
        // and no preview; 80x24 shows both.
        state.filter = LineEdit::default();
        state.input = PickerInput::None;
        state.error = None;
        let full72 = geometry(Rect::new(0, 0, 72, 16), &state, Lang::Cn);
        assert!(full72.sidebar.is_some());
        assert!(full72.preview.is_none());
        let full80 = geometry(Rect::new(0, 0, 80, 24), &state, Lang::Cn);
        assert_eq!(full80.sidebar.map(|r| r.width), Some(14));
        assert_eq!(full80.preview.map(|r| r.width), Some(23));

        let mini80 = mini_geometry(Rect::new(0, 0, 80, 24), &state, Lang::Cn);
        assert!(mini80.sidebar.is_none());
        assert_eq!(mini80.preview.map(|r| r.width), Some(22));
        assert_eq!(mini80.list.width, 78 - 22 - 1);
    }

    #[test]
    fn hit_mini_uses_mini_geometry_and_full_hit_is_unchanged() {
        let (_dir, mut state) = fixture();
        let rect = Rect::new(4, 3, 56, 16);
        let lang = Lang::Cn;
        let geom = mini_geometry(rect, &state, lang);
        let list = geom.list;
        let preview = geom.preview.expect("56x16 has a preview");
        let total = state.entries.len();
        assert!(total >= 2);
        assert!(geom.sidebar.is_none());

        // List rows hit-test to the visible row indices.
        let visible = list.height as usize;
        let start = selection_window(state.scroll, state.sel, visible, total);
        for offset in 0..visible {
            let hit = hit_mini(rect, &state, lang, list.x, list.y + offset as u16);
            let index = start + offset;
            if index < total {
                assert_eq!(hit, PickerHit::Row(index), "offset {offset}");
            } else {
                assert_eq!(hit, PickerHit::Body, "offset {offset}");
            }
        }

        // Clicking the preview column or its separator is Body in mini layout,
        // while the full picker (unchanged) treats that column as list rows.
        let preview_y = preview.y + 1;
        let preview_x = preview.x + 2;
        assert_eq!(hit_mini(rect, &state, lang, preview_x, preview_y), PickerHit::Body);
        assert_eq!(
            hit_mini(rect, &state, lang, preview.x - 1, preview_y),
            PickerHit::Body
        );
        assert_eq!(
            hit(rect, &state, lang, preview_x, preview_y),
            PickerHit::Row(start + 1),
            "full picker at 56 cols has no preview column"
        );
        assert_eq!(
            hit(rect, &state, lang, preview.x - 1, preview_y),
            PickerHit::Row(start + 1)
        );

        // Hint buttons and path button use the shared rectangles.
        let buttons = hint_buttons(&geom, &state, lang);
        let cancel = buttons
            .iter()
            .find(|b| b.action == PickerButton::Cancel)
            .expect("cancel hint button");
        assert_eq!(
            hit_mini(rect, &state, lang, cancel.rect.x, cancel.rect.y),
            PickerHit::CancelButton
        );
        let primary = buttons
            .iter()
            .find(|b| b.action == PickerButton::Primary)
            .expect("primary hint button");
        assert_eq!(
            hit_mini(rect, &state, lang, primary.rect.x, primary.rect.y),
            PickerHit::PrimaryButton
        );
        let text_x = geom.hint_text_x(&buttons);
        assert!(text_x < geom.hints.x + geom.hints.width, "hint text column is inside the hints row");
        assert_eq!(
            hit_mini(rect, &state, lang, text_x, geom.hints.y),
            PickerHit::Body
        );
        let path_button = geom.path_button.expect("path button");
        assert_eq!(
            hit_mini(rect, &state, lang, path_button.x, path_button.y),
            PickerHit::PathButton
        );
        assert_eq!(hit_mini(rect, &state, lang, rect.x, rect.y), PickerHit::Outside);

        // Filter row + error row shift the list consistently for both layouts.
        state.filter.text = "a".to_string();
        state.filter.cursor = 1;
        state.input = PickerInput::Filter;
        state.apply_filter(lang);
        state.error = Some("boom".to_string());
        let geom = mini_geometry(rect, &state, lang);
        let filter_row = geom.filter_row.expect("filter row");
        assert_eq!(
            hit_mini(rect, &state, lang, filter_row.x, filter_row.y),
            PickerHit::FilterInput
        );
        let error_row = geom.error_row.expect("error row");
        assert_eq!(
            hit_mini(rect, &state, lang, error_row.x, error_row.y),
            PickerHit::Body
        );
        let list = geom.list;
        let total = state.entries.len();
        let start = selection_window(state.scroll, state.sel, list.height as usize, total);
        assert_eq!(
            hit_mini(rect, &state, lang, list.x, list.y),
            PickerHit::Row(start)
        );
        assert_eq!(
            hit(rect, &state, lang, list.x, list.y),
            PickerHit::Row(start)
        );
        // Hints stay the last content row even with filter + error rows.
        assert_eq!(geom.hints.height, 1);
        assert_eq!(geom.hints.y, geom.content.y + geom.content.height - 1);

        // Path input mode claims the top row in mini layout too.
        state.input = PickerInput::Path;
        let geom = mini_geometry(rect, &state, lang);
        assert_eq!(
            hit_mini(rect, &state, lang, geom.top.x, geom.top.y),
            PickerHit::PathInput
        );
    }
}

