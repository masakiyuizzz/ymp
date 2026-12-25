//! In-TUI settings page (s view → Settings).
//!
//! Pure line model + geometry helpers shared by drawing and mouse/keyboard
//! routing. Persistence and live theme/background resolution live in
//! `Ui` (app.rs); this module only mutates the in-memory config/background and
//! returns what should be written.

use std::path::Path;

use ratatui::layout::Rect;

use crate::config::{AnimationMode, BackgroundMode, KittyZ, Paths};
use crate::core::view::BrowseView;
use crate::i18n::Lang;
use crate::theme::{
    self, BackgroundFit, BackgroundSpec, BUILTIN_THEMES, BACKGROUND_DIM_MAX,
    BACKGROUND_DIM_MIN, BACKGROUND_SCALE_MAX, BACKGROUND_SCALE_MIN,
};

use super::layout::Layout;
use super::model::Model;
use super::strings::tr;

/// Sliders on the settings page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderKind {
    Scale,
    PosX,
    PosY,
    Dim,
}

impl SliderKind {
    pub fn range(self) -> (f32, f32, f32) {
        match self {
            SliderKind::Scale => (BACKGROUND_SCALE_MIN, BACKGROUND_SCALE_MAX, 0.1),
            SliderKind::PosX | SliderKind::PosY => (-100.0, 100.0, 5.0),
            SliderKind::Dim => (BACKGROUND_DIM_MIN, BACKGROUND_DIM_MAX, 0.05),
        }
    }

    pub fn format(self, value: f32) -> String {
        match self {
            SliderKind::Scale | SliderKind::Dim => format!("{value:.2}"),
            SliderKind::PosX | SliderKind::PosY => format!("{value:.0}"),
        }
    }

    pub fn value_in(self, spec: &BackgroundSpec) -> f32 {
        match self {
            SliderKind::Scale => spec.scale,
            SliderKind::PosX => spec.x,
            SliderKind::PosY => spec.y,
            SliderKind::Dim => spec.dim,
        }
    }

    pub fn set_in(self, spec: &mut BackgroundSpec, value: f32) {
        let (min, max, _) = self.range();
        let value = value.clamp(min, max);
        match self {
            SliderKind::Scale => spec.scale = ((value * 100.0).round() / 100.0).clamp(min, max),
            SliderKind::PosX => spec.x = value.round(),
            SliderKind::PosY => spec.y = value.round(),
            SliderKind::Dim => spec.dim = ((value * 100.0).round() / 100.0).clamp(min, max),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsEdit {
    pub text: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsState {
    /// Selected line index in `lines()` (always an actionable line).
    pub sel: usize,
    /// Top visible line index.
    pub scroll: usize,
    pub edit: Option<SettingsEdit>,
    /// Transient status/error message shown in the page footer.
    pub message: Option<String>,
    /// View to return to when Esc leaves the settings page.
    pub return_view: BrowseView,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            sel: 0,
            scroll: 0,
            edit: None,
            message: None,
            return_view: BrowseView::All,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    SetTheme(String),
    SetLang(Lang),
    SelectBackground(String),
    ClearBackground,
    /// Open the yazi-style file picker (image mode).
    PickBackground,
    /// Open the inline manual path input (paste / file:// fallback).
    ImportBackground,
    CycleFit,
    CyclePosition,
    Slider(SliderKind),
    ToggleMouse,
    CycleAnimations,
    CycleBackgroundMode,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsCommand {
    None,
    ApplyTheme(String),
    ApplyLang(Lang),
    /// Model background already reflects the change; write it to the theme
    /// file and resolve it. `clear` removes every background_* key.
    /// `enable_kitty_z` auto-persists `[graphics] kitty_z = "on"` after a
    /// background image is imported or selected.
    PersistBackground {
        clear: bool,
        position: String,
        enable_kitty_z: bool,
    },
    /// Open the file picker overlay (background image import).
    OpenFilePicker,
    /// Start editing the import path field.
    StartImport,
    /// Persist a `[ui]` boolean/string in config.toml.
    PersistUiBool(&'static str, bool),
    PersistUiString(&'static str, &'static str),
    /// Show a status message in the settings footer.
    Message(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsLine {
    /// Section header: not selectable.
    pub header: bool,
    /// Actionable item; `None` for headers.
    pub action: Option<SettingsAction>,
    pub label: String,
    pub value: String,
    /// Current option marker (theme / language / background image).
    pub current: bool,
    /// Slider metadata when this line is a slider.
    pub slider: Option<(SliderKind, f32, String)>,
}

impl SettingsLine {
    fn header(label: &str) -> Self {
        Self {
            header: true,
            action: None,
            label: label.to_string(),
            value: String::new(),
            current: false,
            slider: None,
        }
    }

    fn item(
        action: SettingsAction,
        label: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self {
            header: false,
            action: Some(action),
            label: label.into(),
            value: value.into(),
            current: false,
            slider: None,
        }
    }

    fn slider(action: SettingsAction, label: &str, kind: SliderKind, value: f32) -> Self {
        Self {
            header: false,
            action: Some(action),
            label: label.to_string(),
            value: String::new(),
            current: false,
            slider: Some((kind, value, kind.format(value))),
        }
    }
}

fn on_off(lang: Lang, value: bool) -> &'static str {
    if value {
        tr(lang, "开", "on")
    } else {
        tr(lang, "关", "off")
    }
}

/// Ordered presets cycled by the Position row.
pub const POSITION_PRESETS: [&str; 9] = [
    "center",
    "top",
    "bottom",
    "left",
    "right",
    "top-left",
    "top-right",
    "bottom-left",
    "bottom-right",
];

pub fn preset_offsets(name: &str) -> Option<(f32, f32)> {
    match name {
        "center" => Some((0.0, 0.0)),
        "top" => Some((0.0, -100.0)),
        "bottom" => Some((0.0, 100.0)),
        "left" => Some((-100.0, 0.0)),
        "right" => Some((100.0, 0.0)),
        "top-left" => Some((-100.0, -100.0)),
        "top-right" => Some((100.0, -100.0)),
        "bottom-left" => Some((-100.0, 100.0)),
        "bottom-right" => Some((100.0, 100.0)),
        _ => None,
    }
}

/// Human label (also written to background_position) inferred from x/y.
pub fn position_label(spec: &BackgroundSpec) -> String {
    for name in POSITION_PRESETS {
        if let Some((x, y)) = preset_offsets(name) {
            if (spec.x - x).abs() < 0.01 && (spec.y - y).abs() < 0.01 {
                return name.to_string();
            }
        }
    }
    "custom".to_string()
}

pub fn current_spec(model: &Model) -> BackgroundSpec {
    model
        .background
        .clone()
        .unwrap_or_else(|| BackgroundSpec::new(String::new()))
}

/// Theme names offered on the settings page: auto + built-ins + user themes.
pub fn available_themes(model: &Model) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    };
    push("auto");
    for name in BUILTIN_THEMES {
        push(name);
    }
    for name in &model.themes {
        push(name);
    }
    if model.theme_name != model.cfg.theme {
        push(&model.theme_name);
    }
    names
}

/// Background image candidates offered: files in the backgrounds dir plus the
/// currently configured image (which may be an absolute path).
pub fn available_backgrounds(model: &Model) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(spec) = &model.background {
        if !spec.image.trim().is_empty() {
            names.push(spec.image.clone());
        }
    }
    for name in &model.backgrounds {
        if !name.trim().is_empty() && !names.iter().any(|existing| existing == name) {
            names.push(name.clone());
        }
    }
    names
}

/// Read image candidates from `backgrounds/` (sorted, images only).
pub fn list_backgrounds(paths: &Paths) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let dir = paths.backgrounds_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path
                .components()
                .any(|component| component.as_os_str() == ".kitty")
            {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    out.push(name.to_string());
                }
            }
        }
    }
    out.sort();
    out
}

pub fn image_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .unwrap_or(false)
}

/// Build the flat settings line list for the current model.
pub fn lines(model: &Model) -> Vec<SettingsLine> {
    let lang = model.lang;
    let mut out: Vec<SettingsLine> = Vec::new();

    // ---- theme ----
    out.push(SettingsLine::header(tr(lang, "主题 Theme", "Theme")));
    let current_theme = model.cfg.theme.trim();
    let current_theme = if current_theme.is_empty() { "auto" } else { current_theme };
    for name in available_themes(model) {
        let current = name == current_theme;
        let detail = if name == "auto" {
            format!("{} / {}", model.cfg.theme_auto_dark, model.cfg.theme_auto_light)
        } else {
            let base = model
                .palette
                .tokens()
                .base()
                .as_str()
                .to_string();
            let builtin_base = theme::builtin(&name)
                .map(|t| t.base().as_str().to_string())
                .unwrap_or_else(|| base.clone());
            if current {
                format!("{} {builtin_base}", model.glyphs.check_mark())
            } else {
                builtin_base
            }
        };
        let mut line = SettingsLine::item(SettingsAction::SetTheme(name.clone()), name, detail);
        line.current = current;
        out.push(line);
    }

    // ---- language ----
    out.push(SettingsLine::header(tr(lang, "语言 Language", "Language")));
    for (lang_opt, label) in [(Lang::Cn, "中文"), (Lang::En, "English")] {
        let mut line = SettingsLine::item(
            SettingsAction::SetLang(lang_opt),
            label,
            if model.lang == lang_opt {
                format!("{} {}", model.glyphs.check_mark(), tr(lang, "当前", "current"))
            } else {
                String::new()
            },
        );
        line.current = model.lang == lang_opt;
        out.push(line);
    }

    // ---- background image ----
    out.push(SettingsLine::header(tr(lang, "背景图片 Background", "Background image")));
    let spec = current_spec(model);
    let current_image = spec.image.trim().to_string();
    let backgrounds = available_backgrounds(model);
    // Primary action: browse the folder tree with the file picker.
    out.push(SettingsLine::item(
        SettingsAction::PickBackground,
        tr(lang, "导入图片…", "import image…"),
        "",
    ));
    if !backgrounds.is_empty() {
        for name in backgrounds {
            let current = !current_image.is_empty() && name == current_image;
            let mut line = SettingsLine::item(
                SettingsAction::SelectBackground(name.clone()),
                name.clone(),
                if current {
                    format!("{} {}", model.glyphs.check_mark(), tr(lang, "当前", "current"))
                } else {
                    String::new()
                },
            );
            line.current = current;
            out.push(line);
        }
    }
    // Manual path fallback (paste, quotes, file:// URLs still work here).
    out.push(SettingsLine::item(
        SettingsAction::ImportBackground,
        tr(lang, "输入路径…（手输/粘贴）", "enter path… (paste)"),
        "",
    ));

    let fit = spec.fit.as_str();
    out.push(SettingsLine::item(
        SettingsAction::CycleFit,
        tr(lang, "适配 Fit", "Fit"),
        format!("{fit}  {}", model.glyphs.cycle_hint()),
    ));
    let position = position_label(&spec);
    out.push(SettingsLine::item(
        SettingsAction::CyclePosition,
        tr(lang, "位置 Position", "Position"),
        format!("{position}  {}", model.glyphs.cycle_hint()),
    ));
    out.push(SettingsLine::slider(
        SettingsAction::Slider(SliderKind::Scale),
        tr(lang, "缩放 Scale", "Scale"),
        SliderKind::Scale,
        spec.scale,
    ));
    out.push(SettingsLine::slider(
        SettingsAction::Slider(SliderKind::PosX),
        tr(lang, "横向 X", "X offset"),
        SliderKind::PosX,
        spec.x,
    ));
    out.push(SettingsLine::slider(
        SettingsAction::Slider(SliderKind::PosY),
        tr(lang, "纵向 Y", "Y offset"),
        SliderKind::PosY,
        spec.y,
    ));
    out.push(SettingsLine::slider(
        SettingsAction::Slider(SliderKind::Dim),
        tr(lang, "变暗 Dim", "Dim"),
        SliderKind::Dim,
        spec.dim,
    ));
    out.push(SettingsLine::item(
        SettingsAction::ClearBackground,
        tr(lang, "清除背景图", "Clear background"),
        if model.background.is_some() { "x" } else { "" },
    ));

    // ---- common ----
    out.push(SettingsLine::header(tr(lang, "常用 Common", "Common")));
    out.push(SettingsLine::item(
        SettingsAction::ToggleMouse,
        tr(lang, "鼠标 Mouse", "Mouse"),
        on_off(lang, model.cfg.ui.mouse),
    ));
    out.push(SettingsLine::item(
        SettingsAction::CycleAnimations,
        tr(lang, "动画 Animations", "Animations"),
        model.cfg.ui.animations.as_str(),
    ));
    out.push(SettingsLine::item(
        SettingsAction::CycleBackgroundMode,
        tr(lang, "背景层 Layer", "Background layer"),
        model.cfg.ui.background.as_str(),
    ));

    out
}

pub fn is_actionable(lines: &[SettingsLine], index: usize) -> bool {
    lines.get(index).map(|line| line.action.is_some()).unwrap_or(false)
}

/// Clamp the selection onto an actionable line and keep scroll valid.
pub fn normalize(model: &mut Model) {
    let lines = lines(model);
    if lines.is_empty() {
        model.settings.sel = 0;
        model.settings.scroll = 0;
        return;
    }
    let mut sel = model.settings.sel.min(lines.len() - 1);
    if !is_actionable(&lines, sel) {
        if let Some(found) = (sel..lines.len()).find(|&i| is_actionable(&lines, i)) {
            sel = found;
        } else if let Some(found) = (0..=sel).rev().find(|&i| is_actionable(&lines, i)) {
            sel = found;
        } else {
            sel = 0;
        }
    }
    model.settings.sel = sel;
    if model.settings.scroll >= lines.len() {
        model.settings.scroll = lines.len().saturating_sub(1);
    }
}

/// Number of content rows available for settings lines inside `layout.list`.
/// The last row is reserved for footer hints/messages when there is room.
pub fn visible_rows(layout: &Layout) -> usize {
    let Some(area) = layout.list else {
        return 0;
    };
    if area.height == 0 {
        return 0;
    }
    if area.height <= 1 {
        return area.height as usize;
    }
    (area.height - 1) as usize
}

pub fn sync_scroll(model: &mut Model, visible: usize) {
    let lines = lines(model);
    if lines.is_empty() || visible == 0 {
        model.settings.scroll = 0;
        return;
    }
    let total = lines.len();
    let sel = model.settings.sel.min(total - 1);
    let mut scroll = model.settings.scroll.min(total.saturating_sub(visible));
    if sel < scroll {
        scroll = sel;
    }
    if sel >= scroll + visible {
        scroll = sel + 1 - visible;
    }
    let max_scroll = total.saturating_sub(visible);
    model.settings.scroll = scroll.min(max_scroll);
}

fn step_selection(model: &mut Model, from: usize, forward: bool) -> usize {
    let lines = lines(model);
    if forward {
        if let Some(found) = ((from + 1)..lines.len()).find(|&i| is_actionable(&lines, i)) {
            return found;
        }
    } else if let Some(found) = (0..from).rev().find(|&i| is_actionable(&lines, i)) {
        return found;
    }
    from
}

pub fn move_sel(model: &mut Model, delta: i32) {
    normalize(model);
    let lines = lines(model);
    let mut sel = model.settings.sel;
    if delta >= 0 {
        for _ in 0..delta {
            let next = step_selection(model, sel, true);
            if next == sel {
                break;
            }
            sel = next;
        }
    } else {
        for _ in 0..(-delta) {
            let next = step_selection(model, sel, false);
            if next == sel {
                break;
            }
            sel = next;
        }
    }
    let _ = lines;
    model.settings.sel = sel;
    model.settings.edit = None;
    model.mark_dirty();
}

pub fn move_home(model: &mut Model) {
    let lines = lines(model);
    if let Some(first) = lines.iter().position(|line| line.action.is_some()) {
        model.settings.sel = first;
        model.settings.edit = None;
        model.mark_dirty();
    }
}

pub fn move_end(model: &mut Model) {
    let lines = lines(model);
    if let Some(last) = lines.iter().rposition(|line| line.action.is_some()) {
        model.settings.sel = last;
        model.settings.edit = None;
        model.mark_dirty();
    }
}

/// Activate the currently selected line (Enter / Space / click).
pub fn activate_selected(model: &mut Model) -> SettingsCommand {
    normalize(model);
    let lines = lines(model);
    let Some(line) = lines.get(model.settings.sel).cloned() else {
        return SettingsCommand::None;
    };
    let Some(action) = line.action else {
        return SettingsCommand::None;
    };
    activate(model, action)
}

pub fn activate(model: &mut Model, action: SettingsAction) -> SettingsCommand {
    let lang = model.lang;
    match action {
        SettingsAction::SetTheme(name) => SettingsCommand::ApplyTheme(name),
        SettingsAction::SetLang(lang_opt) => SettingsCommand::ApplyLang(lang_opt),
        SettingsAction::PickBackground => {
            model.settings.edit = None;
            model.settings.message = None;
            SettingsCommand::OpenFilePicker
        }
        SettingsAction::ImportBackground => {
            let existing = model
                .settings
                .edit
                .as_ref()
                .map(|edit| edit.text.clone())
                .unwrap_or_default();
            model.settings.edit = Some(SettingsEdit {
                text: existing,
                error: None,
            });
            model.settings.message = None;
            SettingsCommand::StartImport
        }
        SettingsAction::ClearBackground => {
            if model.background.is_none() {
                return SettingsCommand::Message(
                    tr(lang, "当前没有背景图", "no background image is set").to_string(),
                );
            }
            model.background = None;
            SettingsCommand::PersistBackground {
                clear: true,
                position: "center".to_string(),
                enable_kitty_z: false,
            }
        }
        SettingsAction::SelectBackground(name) => {
            let mut spec = current_spec(model);
            spec.image = name;
            model.background = Some(spec.clone());
            SettingsCommand::PersistBackground {
                clear: false,
                position: position_label(&spec),
                enable_kitty_z: true,
            }
        }
        SettingsAction::CycleFit => {
            let Some(spec) = model.background.as_mut() else {
                return SettingsCommand::Message(
                    tr(lang, "请先选择背景图", "choose a background image first").to_string(),
                );
            };
            spec.fit = match spec.fit {
                BackgroundFit::Cover => BackgroundFit::Contain,
                BackgroundFit::Contain => BackgroundFit::Stretch,
                BackgroundFit::Stretch => BackgroundFit::Center,
                BackgroundFit::Center => BackgroundFit::Cover,
            };
            let position = position_label(spec);
            let _ = spec;
            SettingsCommand::PersistBackground {
                clear: false,
                position,
                enable_kitty_z: false,
            }
        }
        SettingsAction::CyclePosition => {
            let Some(spec) = model.background.as_mut() else {
                return SettingsCommand::Message(
                    tr(lang, "请先选择背景图", "choose a background image first").to_string(),
                );
            };
            let current = position_label(spec);
            let (nx, ny) = if current == "custom" {
                // Back to center after custom.
                (0.0, 0.0)
            } else {
                let idx = POSITION_PRESETS
                    .iter()
                    .position(|preset| *preset == current)
                    .unwrap_or(0);
                if idx + 1 >= POSITION_PRESETS.len() {
                    // Custom: pick an offset that is not a preset anchor so the
                    // label round-trips as "custom".
                    let (cx, cy) = preset_offsets(POSITION_PRESETS[idx]).unwrap_or((0.0, 0.0));
                    (
                        if cx.abs() > 50.0 { cx / 2.0 } else if cx == 0.0 { 20.0 } else { cx },
                        if cy.abs() > 50.0 { cy / 2.0 } else if cy == 0.0 { 20.0 } else { cy },
                    )
                } else {
                    preset_offsets(POSITION_PRESETS[idx + 1]).unwrap_or((0.0, 0.0))
                }
            };
            spec.x = nx;
            spec.y = ny;
            let label = position_label(spec);
            SettingsCommand::PersistBackground {
                clear: false,
                position: label,
                enable_kitty_z: false,
            }
        }
        SettingsAction::Slider(kind) => adjust_slider(model, &kind, 1),
        SettingsAction::ToggleMouse => {
            model.cfg.ui.mouse = !model.cfg.ui.mouse;
            SettingsCommand::PersistUiBool("mouse", model.cfg.ui.mouse)
        }
        SettingsAction::CycleAnimations => {
            let next = match model.cfg.ui.animations {
                AnimationMode::Auto => AnimationMode::On,
                AnimationMode::On => AnimationMode::Off,
                AnimationMode::Off => AnimationMode::Auto,
            };
            model.cfg.ui.animations = next;
            model.anim.enabled = match next {
                AnimationMode::On => true,
                AnimationMode::Off => false,
                AnimationMode::Auto => !model.cfg.ui.reduce_motion,
            };
            SettingsCommand::PersistUiString("animations", next.as_str())
        }
        SettingsAction::CycleBackgroundMode => {
            let next = match model.cfg.ui.background {
                BackgroundMode::Terminal => BackgroundMode::Solid,
                BackgroundMode::Solid => BackgroundMode::Tint,
                BackgroundMode::Tint => BackgroundMode::Terminal,
            };
            model.cfg.ui.background = next;
            SettingsCommand::PersistUiString("background", next.as_str())
        }
    }
}

/// Adjust the selected item with Left/Right (or click +/-). Sliders step by
/// one unit; Fit/Position cycle; other rows do nothing.
pub fn adjust_selected(model: &mut Model, delta: i32) -> SettingsCommand {
    normalize(model);
    let lines = lines(model);
    let Some(line) = lines.get(model.settings.sel).cloned() else {
        return SettingsCommand::None;
    };
    let Some(action) = line.action else {
        return SettingsCommand::None;
    };
    match action {
        SettingsAction::Slider(kind) => adjust_slider(model, &kind, delta),
        SettingsAction::CycleFit if delta != 0 => {
            if delta > 0 { activate(model, SettingsAction::CycleFit) } else { activate(model, SettingsAction::CycleFit) }
        }
        SettingsAction::CyclePosition if delta != 0 => activate(model, SettingsAction::CyclePosition),
        _ => SettingsCommand::None,
    }
}

fn adjust_slider(model: &mut Model, kind: &SliderKind, delta: i32) -> SettingsCommand {
    let lang = model.lang;
    let Some(spec) = model.background.as_mut() else {
        return SettingsCommand::Message(
            tr(lang, "请先选择背景图", "choose a background image first").to_string(),
        );
    };
    let (min, max, step) = kind.range();
    let value = (kind.value_in(spec) + step * delta as f32).clamp(min, max);
    kind.set_in(spec, value);
    let position = position_label(spec);
    SettingsCommand::PersistBackground {
        clear: false,
        position,
        enable_kitty_z: false,
    }
}

/// Geometry of one settings row: label area, slider minus/plus/drag targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliderHit {
    pub minus: Rect,
    pub value: Rect,
    pub plus: Rect,
    pub drag: Rect,
    pub bar: Option<Rect>,
}

pub fn slider_hit(row: Rect) -> SliderHit {
    let w = row.width;
    let plus_w = 3u16.min(w);
    let value_w = 6u16.min(w.saturating_sub(plus_w));
    let plus_x = row.x + w.saturating_sub(plus_w);
    let value_x = plus_x.saturating_sub(value_w);
    let inner = w.saturating_sub(plus_w + value_w);
    let label_w = ((w * 40) / 100).clamp(6, 20).min(inner.saturating_sub(6).max(1)).min(inner);
    let minus_x = row.x + label_w + 1;
    let minus_w = 3u16.min(value_x.saturating_sub(minus_x));
    let bar_start = minus_x.saturating_add(minus_w).saturating_add(1);
    let bar_w = value_x.saturating_sub(bar_start + 1);
    let bar = if bar_w >= 4 {
        Some(Rect::new(bar_start, row.y, bar_w, 1))
    } else {
        None
    };
    let drag = bar.unwrap_or(Rect::new(row.x, row.y, label_w.max(1), 1));
    SliderHit {
        minus: Rect::new(minus_x, row.y, minus_w, 1),
        value: Rect::new(value_x, row.y, value_w, 1),
        plus: Rect::new(plus_x, row.y, plus_w, 1),
        drag,
        bar,
    }
}

/// Map a pointer x inside `rect` to a slider value.
pub fn slider_value_at(kind: SliderKind, rect: Rect, x: u16) -> f32 {
    let (min, max, _) = kind.range();
    if rect.width <= 1 {
        return min;
    }
    let offset = x.saturating_sub(rect.x).min(rect.width - 1) as f32;
    let fraction = offset / (rect.width - 1) as f32;
    let raw = min + fraction * (max - min);
    let step = match kind {
        SliderKind::Scale => 0.05,
        SliderKind::Dim => 0.05,
        SliderKind::PosX | SliderKind::PosY => 1.0,
    };
    ((raw / step).round() * step).clamp(min, max)
}

/// Apply a dragged slider value (called for every drag event).
pub fn set_slider_from_x(model: &mut Model, kind: SliderKind, rect: Rect, x: u16) -> SettingsCommand {
    let lang = model.lang;
    let Some(spec) = model.background.as_mut() else {
        return SettingsCommand::Message(
            tr(lang, "请先选择背景图", "choose a background image first").to_string(),
        );
    };
    let value = slider_value_at(kind, rect, x);
    kind.set_in(spec, value);
    let position = position_label(spec);
    SettingsCommand::PersistBackground {
        clear: false,
        position,
        enable_kitty_z: false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderPart {
    Minus,
    Plus,
    Drag,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsHit {
    Row { line: usize, action: SettingsAction },
    Slider { line: usize, kind: SliderKind, part: SliderPart, drag: Rect },
    None,
}

/// Hit-test a pointer inside the settings page. `model.settings.scroll` must
/// already be synced for the current layout (draw does this every frame).
pub fn hit(model: &Model, layout: &Layout, x: u16, y: u16) -> SettingsHit {
    let Some(area) = layout.list else {
        return SettingsHit::None;
    };
    if x < area.x || x >= area.x + area.width || y < area.y || y >= area.y + area.height {
        return SettingsHit::None;
    }
    let visible = visible_rows(layout);
    let line_in_view = (y - area.y) as usize;
    if line_in_view >= visible {
        return SettingsHit::None;
    }
    let lines = lines(model);
    let index = model.settings.scroll + line_in_view;
    let Some(line) = lines.get(index) else {
        return SettingsHit::None;
    };
    let Some(action) = line.action.clone() else {
        return SettingsHit::None;
    };
    let row = Rect::new(area.x, y, area.width, 1);
    if let Some((kind, _, _)) = line.slider {
        let hit = slider_hit(row);
        if hit.minus.width > 0 && x >= hit.minus.x && x < hit.minus.x + hit.minus.width {
            return SettingsHit::Slider { line: index, kind, part: SliderPart::Minus, drag: hit.drag };
        }
        if x >= hit.plus.x && x < hit.plus.x + hit.plus.width {
            return SettingsHit::Slider { line: index, kind, part: SliderPart::Plus, drag: hit.drag };
        }
        if x >= hit.drag.x && x < hit.drag.x + hit.drag.width {
            return SettingsHit::Slider { line: index, kind, part: SliderPart::Drag, drag: hit.drag };
        }
        // Clicking the value text counts as selecting the row.
        return SettingsHit::Row { line: index, action };
    }
    SettingsHit::Row { line: index, action }
}

/// Index of the line for a given slider (used while dragging).
#[allow(dead_code)]
pub fn slider_line_index(model: &Model, kind: SliderKind) -> Option<usize> {
    let lines = lines(model);
    lines
        .iter()
        .position(|line| matches!(line.slider.as_ref(), Some((k, _, _)) if *k == kind))
}

/// Footer text for the settings page: (text, warning?).
pub fn footer_hint(model: &Model) -> Option<(String, bool)> {
    if let Some(edit) = &model.settings.edit {
        if let Some(error) = &edit.error {
            return Some((error.clone(), true));
        }
    }
    if let Some(message) = &model.settings.message {
        return Some((message.clone(), true));
    }
    if model.cfg.graphics.kitty_z != KittyZ::On {
        return Some((
            tr(
                model.lang,
                "[graphics] kitty_z = \"on\" 才能显示背景图",
                "[graphics] kitty_z = \"on\" enables the background",
            )
            .to_string(),
            true,
        ));
    }
    None
}
