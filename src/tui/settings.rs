//! Settings page state, options and persistence (design §3.8).
//!
//! Seven sections: appearance / lyrics / spectrum / online / playback / cache /
//! keymap. Every option maps to an existing config key and is written back
//! through `config::write_setting_to_paths`, which preserves comments.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::{
    detect_preset, preset_bands, validate_background_image_name, AnimationMode, BackgroundFit,
    BackgroundNormal, BackgroundStage, DownloadTranscode, EqualizerPreset, LyricFontSize,
    NeteaseQuality, Paths, ProgressStyle, ReplayGain, SettingValue, TimeFormat, EQ_BAND_KEYS,
    EQ_BANDS_HZ, EQ_GAIN_MAX_DB, EQ_GAIN_MIN_DB,
};
use crate::core::Preset;
use crate::daemon::OnlineQuality;
use crate::i18n::Lang;

use super::file_picker::{FilePicker, LineEdit};
use super::model::Model;
use super::overlay::ConfirmAction;
use super::strings::{tr, tr_owned};

/// Slot indices used by the custom background library and preview.
pub const BG_SLOT_NORMAL: usize = 0;
pub const BG_SLOT_STAGE: usize = 1;
/// Maximum length of a custom background name (stem, without extension).
pub const BG_NAME_MAX: usize = 64;

pub const SECTION_COUNT: usize = 7;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingsState {
    pub section: usize,
    pub row: usize,
    pub scroll: usize,
    pub list_scroll: usize,
    pub pulse_at: Option<std::time::Instant>,
    /// Slot chosen on the appearance "背景预览" row (0 normal, 1 stage).
    pub preview_slot: usize,
    /// Background library sub-view (inside the settings page).
    pub bg_library: Option<BgLibraryState>,
    /// Mini yazi upload picker (inside the settings page).
    pub bg_upload: Option<FilePicker>,
    /// Naming modal for an upload or a library rename.
    pub bg_name: Option<BgNameState>,
    /// Delete confirmation for one library image (file name).
    pub bg_delete: Option<String>,
}

/// Background-library sub-view state: the images directly inside
/// `backgrounds/` for one target slot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BgLibraryState {
    /// Target slot: 0 normal, 1 stage.
    pub slot: usize,
    pub sel: usize,
    pub scroll: usize,
    pub entries: Vec<String>,
    pub error: Option<String>,
}

/// What the naming modal will do when confirmed.
#[derive(Debug, Clone, PartialEq)]
pub enum BgNameKind {
    /// Copy `source` into backgrounds/ under the typed name + `ext`.
    Upload { source: PathBuf, ext: String },
    /// Rename `old_name` inside backgrounds/ to the typed name + `ext`.
    Rename { old_name: String, ext: String },
}

/// Naming modal state (upload name / rename).
#[derive(Debug, Clone, PartialEq)]
pub struct BgNameState {
    pub kind: BgNameKind,
    pub text: LineEdit,
    pub error: Option<String>,
    /// Target file already exists: the next Enter confirms overwriting.
    pub overwrite: bool,
}

impl BgNameState {
    pub fn ext(&self) -> &str {
        match &self.kind {
            BgNameKind::Upload { ext, .. } | BgNameKind::Rename { ext, .. } => ext,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgNameError {
    Empty,
    TooLong,
    InvalidChars,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsCommand {
    None,
    Theme(String),
    Lang(Lang),
    /// Persist one dotted config key; the model already holds the new value.
    Write(&'static str, SettingValue),
    /// Volume slider changed: persist `playback.volume`, notify the daemon and
    /// optimistically update the transport readout.
    Volume(u8),
    /// Equalizer changed (enable / preset / preamp / bands): persist the
    /// `[audio]` equalizer keys and apply the snapshot to the running session.
    Equalizer,
    /// Background combo changed: persist + auto enable kitty_z + reload.
    Background,
    Confirm(ConfirmAction),
    OpenLogin,
    Toast(String),
    /// Sign out of the online account (daemon clears credentials + disables).
    OnlineLogout,
    /// Enable/disable NetEase online (daemon persists providers.netease.enabled).
    OnlineSetEnabled(bool),
    /// Change the requested audio quality (daemon persists it).
    OnlineSetQuality(OnlineQuality),
    /// Retry every retryable failed download.
    OnlineRetryDownloads,
    /// Open the privacy / disclaimer note modal.
    Privacy,
    /// Open the downloads & cache sheet from settings.
    OpenDownloads,
    /// Open the background library sub-view for one slot (0 normal, 1 stage).
    OpenBgLibrary(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RowKind {
    Chips,
    Action,
    Info,
    Slider,
}

/// Slider geometry and formatting for one option row. Appearance/volume
/// sliders step in 5% units (offsets are percentages of the canvas, scale is
/// 0.1..=10.0, volume 0..=100); equalizer sliders step in 1 dB within ±12 dB.
#[derive(Debug, Clone, PartialEq)]
pub struct SliderDef {
    /// Current value, always on the `step` grid.
    pub value: f32,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    /// Right-hand value label (e.g. `70%`, `+15%`, `105%`).
    pub text: String,
    /// Reserved label columns so the track keeps a stable width while dragging.
    pub value_cols: u16,
}

impl SliderDef {
    /// Fill ratio 0.0..=1.0 used to place the thumb on the track.
    pub fn ratio(&self) -> f32 {
        if self.max <= self.min {
            return 0.0;
        }
        ((self.value - self.min) / (self.max - self.min)).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RowDef {
    pub label: String,
    pub chips: Vec<String>,
    pub active: usize,
    pub kind: RowKind,
    /// Short note shown under the row (≤ 1 line), may be empty.
    pub hint: String,
    /// Slider parameters for `RowKind::Slider` rows, `None` otherwise.
    pub slider: Option<SliderDef>,
}

pub fn section_name(lang: Lang, section: usize) -> &'static str {
    match (lang, section) {
        (Lang::Cn, 0) => "外观",
        (Lang::Cn, 1) => "歌词",
        (Lang::Cn, 2) => "频谱",
        (Lang::Cn, 3) => "在线",
        (Lang::Cn, 4) => "播放",
        (Lang::Cn, 5) => "缓存",
        (Lang::Cn, 6) => "键位",
        (Lang::En, 0) => "Appearance",
        (Lang::En, 1) => "Lyrics",
        (Lang::En, 2) => "Spectrum",
        (Lang::En, 3) => "Online",
        (Lang::En, 4) => "Playback",
        (Lang::En, 5) => "Cache",
        _ => "Keys",
    }
}

pub fn section_sub(lang: Lang, section: usize) -> &'static str {
    match (lang, section) {
        (Lang::Cn, 0) => "主题 · 背景 · 动效",
        (Lang::Cn, 1) => "逐字 · 翻译 · 偏移",
        (Lang::Cn, 2) => "样式 · 参数 · 预览",
        (Lang::Cn, 3) => "账号 · 音质 · 登录",
        (Lang::Cn, 4) => "模式 · 队列 · 混排",
        (Lang::Cn, 5) => "下载 · 缓存 · 清理",
        (Lang::Cn, 6) => "只读键位表",
        (Lang::En, 0) => "Theme · backdrop · motion",
        (Lang::En, 1) => "Words · translation · offset",
        (Lang::En, 2) => "Style · options · preview",
        (Lang::En, 3) => "Account · quality · sign-in",
        (Lang::En, 4) => "Mode · queue · mixing",
        (Lang::En, 5) => "Downloads · cache · cleanup",
        _ => "Read-only key table",
    }
}

fn bool_row(lang: Lang, label: &str, value: bool) -> RowDef {
    RowDef {
        label: label.to_string(),
        chips: vec![
            tr(lang, "开", "On").to_string(),
            tr(lang, "关", "Off").to_string(),
        ],
        active: if value { 0 } else { 1 },
        kind: RowKind::Chips,
        hint: String::new(),
        slider: None,
    }
}

fn chips_row(label: &str, chips: &[&str], active: usize) -> RowDef {
    RowDef {
        label: label.to_string(),
        chips: chips.iter().map(|c| (*c).to_string()).collect(),
        active: active.min(chips.len().saturating_sub(1)),
        kind: RowKind::Chips,
        hint: String::new(),
        slider: None,
    }
}

fn action_row(label: &str, value: &str) -> RowDef {
    RowDef {
        label: label.to_string(),
        chips: vec![value.to_string()],
        active: 0,
        kind: RowKind::Action,
        hint: String::new(),
        slider: None,
    }
}

fn info_row(label: &str, value: &str) -> RowDef {
    RowDef {
        label: label.to_string(),
        chips: vec![value.to_string()],
        active: 0,
        kind: RowKind::Info,
        hint: String::new(),
        slider: None,
    }
}

/// Slider option row: 5%-unit stepping with a visible track and value label.
fn slider_row(
    label: &str,
    value: f32,
    min: f32,
    max: f32,
    step: f32,
    text: String,
    value_cols: u16,
    hint: &str,
) -> RowDef {
    RowDef {
        label: label.to_string(),
        chips: Vec::new(),
        active: 0,
        kind: RowKind::Slider,
        hint: hint.to_string(),
        slider: Some(SliderDef {
            value: slider_snap(value, min, max, step),
            min,
            max,
            step,
            text,
            value_cols,
        }),
    }
}

/// Snap a slider value onto its step grid within `min..=max` (rounded to two
/// decimals so `0.05` steps never accumulate float noise when written back).
pub fn slider_snap(value: f32, min: f32, max: f32, step: f32) -> f32 {
    if step <= 0.0 {
        return value.clamp(min, max);
    }
    let steps = ((value - min) / step).round();
    let snapped = min + steps * step;
    ((snapped * 100.0).round() / 100.0).clamp(min, max)
}

fn slider_hint(lang: Lang) -> &'static str {
    tr(lang, "h/l 或拖动 · 5% 步进", "h/l or drag · 5% step")
}

fn signed_pct_text(value: f32) -> String {
    let rounded = value.round() as i32;
    if rounded >= 0 {
        format!("+{rounded}%")
    } else {
        format!("{rounded}%")
    }
}

fn scale_pct_text(scale: f32) -> String {
    format!("{}%", (scale * 100.0).round() as i32)
}

/// Signed integer dB label (`+0 dB`, `-3 dB`, `+12 dB`).
fn signed_db_text(value: f32) -> String {
    let rounded = value.round() as i32;
    if rounded >= 0 {
        format!("+{rounded} dB")
    } else {
        format!("{rounded} dB")
    }
}

/// Equalizer slider row: 1 dB steps within ±12 dB, value shown as `+3 dB`.
/// The value is snapped to the 1 dB grid so the thumb always matches the text.
fn eq_db_slider(label: &str, value: f32, hint: &str) -> RowDef {
    let snapped = slider_snap(value, EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB, 1.0);
    slider_row(
        label,
        snapped,
        EQ_GAIN_MIN_DB,
        EQ_GAIN_MAX_DB,
        1.0,
        signed_db_text(snapped),
        7,
        hint,
    )
}

const THEMES: [&str; 4] = ["midnight", "paper", "glass", "amber"];
const BANDS: [u8; 5] = [16, 24, 32, 48, 64];
const ROWS: [u8; 5] = [4, 5, 6, 7, 8];
const SMOOTH: [f32; 3] = [0.2, 0.5, 0.8];
const FPS: [u8; 3] = [15, 30, 60];
const FITS: [BackgroundFit; 4] = [
    BackgroundFit::Cover,
    BackgroundFit::Contain,
    BackgroundFit::Stretch,
    BackgroundFit::Center,
];
const CACHE_GB: [u32; 3] = [1, 2, 5];
const CACHE_DAYS: [u32; 3] = [7, 30, 90];
/// Equalizer preset chip labels, parallel to `EqualizerPreset::ALL`.
const EQ_PRESET_LABELS_CN: [&str; 9] = [
    "平直", "流行", "摇滚", "爵士", "古典", "低音", "高音", "人声", "自定义",
];
const EQ_PRESET_LABELS_EN: [&str; 9] = [
    "Flat", "Pop", "Rock", "Jazz", "Classic", "Bass", "Treble", "Vocal", "Custom",
];

pub fn index_of<T: PartialEq>(list: &[T], value: &T) -> usize {
    list.iter().position(|v| v == value).unwrap_or(0)
}

/// Option rows of one section (section 6 keymap is drawn separately).
pub fn rows(model: &Model, section: usize) -> Vec<RowDef> {
    let lang = model.lang;
    let cfg = &model.cfg;
    match section {
        0 => {
            let image_label = |name: &str| -> String {
                if name.is_empty() {
                    tr(lang, "未选择", "None").to_string()
                } else {
                    name.to_string()
                }
            };
            let fit_active = if !cfg.graphics.background_normal_image.is_empty() {
                index_of(&FITS, &cfg.graphics.background_normal_fit)
            } else if !cfg.graphics.background_stage_image.is_empty() {
                index_of(&FITS, &cfg.graphics.background_stage_fit)
            } else {
                index_of(&FITS, &cfg.graphics.background_fit)
            };
            vec![
                chips_row(
                    tr(lang, "主题", "Theme"),
                    &["midnight", "paper", "glass", "amber"],
                    index_of(&THEMES, &cfg.theme.as_str()),
                ),
                chips_row(
                    tr(lang, "语言", "Language"),
                    &[tr(lang, "中文", "中文"), tr(lang, "English", "English")],
                    if cfg.lang == Lang::Cn { 0 } else { 1 },
                ),
                RowDef {
                    label: tr(lang, "正常背景", "Home backdrop").to_string(),
                    chips: vec![
                        tr(lang, "云纹", "Cloud").to_string(),
                        tr(lang, "远山", "Hills").to_string(),
                        tr(lang, "星图", "Stars").to_string(),
                        tr(lang, "无", "None").to_string(),
                    ],
                    active: index_of(
                        &[
                            BackgroundNormal::Yun,
                            BackgroundNormal::Shan,
                            BackgroundNormal::Xing,
                            BackgroundNormal::None,
                        ],
                        &cfg.graphics.background_normal,
                    ),
                    kind: RowKind::Chips,
                    hint: String::new(),
                    slider: None,
                },
                RowDef {
                    label: tr(lang, "正常背景图", "Home image").to_string(),
                    chips: vec![image_label(&cfg.graphics.background_normal_image)],
                    active: 0,
                    kind: RowKind::Action,
                    hint: tr(
                        lang,
                        "从背景库选择或上传 · 仅用于正常背景",
                        "Pick or upload from the library · home only",
                    )
                    .to_string(),
                    slider: None,
                },
                RowDef {
                    label: tr(lang, "舞台背景", "Stage backdrop").to_string(),
                    chips: vec![
                        tr(lang, "追光", "Spotlight").to_string(),
                        tr(lang, "极光", "Aurora").to_string(),
                        tr(lang, "星海", "Star sea").to_string(),
                        tr(lang, "无", "None").to_string(),
                    ],
                    active: index_of(
                        &[
                            BackgroundStage::Spot,
                            BackgroundStage::Aurora,
                            BackgroundStage::Star,
                            BackgroundStage::None,
                        ],
                        &cfg.graphics.background_stage,
                    ),
                    kind: RowKind::Chips,
                    hint: String::new(),
                    slider: None,
                },
                RowDef {
                    label: tr(lang, "舞台背景图", "Stage image").to_string(),
                    chips: vec![image_label(&cfg.graphics.background_stage_image)],
                    active: 0,
                    kind: RowKind::Action,
                    hint: tr(
                        lang,
                        "从背景库选择或上传 · 仅用于舞台背景",
                        "Pick or upload from the library · stage only",
                    )
                    .to_string(),
                    slider: None,
                },
                RowDef {
                    label: tr(lang, "适应方式", "Backdrop fit").to_string(),
                    chips: vec![
                        tr(lang, "填充", "Cover").to_string(),
                        tr(lang, "完整", "Contain").to_string(),
                        tr(lang, "拉伸", "Stretch").to_string(),
                        tr(lang, "居中", "Center").to_string(),
                    ],
                    active: fit_active,
                    kind: RowKind::Chips,
                    hint: tr(
                        lang,
                        "自定义背景与主题背景图适用；预设按画布自适应",
                        "Applies to custom and theme images; presets fit the canvas",
                    )
                    .to_string(),
                    slider: None,
                },
                slider_row(
                    tr(lang, "正常变暗", "Home dim"),
                    cfg.graphics.background_dim_normal as f32,
                    0.0,
                    100.0,
                    5.0,
                    format!("{}%", cfg.graphics.background_dim_normal),
                    4,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "舞台变暗", "Stage dim"),
                    cfg.graphics.background_dim_stage as f32,
                    0.0,
                    100.0,
                    5.0,
                    format!("{}%", cfg.graphics.background_dim_stage),
                    4,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "正常缩放", "Home scale"),
                    cfg.graphics.background_normal_scale,
                    0.1,
                    10.0,
                    0.05,
                    scale_pct_text(cfg.graphics.background_normal_scale),
                    5,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "舞台缩放", "Stage scale"),
                    cfg.graphics.background_stage_scale,
                    0.1,
                    10.0,
                    0.05,
                    scale_pct_text(cfg.graphics.background_stage_scale),
                    5,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "正常 X", "Home X"),
                    cfg.graphics.background_normal_x,
                    -100.0,
                    100.0,
                    5.0,
                    signed_pct_text(cfg.graphics.background_normal_x),
                    5,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "舞台 X", "Stage X"),
                    cfg.graphics.background_stage_x,
                    -100.0,
                    100.0,
                    5.0,
                    signed_pct_text(cfg.graphics.background_stage_x),
                    5,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "正常 Y", "Home Y"),
                    cfg.graphics.background_normal_y,
                    -100.0,
                    100.0,
                    5.0,
                    signed_pct_text(cfg.graphics.background_normal_y),
                    5,
                    slider_hint(lang),
                ),
                slider_row(
                    tr(lang, "舞台 Y", "Stage Y"),
                    cfg.graphics.background_stage_y,
                    -100.0,
                    100.0,
                    5.0,
                    signed_pct_text(cfg.graphics.background_stage_y),
                    5,
                    slider_hint(lang),
                ),
                RowDef {
                    label: tr(lang, "背景预览", "Backdrop view").to_string(),
                    chips: vec![
                        tr(lang, "正常", "Home").to_string(),
                        tr(lang, "舞台", "Stage").to_string(),
                    ],
                    active: model.settings.preview_slot.min(1),
                    kind: RowKind::Chips,
                    hint: tr(
                        lang,
                        "Enter 只看背景 · 长按本行预览",
                        "Enter: backdrop only · press & hold this row",
                    )
                    .to_string(),
                    slider: None,
                },
                chips_row(
                    tr(lang, "动效", "Motion"),
                    &[tr(lang, "完整", "Full"), tr(lang, "精简", "Lite"), tr(lang, "关闭", "Off")],
                    match cfg.ui.effective_animations() {
                        AnimationMode::Full => 0,
                        AnimationMode::Lite => 1,
                        AnimationMode::Off => 2,
                    },
                ),
                chips_row(
                    tr(lang, "进度条", "Progress bar"),
                    &["scale", "bar", "minimal"],
                    index_of(&[ProgressStyle::Scale, ProgressStyle::Bar, ProgressStyle::Minimal], &cfg.ui.progress_style),
                ),
                chips_row(
                    tr(lang, "时间格式", "Time format"),
                    &["auto", "mm:ss", "h:mm:ss"],
                    index_of(&[TimeFormat::Auto, TimeFormat::MmSs, TimeFormat::HhMmSs], &cfg.ui.time_format),
                ),
                bool_row(lang, tr(lang, "鼠标交互", "Mouse"), cfg.ui.mouse),
                bool_row(lang, tr(lang, "键位提示", "Key hints"), cfg.ui.show_help_hints),
            ]
        }
        1 => vec![
            bool_row(lang, tr(lang, "逐字歌词", "Word-by-word lyrics"), cfg.lyrics.word_lyrics),
            bool_row(lang, tr(lang, "翻译", "Translation"), cfg.lyrics.translation),
            chips_row(
                tr(lang, "字号", "Font size"),
                &[
                    tr(lang, "小", "Small"),
                    tr(lang, "中", "Medium"),
                    tr(lang, "大", "Large"),
                ],
                font_size_index(cfg.lyrics.font_size),
            ),
            chips_row(
                tr(lang, "偏移", "Offset"),
                &["−50 ms", "0 ms", "+50 ms"],
                if cfg.lyrics.offset_ms < 0 { 0 } else if cfg.lyrics.offset_ms > 0 { 2 } else { 1 },
            ),
            bool_row(lang, tr(lang, "跟随歌词", "Follow lyrics"), cfg.ui.lyrics_follow),
            chips_row(tr(lang, "帧率分频", "Frame divisor"), &["1", "2", "3"], (cfg.lyrics.lyric_frame_divisor as usize).clamp(1, 3) - 1),
            bool_row(lang, tr(lang, "显示歌词", "Show lyrics"), cfg.lyrics.enabled),
        ],
        2 => vec![
            chips_row(
                tr(lang, "样式", "Style"),
                &["caps", "bars", "mirror", "dots", "blocks", "wave", "vector", "rings"],
                index_of(&crate::config::SpectrumStyle::ALL, &cfg.graphics.spectrum_style),
            ),
            chips_row(
                tr(lang, "频段", "Bands"),
                &["16", "24", "32", "48", "64"],
                index_of(&BANDS, &cfg.graphics.spectrum_bands),
            ),
            chips_row(
                tr(lang, "行数", "Rows"),
                &["4", "5", "6", "7", "8"],
                index_of(&ROWS, &cfg.graphics.spectrum_rows),
            ),
            chips_row(
                tr(lang, "平滑", "Smoothing"),
                &["0.2", "0.5", "0.8"],
                index_of(&SMOOTH, &cfg.graphics.spectrum_smoothing),
            ),
            bool_row(lang, tr(lang, "峰值帽", "Peak caps"), cfg.graphics.spectrum_peaks),
            bool_row(lang, tr(lang, "镜像", "Mirror"), cfg.graphics.spectrum_mirror),
            chips_row(
                tr(lang, "帧率", "Frame rate"),
                &["15", "30", "60"],
                index_of(&FPS, &cfg.graphics.spectrum_fps),
            ),
            bool_row(lang, tr(lang, "启用", "Enabled"), cfg.graphics.spectrum),
        ],
        3 => {
            let options = model.online.quality_options(cfg.providers.netease.quality);
            let current_q = OnlineQuality::parse_from_str(cfg.providers.netease.quality.as_str()).unwrap_or(OnlineQuality::Hires);
            let quality = index_of(&options, &current_q);
            let account = match &model.online.auth {
                crate::daemon::OnlineAuthState::LoggedIn { account } => match account.nickname.as_deref().filter(|n| !n.trim().is_empty()) {
                    Some(name) => tr_owned(lang, format!("已登录 · {name}"), format!("Signed in · {name}")),
                    None => tr_owned(lang, "已登录 · 切换…".into(), "Signed in · switch…".into()),
                },
                crate::daemon::OnlineAuthState::Expired { .. } => tr_owned(lang, "已过期 · 重新登录".into(), "Expired · sign in again".into()),
                crate::daemon::OnlineAuthState::LoggedOut => {
                    if !cfg.providers.netease.enabled {
                        tr_owned(lang, "未登录 · 启用后登录".into(), "Signed out · enable first".into())
                    } else {
                        tr_owned(lang, "未登录 · 登录…".into(), "Signed out · sign in…".into())
                    }
                }
            };
            let logout_chip = if model.online.logged_in() || model.online.expired() {
                tr_owned(lang, "登出".into(), "Sign out".into())
            } else {
                tr_owned(lang, "未登录".into(), "Signed out".into())
            };
            let mut rows = vec![
                action_row(tr(lang, "账号", "Account"), &account),
                bool_row(lang, tr(lang, "网易云音乐", "NetEase Music"), cfg.providers.netease.enabled),
                action_row(tr(lang, "登出", "Sign out"), &logout_chip),
                chips_row(
                    tr(lang, "音质", "Quality"),
                    &options.iter().map(|q| q.as_str()).collect::<Vec<_>>(),
                    quality,
                ),
                chips_row(
                    tr(lang, "下载转码", "Download format"),
                    &["original", "AAC 256k"],
                    if cfg.providers.netease.download.transcode == DownloadTranscode::Original { 0 } else { 1 },
                ),
                bool_row(lang, tr(lang, "下载入库", "Add downloads to library"), cfg.providers.netease.download.add_to_library),
                action_row(tr(lang, "隐私与免责声明", "Privacy & disclaimer"), tr(lang, "查看…", "View…")),
                action_row(tr(lang, "下载与缓存", "Downloads & cache"), "d"),
            ];
            if !model.online.observed_qualities.is_empty() {
                let extra: Vec<String> = model
                    .online
                    .observed_qualities
                    .iter()
                    .map(|q| q.as_str().to_string())
                    .collect();
                rows[3].hint = tr_owned(lang, format!("特殊档位：{}", extra.join(" / ")), format!("Special tiers: {}", extra.join(" / ")));
            } else {
                rows[3].hint = String::new();
            }
            rows
        }
        4 => {
            let mode = match cfg.playback.default_mode {
                Preset::Seq => 0,
                Preset::Rev => 1,
                Preset::Shuffle => 2,
                Preset::One => 3,
                Preset::All => 4,
            };
            let mut rows = vec![
                chips_row(
                    tr(lang, "默认模式", "Default mode"),
                    &[
                        tr(lang, "顺序", "Seq"),
                        tr(lang, "倒序", "Rev"),
                        tr(lang, "洗牌", "Shuffle"),
                        tr(lang, "单曲", "One"),
                        tr(lang, "列表", "All"),
                    ],
                    mode,
                ),
                slider_row(
                    tr(lang, "音量", "Volume"),
                    cfg.playback.volume as f32,
                    0.0,
                    100.0,
                    5.0,
                    format!("{}%", cfg.playback.volume),
                    4,
                    slider_hint(lang),
                ),
                bool_row(lang, tr(lang, "无缝衔接", "Gapless"), cfg.playback.gapless),
                bool_row(lang, tr(lang, "预载", "Preload"), cfg.playback.preload),
                bool_row(lang, tr(lang, "下一首预取", "Prefetch next"), cfg.playback.prefetch_next),
                chips_row(
                    "ReplayGain",
                    &["track", "album", "off"],
                    match cfg.playback.replaygain {
                        ReplayGain::Track => 0,
                        ReplayGain::Album => 1,
                        ReplayGain::Off => 2,
                    },
                ),
                chips_row(
                    tr(lang, "混排队列", "Mixed queue"),
                    &[tr(lang, "本地 + 在线", "Local + online"), tr(lang, "仅本地", "Local only")],
                    if cfg.playback.mix_queue { 0 } else { 1 },
                ),
                bool_row(lang, tr(lang, "恢复会话", "Restore session"), cfg.playback.resume),
            ];
            // Equalizer (P5b): appended at the end of the playback section so
            // rows 0..=7 stay stable. Row 8 enable · 9 preset · 10 preamp ·
            // 11..=20 the ten bands in EQ_BANDS_HZ order.
            let mut eq_toggle = bool_row(lang, tr(lang, "均衡器", "Equalizer"), cfg.audio.equalizer_enabled);
            eq_toggle.hint = tr(
                lang,
                "仅作用于 ymp 播放输出 · 默认关闭",
                "Applies only to ymp output · off by default",
            )
            .to_string();
            let preset_chips: &[&str] = if lang == Lang::Cn {
                &EQ_PRESET_LABELS_CN
            } else {
                &EQ_PRESET_LABELS_EN
            };
            // The visible preset always follows the actual bands, so a hand
            // edit that no longer matches a built-in curve shows `Custom` and
            // the chip index lines up with `EqualizerPreset::ALL` in apply_index.
            let preset_active = index_of(
                EqualizerPreset::ALL,
                &detect_preset(&cfg.audio.equalizer_bands_db),
            );
            let mut preset_row = chips_row(tr(lang, "预设", "Preset"), preset_chips, preset_active);
            preset_row.hint = tr(
                lang,
                "选择预设或手动调下方 10 段",
                "Pick a preset or tune the 10 bands below",
            )
            .to_string();
            rows.push(eq_toggle);
            rows.push(preset_row);
            rows.push(eq_db_slider(
                tr(lang, "前级增益", "Preamp"),
                cfg.audio.equalizer_preamp_db,
                tr(
                    lang,
                    "提升频段时可用前级避免削波",
                    "Lower preamp to avoid clipping when boosting",
                ),
            ));
            let band_hint = tr(
                lang,
                "10 段 · -12..+12 dB · 步进 1 dB",
                "10 bands · -12..+12 dB · 1 dB step",
            );
            for (index, hz) in EQ_BANDS_HZ.iter().enumerate() {
                let label = if *hz >= 1_000 {
                    format!("{} kHz", hz / 1_000)
                } else {
                    format!("{hz} Hz")
                };
                rows.push(eq_db_slider(
                    &label,
                    cfg.audio.equalizer_bands_db[index],
                    band_hint,
                ));
            }
            rows
        }
        5 => {
            let active = model.online.active_download_count();
            let failed = model.online.failed_download_count();
            let done = model.online.done_download_count();
            let queue_text = if active + failed + done == 0 {
                tr_owned(lang, "暂无下载任务".into(), "No downloads yet".into())
            } else {
                tr_owned(
                    lang,
                    format!("进行中 {active} · 失败 {failed} · 完成 {done}"),
                    format!("{active} active · {failed} failed · {done} done"),
                )
            };
            let cache_dir = if cfg.providers.netease.cache.directory.is_empty() {
                "~/Music/ymp/cache".to_string()
            } else {
                cfg.providers.netease.cache.directory.clone()
            };
            let dl_dir = if cfg.providers.netease.download.directory.is_empty() {
                "~/Music/ymp/downloads".to_string()
            } else {
                cfg.providers.netease.download.directory.clone()
            };
            vec![
                chips_row(
                    tr(lang, "缓存上限", "Cache limit"),
                    &["1 GB", "2 GB", "5 GB"],
                    index_of(&CACHE_GB, &(cfg.providers.netease.cache.max_size_mb / 1024)),
                ),
                chips_row(
                    tr(lang, "保留天数", "Keep days"),
                    &["7", "30", "90"],
                    index_of(&CACHE_DAYS, &cfg.providers.netease.cache.max_age_days),
                ),
                bool_row(lang, tr(lang, "启动清孤儿", "Clean orphans on start"), cfg.providers.netease.cache.clean_on_startup),
                action_row(tr(lang, "清理在线缓存", "Clean online cache"), tr(lang, "清理…", "Clean…")),
                info_row(tr(lang, "下载队列", "Downloads"), &queue_text),
                action_row(tr(lang, "重试失败项", "Retry failed"), tr(lang, "重试", "Retry")),
                action_row(tr(lang, "清理下载", "Clean downloads"), tr(lang, "清理…", "Clean…")),
                action_row(tr(lang, "打开缓存目录", "Open cache folder"), &cache_dir),
                action_row(tr(lang, "打开下载目录", "Open downloads folder"), &dl_dir),
            ]
        }
        _ => Vec::new(),
    }
}

/// Number of selectable rows in a section (keymap section lists groups).
pub fn row_count(model: &Model, section: usize) -> usize {
    if section == 6 {
        super::help::build(model).len()
    } else {
        rows(model, section).len()
    }
}

pub fn select_section(model: &mut Model, section: usize) {
    model.settings.section = section.min(SECTION_COUNT - 1);
    model.settings.row = 0;
    model.settings.scroll = 0;
    model.settings.pulse_at = Some(std::time::Instant::now());
    model.mark_dirty();
}

pub fn move_row(model: &mut Model, delta: i32) {
    let count = row_count(model, model.settings.section) as i64;
    if count <= 0 {
        return;
    }
    let next = (model.settings.row as i64 + delta as i64).clamp(0, count - 1);
    model.settings.row = next as usize;
    model.settings.pulse_at = Some(std::time::Instant::now());
    model.mark_dirty();
}

/// Select a chip index on a chips row (mouse click).
pub fn select_chip(model: &mut Model, section: usize, row: usize, index: usize) -> SettingsCommand {
    if section == 6 {
        return SettingsCommand::None;
    }
    let defs = rows(model, section);
    let Some(def) = defs.get(row) else {
        return SettingsCommand::None;
    };
    if def.kind != RowKind::Chips || index >= def.chips.len() {
        return activate(model);
    }
    apply_index(model, section, row, index)
}

/// `Enter` / click on the selected row.
pub fn activate(model: &mut Model) -> SettingsCommand {
    let section = model.settings.section;
    let row = model.settings.row;
    if section == 6 {
        return SettingsCommand::None;
    }
    // Appearance › 背景预览: Enter/Space enters the backdrop-only preview for
    // the chosen slot instead of cycling the slot chips.
    if section == 0 && row == 15 {
        let slot = model.settings.preview_slot.min(1);
        preview_enter(model, slot, false, Instant::now());
        return SettingsCommand::None;
    }
    let defs = rows(model, section);
    let Some(def) = defs.get(row) else {
        return SettingsCommand::None;
    };
    match def.kind {
        RowKind::Chips => {
            if def.chips.len() <= 1 {
                return apply_index(model, section, row, 0);
            }
            let next = (def.active + 1) % def.chips.len();
            apply_index(model, section, row, next)
        }
        RowKind::Action => run_action_row(model, section, row),
        RowKind::Info | RowKind::Slider => SettingsCommand::None,
    }
}

/// `h` / `l` / chip click: move the active chip by `delta` on chips rows, or
/// run the action row on either direction.
pub fn adjust(model: &mut Model, dir: i32) -> SettingsCommand {
    let section = model.settings.section;
    let row = model.settings.row;
    if section == 6 {
        return SettingsCommand::None;
    }
    let defs = rows(model, section);
    let Some(def) = defs.get(row) else {
        return SettingsCommand::None;
    };
    match def.kind {
        RowKind::Chips => {
            if def.chips.len() <= 1 {
                return SettingsCommand::None;
            }
            let len = def.chips.len() as i32;
            let next = ((def.active as i32 + dir).rem_euclid(len)) as usize;
            apply_index(model, section, row, next)
        }
        RowKind::Action => run_action_row(model, section, row),
        RowKind::Info => SettingsCommand::None,
        RowKind::Slider => step_slider(model, section, row, if dir < 0 { -1 } else { 1 }),
    }
}

/// Static slider binding for one option row: (config key, min, max, step).
fn slider_spec(section: usize, row: usize) -> Option<(&'static str, f32, f32, f32)> {
    match (section, row) {
        (0, 7) => Some(("graphics.background_dim_normal", 0.0, 100.0, 5.0)),
        (0, 8) => Some(("graphics.background_dim_stage", 0.0, 100.0, 5.0)),
        (0, 9) => Some(("graphics.background_normal_scale", 0.1, 10.0, 0.05)),
        (0, 10) => Some(("graphics.background_stage_scale", 0.1, 10.0, 0.05)),
        (0, 11) => Some(("graphics.background_normal_x", -100.0, 100.0, 5.0)),
        (0, 12) => Some(("graphics.background_stage_x", -100.0, 100.0, 5.0)),
        (0, 13) => Some(("graphics.background_normal_y", -100.0, 100.0, 5.0)),
        (0, 14) => Some(("graphics.background_stage_y", -100.0, 100.0, 5.0)),
        (4, 1) => Some(("playback.volume", 0.0, 100.0, 5.0)),
        (4, 10) => Some(("audio.equalizer_preamp_db", EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB, 1.0)),
        (4, row) if (11..=20).contains(&row) => {
            Some((EQ_BAND_KEYS[row - 11], EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB, 1.0))
        }
        _ => None,
    }
}

fn slider_current(model: &Model, key: &str) -> f32 {
    if let Some(band) = EQ_BAND_KEYS.iter().position(|k| *k == key) {
        return model.cfg.audio.equalizer_bands_db[band];
    }
    match key {
        "graphics.background_dim_normal" => model.cfg.graphics.background_dim_normal as f32,
        "graphics.background_dim_stage" => model.cfg.graphics.background_dim_stage as f32,
        "graphics.background_normal_scale" => model.cfg.graphics.background_normal_scale,
        "graphics.background_stage_scale" => model.cfg.graphics.background_stage_scale,
        "graphics.background_normal_x" => model.cfg.graphics.background_normal_x,
        "graphics.background_stage_x" => model.cfg.graphics.background_stage_x,
        "graphics.background_normal_y" => model.cfg.graphics.background_normal_y,
        "graphics.background_stage_y" => model.cfg.graphics.background_stage_y,
        "playback.volume" => model.cfg.playback.volume as f32,
        "audio.equalizer_preamp_db" => model.cfg.audio.equalizer_preamp_db,
        _ => 0.0,
    }
}

fn slider_store(model: &mut Model, key: &str, value: f32) {
    // Equalizer bands step in 1 dB; any band edit re-detects the preset so a
    // hand-tuned curve becomes `custom` and matching one shows the preset.
    if let Some(band) = EQ_BAND_KEYS.iter().position(|k| *k == key) {
        let gain = slider_snap(value, EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB, 1.0);
        model.cfg.audio.equalizer_bands_db[band] = gain;
        model.cfg.audio.equalizer_preset = detect_preset(&model.cfg.audio.equalizer_bands_db);
        return;
    }
    match key {
        "audio.equalizer_preamp_db" => {
            model.cfg.audio.equalizer_preamp_db =
                slider_snap(value, EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB, 1.0);
        }
        "graphics.background_dim_normal" => {
            model.cfg.graphics.background_dim_normal = value.round().clamp(0.0, 100.0) as u8;
        }
        "graphics.background_dim_stage" => {
            model.cfg.graphics.background_dim_stage = value.round().clamp(0.0, 100.0) as u8;
        }
        "graphics.background_normal_scale" => {
            model.cfg.graphics.background_normal_scale = value.clamp(0.1, 10.0);
        }
        "graphics.background_stage_scale" => {
            model.cfg.graphics.background_stage_scale = value.clamp(0.1, 10.0);
        }
        "graphics.background_normal_x" => {
            model.cfg.graphics.background_normal_x = value.clamp(-100.0, 100.0);
        }
        "graphics.background_stage_x" => {
            model.cfg.graphics.background_stage_x = value.clamp(-100.0, 100.0);
        }
        "graphics.background_normal_y" => {
            model.cfg.graphics.background_normal_y = value.clamp(-100.0, 100.0);
        }
        "graphics.background_stage_y" => {
            model.cfg.graphics.background_stage_y = value.clamp(-100.0, 100.0);
        }
        "playback.volume" => {
            model.cfg.playback.volume = value.round().clamp(0.0, 100.0) as u8;
        }
        _ => {}
    }
}

fn slider_command(model: &Model, key: &str) -> SettingsCommand {
    if key == "playback.volume" {
        SettingsCommand::Volume(model.cfg.playback.volume)
    } else if key.starts_with("graphics.background_") {
        SettingsCommand::Background
    } else if key == "audio.equalizer_preamp_db" || EQ_BAND_KEYS.contains(&key) {
        // Equalizer sliders never trigger the background / kitty_z path.
        SettingsCommand::Equalizer
    } else {
        SettingsCommand::None
    }
}

fn step_slider(model: &mut Model, section: usize, row: usize, dir: i32) -> SettingsCommand {
    let Some((key, min, max, step)) = slider_spec(section, row) else {
        return SettingsCommand::None;
    };
    let current = slider_current(model, key);
    let snapped = slider_snap(current, min, max, step);
    let next = slider_snap(snapped + if dir < 0 { -step } else { step }, min, max, step);
    if (next - current).abs() < 1e-5 {
        return SettingsCommand::None;
    }
    slider_store(model, key, next);
    model.settings.pulse_at = Some(Instant::now());
    model.mark_dirty();
    slider_command(model, key)
}

/// Set a slider row from a 0.0..=1.0 track ratio (mouse click / drag preview).
/// Updates `model.cfg` only and returns true when the stored value changed; the
/// caller commits the write / RPC through [`slider_commit`] on mouse release.
pub fn slider_set_ratio(model: &mut Model, section: usize, row: usize, ratio: f32) -> bool {
    let Some((key, min, max, step)) = slider_spec(section, row) else {
        return false;
    };
    let ratio = ratio.clamp(0.0, 1.0);
    let value = slider_snap(min + (max - min) * ratio, min, max, step);
    let before = slider_current(model, key);
    slider_store(model, key, value);
    let changed = (slider_current(model, key) - before).abs() > 1e-5;
    if changed {
        model.settings.pulse_at = Some(Instant::now());
    }
    changed
}

/// Persisted command for a slider row's current value (used after a mouse drag
/// or click commits on release).
pub fn slider_commit(model: &Model, section: usize, row: usize) -> SettingsCommand {
    let Some((key, ..)) = slider_spec(section, row) else {
        return SettingsCommand::None;
    };
    slider_command(model, key)
}

/// Cycle spectrum style from anywhere in the settings page (`z` / `b`).
pub fn cycle_spectrum_style(model: &mut Model, dir: i32) -> SettingsCommand {
    let all = crate::config::SpectrumStyle::ALL;
    let current = index_of(all, &model.cfg.graphics.spectrum_style) as i32;
    let next = (current + dir).rem_euclid(all.len() as i32) as usize;
    model.cfg.graphics.spectrum_style = all[next];
    model.settings.pulse_at = Some(std::time::Instant::now());
    model.mark_dirty();
    SettingsCommand::Write("graphics.spectrum_style", model.cfg.graphics.spectrum_style.as_str().into())
}

fn run_action_row(model: &mut Model, section: usize, row: usize) -> SettingsCommand {
    let lang = model.lang;
    match (section, row) {
        (3, 0) => SettingsCommand::OpenLogin,
        (3, 2) => {
            if model.online.logged_in() || model.online.expired() {
                SettingsCommand::OnlineLogout
            } else {
                SettingsCommand::Toast(tr_owned(lang, "当前未登录".to_string(), "Not signed in".to_string()))
            }
        }
        (0, 3) => SettingsCommand::OpenBgLibrary(BG_SLOT_NORMAL),
        (0, 5) => SettingsCommand::OpenBgLibrary(BG_SLOT_STAGE),
        (3, 6) => SettingsCommand::Privacy,
        (3, 7) => SettingsCommand::OpenDownloads,
        (5, 3) => SettingsCommand::Confirm(ConfirmAction::CleanCache),
        (5, 5) => SettingsCommand::OnlineRetryDownloads,
        (5, 6) => SettingsCommand::Confirm(ConfirmAction::CleanDownloads),
        (5, 7) => {
            let dir = if model.cfg.providers.netease.cache.directory.is_empty() {
                "~/Music/ymp/cache".to_string()
            } else {
                model.cfg.providers.netease.cache.directory.clone()
            };
            SettingsCommand::Toast(tr_owned(lang, format!("缓存目录：{dir}"), format!("Cache folder: {dir}")))
        }
        (5, 8) => {
            let dir = if model.cfg.providers.netease.download.directory.is_empty() {
                "~/Music/ymp/downloads".to_string()
            } else {
                model.cfg.providers.netease.download.directory.clone()
            };
            SettingsCommand::Toast(tr_owned(lang, format!("下载目录：{dir}"), format!("Downloads folder: {dir}")))
        }
        _ => SettingsCommand::None,
    }
}

fn apply_index(model: &mut Model, section: usize, row: usize, index: usize) -> SettingsCommand {
    let lang = model.lang;
    model.settings.pulse_at = Some(std::time::Instant::now());
    model.mark_dirty();
    match (section, row) {
        // ---- appearance --------------------------------------------------
        (0, 0) => {
            let name = THEMES[index.min(THEMES.len() - 1)];
            model.cfg.theme = name.to_string();
            SettingsCommand::Theme(name.to_string())
        }
        (0, 1) => {
            let lang = if index == 0 { Lang::Cn } else { Lang::En };
            model.cfg.lang = lang;
            model.lang = lang;
            SettingsCommand::Lang(lang)
        }
        (0, 2) => {
            let all = [
                BackgroundNormal::Yun,
                BackgroundNormal::Shan,
                BackgroundNormal::Xing,
                BackgroundNormal::None,
            ];
            model.cfg.graphics.background_normal = all[index.min(3)];
            // Picking a preset clears the slot's custom image so the two
            // never fight; the other slot is untouched.
            model.cfg.graphics.background_normal_image.clear();
            SettingsCommand::Background
        }
        (0, 4) => {
            let all = [
                BackgroundStage::Spot,
                BackgroundStage::Aurora,
                BackgroundStage::Star,
                BackgroundStage::None,
            ];
            model.cfg.graphics.background_stage = all[index.min(3)];
            model.cfg.graphics.background_stage_image.clear();
            SettingsCommand::Background
        }
        (0, 6) => {
            // Fit chips apply to both custom slots and the legacy explicit
            // theme background image; presets stay canvas-baked cover.
            let fit = FITS[index.min(3)];
            model.cfg.graphics.background_fit = fit;
            model.cfg.graphics.background_normal_fit = fit;
            model.cfg.graphics.background_stage_fit = fit;
            if let Some(background) = model.background.as_mut() {
                background.fit = fit;
            }
            SettingsCommand::Background
        }
        (0, 15) => {
            // Preview row chips pick which slot the backdrop-only preview
            // shows; Enter / press-and-hold enters the preview itself.
            model.settings.preview_slot = index.min(1);
            SettingsCommand::None
        }
        (0, 16) => {
            let mode = [AnimationMode::Full, AnimationMode::Lite, AnimationMode::Off][index.min(2)];
            model.cfg.ui.animations = mode;
            model
                .anim
                .set_enabled(model.cfg.ui.effective_animations() != AnimationMode::Off);
            SettingsCommand::Write("ui.animations", mode.as_str().into())
        }
        (0, 17) => {
            let style = [ProgressStyle::Scale, ProgressStyle::Bar, ProgressStyle::Minimal][index.min(2)];
            model.cfg.ui.progress_style = style;
            SettingsCommand::Write("ui.progress_style", style.as_str().into())
        }
        (0, 18) => {
            let format = [TimeFormat::Auto, TimeFormat::MmSs, TimeFormat::HhMmSs][index.min(2)];
            model.cfg.ui.time_format = format;
            SettingsCommand::Write("ui.time_format", format.as_str().into())
        }
        (0, 19) => {
            model.cfg.ui.mouse = index == 0;
            SettingsCommand::Write("ui.mouse", model.cfg.ui.mouse.into())
        }
        (0, 20) => {
            model.cfg.ui.show_help_hints = index == 0;
            SettingsCommand::Write("ui.show_help_hints", model.cfg.ui.show_help_hints.into())
        }
        // ---- lyrics ------------------------------------------------------
        (1, 0) => {
            model.cfg.lyrics.word_lyrics = index == 0;
            SettingsCommand::Write("lyrics.word_lyrics", model.cfg.lyrics.word_lyrics.into())
        }
        (1, 1) => {
            model.cfg.lyrics.translation = index == 0;
            SettingsCommand::Write("lyrics.translation", model.cfg.lyrics.translation.into())
        }
        (1, 2) => {
            let size = LyricFontSize::ALL[index.min(LyricFontSize::ALL.len() - 1)];
            model.cfg.lyrics.font_size = size;
            SettingsCommand::Write("lyrics.font_size", size.as_str().into())
        }
        (1, 3) => {
            model.cfg.lyrics.offset_ms = [-50, 0, 50][index.min(2)];
            let offset = model.cfg.lyrics.offset_ms;
            let lyrics = model.lyrics.clone().with_user_offset(offset);
            model.lyrics = lyrics;
            SettingsCommand::Write("lyrics.offset_ms", offset.into())
        }
        (1, 4) => {
            model.cfg.ui.lyrics_follow = index == 0;
            model.lyric_follow = index == 0;
            SettingsCommand::Write("ui.lyrics_follow", model.cfg.ui.lyrics_follow.into())
        }
        (1, 5) => {
            model.cfg.lyrics.lyric_frame_divisor = (index + 1) as u8;
            SettingsCommand::Write("lyrics.lyric_frame_divisor", model.cfg.lyrics.lyric_frame_divisor.into())
        }
        (1, 6) => {
            model.cfg.lyrics.enabled = index == 0;
            model.show_lyrics = model.cfg.lyrics.enabled;
            SettingsCommand::Write("lyrics.enabled", model.cfg.lyrics.enabled.into())
        }
        // ---- spectrum ----------------------------------------------------
        (2, 0) => {
            let all = crate::config::SpectrumStyle::ALL;
            model.cfg.graphics.spectrum_style = all[index.min(all.len() - 1)];
            SettingsCommand::Write("graphics.spectrum_style", model.cfg.graphics.spectrum_style.as_str().into())
        }
        (2, 1) => {
            model.cfg.graphics.spectrum_bands = BANDS[index.min(BANDS.len() - 1)];
            model.spectrum.resize(model.cfg.graphics.spectrum_bands as usize);
            SettingsCommand::Write("graphics.spectrum_bands", model.cfg.graphics.spectrum_bands.into())
        }
        (2, 2) => {
            model.cfg.graphics.spectrum_rows = ROWS[index.min(ROWS.len() - 1)];
            SettingsCommand::Write("graphics.spectrum_rows", model.cfg.graphics.spectrum_rows.into())
        }
        (2, 3) => {
            model.cfg.graphics.spectrum_smoothing = SMOOTH[index.min(SMOOTH.len() - 1)];
            model.spectrum.smoothing = model.cfg.graphics.spectrum_smoothing;
            SettingsCommand::Write("graphics.spectrum_smoothing", model.cfg.graphics.spectrum_smoothing.into())
        }
        (2, 4) => {
            model.cfg.graphics.spectrum_peaks = index == 0;
            SettingsCommand::Write("graphics.spectrum_peaks", model.cfg.graphics.spectrum_peaks.into())
        }
        (2, 5) => {
            model.cfg.graphics.spectrum_mirror = index == 0;
            SettingsCommand::Write("graphics.spectrum_mirror", model.cfg.graphics.spectrum_mirror.into())
        }
        (2, 6) => {
            model.cfg.graphics.spectrum_fps = FPS[index.min(FPS.len() - 1)];
            SettingsCommand::Write("graphics.spectrum_fps", model.cfg.graphics.spectrum_fps.into())
        }
        (2, 7) => {
            model.cfg.graphics.spectrum = index == 0;
            model.show_spectrum = model.cfg.graphics.spectrum;
            SettingsCommand::Write("graphics.spectrum", model.cfg.graphics.spectrum.into())
        }
        // ---- online ------------------------------------------------------
        (3, 1) => {
            let enabled = index == 0;
            model.cfg.providers.netease.enabled = enabled;
            SettingsCommand::OnlineSetEnabled(enabled)
        }
        (3, 3) => {
            let options = model.online.quality_options(model.cfg.providers.netease.quality);
            let q = options.get(index).copied().unwrap_or(OnlineQuality::Hires);
            if let Some(cfg_q) = NeteaseQuality::parse(q.as_str()) {
                model.cfg.providers.netease.quality = cfg_q;
            }
            SettingsCommand::OnlineSetQuality(q)
        }
        (3, 4) => {
            if index == 1 {
                // AAC 256k is a P1 placeholder: keep original and say so.
                model.cfg.providers.netease.download.transcode = DownloadTranscode::Original;
                return SettingsCommand::Toast(tr_owned(
                    lang,
                    "AAC 256k 转码暂未支持 · 保持原始格式".to_string(),
                    "AAC 256k is not supported yet · keeping original format".to_string(),
                ));
            }
            model.cfg.providers.netease.download.transcode = DownloadTranscode::Original;
            SettingsCommand::Write("providers.netease.download.transcode", DownloadTranscode::Original.as_str().into())
        }
        (3, 5) => {
            model.cfg.providers.netease.download.add_to_library = index == 0;
            SettingsCommand::Write("providers.netease.download.add_to_library", model.cfg.providers.netease.download.add_to_library.into())
        }
        // ---- playback ----------------------------------------------------
        (4, 0) => {
            let preset = [Preset::Seq, Preset::Rev, Preset::Shuffle, Preset::One, Preset::All][index.min(4)];
            model.cfg.playback.default_mode = preset;
            SettingsCommand::Write("playback.default_mode", preset.as_str().into())
        }
        (4, 2) => {
            model.cfg.playback.gapless = index == 0;
            SettingsCommand::Write("playback.gapless", model.cfg.playback.gapless.into())
        }
        (4, 3) => {
            model.cfg.playback.preload = index == 0;
            SettingsCommand::Write("playback.preload", model.cfg.playback.preload.into())
        }
        (4, 4) => {
            model.cfg.playback.prefetch_next = index == 0;
            SettingsCommand::Write("playback.prefetch_next", model.cfg.playback.prefetch_next.into())
        }
        (4, 5) => {
            let rg = [ReplayGain::Track, ReplayGain::Album, ReplayGain::Off][index.min(2)];
            model.cfg.playback.replaygain = rg;
            SettingsCommand::Write("playback.replaygain", rg.as_str().into())
        }
        (4, 6) => {
            model.cfg.playback.mix_queue = index == 0;
            SettingsCommand::Write("playback.mix_queue", model.cfg.playback.mix_queue.into())
        }
        (4, 7) => {
            model.cfg.playback.resume = index == 0;
            SettingsCommand::Write("playback.resume", model.cfg.playback.resume.into())
        }
        (4, 8) => {
            model.cfg.audio.equalizer_enabled = index == 0;
            SettingsCommand::Equalizer
        }
        (4, 9) => {
            // Chip index maps 1:1 onto EqualizerPreset::ALL (the same order the
            // row's active index is detected from); built-in curves replace the
            // ten bands, `custom` keeps the current bands.
            let all = EqualizerPreset::ALL;
            let preset = all[index.min(all.len() - 1)];
            model.cfg.audio.equalizer_preset = preset;
            if let Some(bands) = preset_bands(preset) {
                model.cfg.audio.equalizer_bands_db = bands;
            }
            SettingsCommand::Equalizer
        }
        // ---- cache -------------------------------------------------------
        (5, 0) => {
            let mb = CACHE_GB[index.min(CACHE_GB.len() - 1)] * 1024;
            model.cfg.providers.netease.cache.max_size_mb = mb;
            SettingsCommand::Write("providers.netease.cache.max_size_mb", mb.into())
        }
        (5, 1) => {
            let days = CACHE_DAYS[index.min(CACHE_DAYS.len() - 1)];
            model.cfg.providers.netease.cache.max_age_days = days;
            SettingsCommand::Write("providers.netease.cache.max_age_days", days.into())
        }
        (5, 2) => {
            model.cfg.providers.netease.cache.clean_on_startup = index == 0;
            SettingsCommand::Write("providers.netease.cache.clean_on_startup", model.cfg.providers.netease.cache.clean_on_startup.into())
        }
        _ => SettingsCommand::None,
    }
}

/// Index of a font-size step inside `LyricFontSize::ALL`.
fn font_size_index(size: LyricFontSize) -> usize {
    index_of(LyricFontSize::ALL, &size)
}

/// Short bilingual label for one font-size step (sheet and settings chips).
pub fn font_size_label(lang: Lang, size: LyricFontSize) -> &'static str {
    match (size, lang) {
        (LyricFontSize::Small, Lang::Cn) => "小",
        (LyricFontSize::Small, Lang::En) => "Small",
        (LyricFontSize::Medium, Lang::Cn) => "中",
        (LyricFontSize::Medium, Lang::En) => "Medium",
        (LyricFontSize::Large, Lang::Cn) => "大",
        (LyricFontSize::Large, Lang::En) => "Large",
    }
}

/// Row indices of the lyrics options sheet (7 rows, fixed order).
pub const LYRICS_SHEET_ROWS: usize = 7;

/// Short option name for the lyrics options sheet (same source of truth).
/// Row order: word-by-word, translation, font size, offset, follow lyrics,
/// frame divisor, show lyrics.
pub fn lyrics_sheet_items(model: &Model) -> Vec<(String, String)> {
    let lang = model.lang;
    let cfg = &model.cfg;
    let on = |v: bool| tr(lang, if v { "开" } else { "关" }, if v { "On" } else { "Off" }).to_string();
    vec![
        (tr(lang, "逐字歌词", "Word-by-word").to_string(), on(cfg.lyrics.word_lyrics)),
        (tr(lang, "翻译", "Translation").to_string(), on(cfg.lyrics.translation)),
        (
            tr(lang, "字号", "Font size").to_string(),
            font_size_label(lang, cfg.lyrics.font_size).to_string(),
        ),
        (tr(lang, "歌词偏移", "Offset").to_string(), format!("{} ms", cfg.lyrics.offset_ms)),
        (tr(lang, "跟随歌词", "Follow lyrics").to_string(), on(cfg.ui.lyrics_follow)),
        (tr(lang, "帧率分频", "Frame divisor").to_string(), format!("{}", cfg.lyrics.lyric_frame_divisor)),
        (tr(lang, "显示歌词", "Show lyrics").to_string(), on(cfg.lyrics.enabled)),
    ]
}

/// Apply one lyrics-option row change from the sheet. Returns the config write.
/// Row order matches `lyrics_sheet_items`:
/// 0 word-by-word, 1 translation, 2 font size, 3 offset, 4 follow lyrics,
/// 5 frame divisor, 6 show lyrics. `dir` follows the sheet convention:
/// 0 advances (Enter / l), -1 steps back (h), +1 forward (l).
pub fn lyrics_sheet_adjust(model: &mut Model, row: usize, dir: i32) -> SettingsCommand {
    let step = if dir == 0 { 1 } else { dir };
    match row {
        0 => {
            model.cfg.lyrics.word_lyrics = !model.cfg.lyrics.word_lyrics;
            SettingsCommand::Write("lyrics.word_lyrics", model.cfg.lyrics.word_lyrics.into())
        }
        1 => {
            model.cfg.lyrics.translation = !model.cfg.lyrics.translation;
            SettingsCommand::Write("lyrics.translation", model.cfg.lyrics.translation.into())
        }
        2 => {
            let len = LyricFontSize::ALL.len() as i32;
            let current = font_size_index(model.cfg.lyrics.font_size) as i32;
            let next = (current + step).rem_euclid(len) as usize;
            let size = LyricFontSize::ALL[next];
            model.cfg.lyrics.font_size = size;
            SettingsCommand::Write("lyrics.font_size", size.as_str().into())
        }
        3 => {
            let steps = [-50, 0, 50];
            let current = index_of(&steps, &model.cfg.lyrics.offset_ms.clamp(-50, 50)) as i32;
            let next = (current + step).rem_euclid(3) as usize;
            model.cfg.lyrics.offset_ms = steps[next];
            model.lyrics = model.lyrics.clone().with_user_offset(model.cfg.lyrics.offset_ms);
            SettingsCommand::Write("lyrics.offset_ms", model.cfg.lyrics.offset_ms.into())
        }
        4 => {
            model.cfg.ui.lyrics_follow = !model.cfg.ui.lyrics_follow;
            model.lyric_follow = model.cfg.ui.lyrics_follow;
            SettingsCommand::Write("ui.lyrics_follow", model.cfg.ui.lyrics_follow.into())
        }
        5 => {
            let current = model.cfg.lyrics.lyric_frame_divisor.clamp(1, 3) as i32 - 1;
            let next = ((current + step).rem_euclid(3) + 1) as u8;
            model.cfg.lyrics.lyric_frame_divisor = next;
            SettingsCommand::Write("lyrics.lyric_frame_divisor", next.into())
        }
        6 => {
            model.cfg.lyrics.enabled = !model.cfg.lyrics.enabled;
            model.show_lyrics = model.cfg.lyrics.enabled;
            SettingsCommand::Write("lyrics.enabled", model.cfg.lyrics.enabled.into())
        }
        _ => SettingsCommand::None,
    }
}

/// Spectrum options sheet rows: `(label, value)`.
pub fn spectrum_sheet_items(model: &Model) -> Vec<(String, String)> {
    let lang = model.lang;
    let cfg = &model.cfg;
    let on = |v: bool| tr(lang, if v { "开" } else { "关" }, if v { "On" } else { "Off" }).to_string();
    vec![
        (tr(lang, "样式", "Style").to_string(), format!("{}  {} / 8", cfg.graphics.spectrum_style.as_str(), index_of(crate::config::SpectrumStyle::ALL, &cfg.graphics.spectrum_style) + 1)),
        (tr(lang, "频段", "Bands").to_string(), format!("{}", cfg.graphics.spectrum_bands)),
        (tr(lang, "行数", "Rows").to_string(), format!("{}", cfg.graphics.spectrum_rows)),
        (tr(lang, "平滑", "Smoothing").to_string(), format!("{}", cfg.graphics.spectrum_smoothing)),
        (tr(lang, "峰值帽", "Peak caps").to_string(), on(cfg.graphics.spectrum_peaks)),
        (tr(lang, "镜像", "Mirror").to_string(), on(cfg.graphics.spectrum_mirror)),
        (tr(lang, "帧率", "Frame rate").to_string(), format!("{} fps", cfg.graphics.spectrum_fps)),
        (tr(lang, "启用", "Enabled").to_string(), on(cfg.graphics.spectrum)),
    ]
}

/// Change one spectrum-option row from the sheet (`h/l/Enter`, `z` cycles style).
pub fn spectrum_sheet_adjust(model: &mut Model, row: usize, dir: i32) -> SettingsCommand {
    model.mark_dirty();
    let step = if dir == 0 { 1 } else { dir };
    let lang = model.lang;
    match row {
        0 => cycle_spectrum_style(model, step),
        1 => {
            let cur = index_of(&BANDS, &model.cfg.graphics.spectrum_bands) as i32;
            let next = (cur + step).rem_euclid(BANDS.len() as i32) as usize;
            model.cfg.graphics.spectrum_bands = BANDS[next];
            model.spectrum.resize(BANDS[next] as usize);
            SettingsCommand::Write("graphics.spectrum_bands", BANDS[next].into())
        }
        2 => {
            let cur = index_of(&ROWS, &model.cfg.graphics.spectrum_rows) as i32;
            let next = (cur + step).rem_euclid(ROWS.len() as i32) as usize;
            model.cfg.graphics.spectrum_rows = ROWS[next];
            SettingsCommand::Write("graphics.spectrum_rows", ROWS[next].into())
        }
        3 => {
            let cur = index_of(&SMOOTH, &model.cfg.graphics.spectrum_smoothing) as i32;
            let next = (cur + step).rem_euclid(SMOOTH.len() as i32) as usize;
            model.cfg.graphics.spectrum_smoothing = SMOOTH[next];
            model.spectrum.smoothing = SMOOTH[next];
            SettingsCommand::Write("graphics.spectrum_smoothing", SMOOTH[next].into())
        }
        4 => {
            model.cfg.graphics.spectrum_peaks = !model.cfg.graphics.spectrum_peaks;
            SettingsCommand::Write("graphics.spectrum_peaks", model.cfg.graphics.spectrum_peaks.into())
        }
        5 => {
            model.cfg.graphics.spectrum_mirror = !model.cfg.graphics.spectrum_mirror;
            SettingsCommand::Write("graphics.spectrum_mirror", model.cfg.graphics.spectrum_mirror.into())
        }
        6 => {
            let cur = index_of(&FPS, &model.cfg.graphics.spectrum_fps) as i32;
            let next = (cur + step).rem_euclid(FPS.len() as i32) as usize;
            model.cfg.graphics.spectrum_fps = FPS[next];
            SettingsCommand::Write("graphics.spectrum_fps", FPS[next].into())
        }
        7 => {
            model.cfg.graphics.spectrum = !model.cfg.graphics.spectrum;
            model.show_spectrum = model.cfg.graphics.spectrum;
            SettingsCommand::Write("graphics.spectrum", model.cfg.graphics.spectrum.into())
        }
        _ => {
            let _ = lang;
            SettingsCommand::None
        }
    }
}

/// Preview pulse intensity 0..=1 (0 when motion is off or expired).
pub fn pulse(model: &Model, now: std::time::Instant) -> f32 {
    if !model.anim.enabled {
        return 0.0;
    }
    match model.settings.pulse_at {
        Some(start) => {
            let elapsed = now.saturating_duration_since(start).as_secs_f32();
            if elapsed >= 0.22 {
                0.0
            } else {
                1.0 - elapsed / 0.22
            }
        }
        None => 0.0,
    }
}

// ---------------------------------------------------------------------------
// Custom background slots: library, upload naming, rename, delete and preview
// ---------------------------------------------------------------------------

/// Split a background file name into (stem, extension), preserving the
/// extension's original case so renaming `city.PNG` does not silently turn it
/// into `city.png` (or collide with itself on a case-insensitive volume).
fn split_image_name(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((stem, ext)) => (stem.to_string(), ext.to_string()),
        None => (name.to_string(), "png".to_string()),
    }
}

/// Clean a source file stem into a valid default name (drops separators and
/// control characters, trims dots/spaces, caps at [`BG_NAME_MAX`]).
pub fn sanitize_bg_stem(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= BG_NAME_MAX {
            break;
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "background".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Validate a typed background name (stem without extension).
pub fn check_bg_stem(raw: &str) -> Result<String, BgNameError> {
    let stem = raw.trim();
    if stem.is_empty() {
        return Err(BgNameError::Empty);
    }
    if stem.chars().count() > BG_NAME_MAX {
        return Err(BgNameError::TooLong);
    }
    if stem == "." || stem == ".." || stem.starts_with('.') || stem.ends_with('.') {
        return Err(BgNameError::InvalidChars);
    }
    if stem
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(BgNameError::InvalidChars);
    }
    Ok(stem.to_string())
}

pub fn bg_name_error_text(lang: Lang, error: BgNameError) -> String {
    match error {
        BgNameError::Empty => {
            tr_owned(lang, "名称不能为空".to_string(), "Name cannot be empty".to_string())
        }
        BgNameError::TooLong => tr_owned(
            lang,
            format!("名称最多 {BG_NAME_MAX} 个字符"),
            format!("Name can be at most {BG_NAME_MAX} characters"),
        ),
        BgNameError::InvalidChars => tr_owned(
            lang,
            "名称不能包含 / \\ : * ? \" < > | 或控制字符".to_string(),
            "Name cannot contain / \\ : * ? \" < > | or control characters".to_string(),
        ),
    }
}

/// File name the naming modal will produce (validated stem + fixed extension).
pub fn bg_name_target(model: &Model) -> Result<String, BgNameError> {
    let Some(state) = model.settings.bg_name.as_ref() else {
        return Err(BgNameError::Empty);
    };
    let stem = check_bg_stem(&state.text.text)?;
    Ok(format!("{stem}.{}", state.ext()))
}

pub fn slot_image_name<'a>(model: &'a Model, slot: usize) -> &'a str {
    if slot == BG_SLOT_STAGE {
        &model.cfg.graphics.background_stage_image
    } else {
        &model.cfg.graphics.background_normal_image
    }
}

pub fn set_slot_image_name(model: &mut Model, slot: usize, name: &str) {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_image = name.to_string();
    } else {
        model.cfg.graphics.background_normal_image = name.to_string();
    }
}

pub fn slot_fit(model: &Model, slot: usize) -> BackgroundFit {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_fit
    } else {
        model.cfg.graphics.background_normal_fit
    }
}

pub fn set_slot_fit(model: &mut Model, slot: usize, fit: BackgroundFit) {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_fit = fit;
    } else {
        model.cfg.graphics.background_normal_fit = fit;
    }
}

pub fn slot_scale(model: &Model, slot: usize) -> f32 {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_scale
    } else {
        model.cfg.graphics.background_normal_scale
    }
}

pub fn set_slot_scale(model: &mut Model, slot: usize, scale: f32) {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_scale = scale;
    } else {
        model.cfg.graphics.background_normal_scale = scale;
    }
}

pub fn slot_x(model: &Model, slot: usize) -> f32 {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_x
    } else {
        model.cfg.graphics.background_normal_x
    }
}

pub fn set_slot_x(model: &mut Model, slot: usize, x: f32) {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_x = x;
    } else {
        model.cfg.graphics.background_normal_x = x;
    }
}

pub fn slot_y(model: &Model, slot: usize) -> f32 {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_y
    } else {
        model.cfg.graphics.background_normal_y
    }
}

pub fn set_slot_y(model: &mut Model, slot: usize, y: f32) {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_stage_y = y;
    } else {
        model.cfg.graphics.background_normal_y = y;
    }
}

pub fn slot_dim(model: &Model, slot: usize) -> u8 {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_dim_stage
    } else {
        model.cfg.graphics.background_dim_normal
    }
}

pub fn set_slot_dim(model: &mut Model, slot: usize, dim: u8) {
    if slot == BG_SLOT_STAGE {
        model.cfg.graphics.background_dim_stage = dim;
    } else {
        model.cfg.graphics.background_dim_normal = dim;
    }
}

pub fn slot_label(lang: Lang, slot: usize) -> &'static str {
    if slot == BG_SLOT_STAGE {
        tr(lang, "舞台背景", "Stage backdrop")
    } else {
        tr(lang, "正常背景", "Home backdrop")
    }
}

fn slot_key(slot: usize, field: &str) -> &'static str {
    match (slot == BG_SLOT_STAGE, field) {
        (false, "fit") => "graphics.background_normal_fit",
        (true, "fit") => "graphics.background_stage_fit",
        (false, "scale") => "graphics.background_normal_scale",
        (true, "scale") => "graphics.background_stage_scale",
        (false, "x") => "graphics.background_normal_x",
        (true, "x") => "graphics.background_stage_x",
        (false, "y") => "graphics.background_normal_y",
        (true, "y") => "graphics.background_stage_y",
        (false, _) => "graphics.background_dim_normal",
        (true, _) => "graphics.background_dim_stage",
    }
}

/// PNG / JPG / JPEG / WEBP files directly inside `backgrounds/` (hidden files,
/// directories and the `.kitty` cache are skipped), sorted case-insensitively.
pub fn list_background_library(paths: &Paths) -> Vec<String> {
    let dir = paths.backgrounds_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        // Only real UTF-8 names can round-trip through config/UI paths; a
        // lossy conversion would list a file name that does not exist on disk.
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if validate_background_image_name(&name).is_err() {
            continue;
        }
        let path = entry.path();
        if std::fs::metadata(&path).map(|meta| meta.is_file()).unwrap_or(false) {
            out.push(name);
        }
    }
    out.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    out
}

/// Open (or re-open) the background library sub-view for one slot.
pub fn open_bg_library(model: &mut Model, paths: &Paths, slot: usize) -> SettingsCommand {
    let slot = slot.min(1);
    let entries = list_background_library(paths);
    let current = slot_image_name(model, slot).to_string();
    let sel = entries.iter().position(|name| *name == current).unwrap_or(0);
    model.settings.bg_upload = None;
    model.settings.bg_name = None;
    model.settings.bg_delete = None;
    model.settings.bg_library = Some(BgLibraryState {
        slot,
        sel,
        scroll: 0,
        entries,
        error: None,
    });
    model.settings.pulse_at = Some(Instant::now());
    model.mark_dirty();
    SettingsCommand::None
}

/// Reload the library entries from disk, keeping `select` (or the current
/// name) highlighted when it still exists.
pub fn refresh_bg_library(model: &mut Model, paths: &Paths, select: Option<&str>) {
    let entries = list_background_library(paths);
    let Some(lib) = model.settings.bg_library.as_mut() else {
        return;
    };
    let previous = select
        .map(str::to_string)
        .or_else(|| lib.entries.get(lib.sel).cloned());
    lib.entries = entries;
    let last = lib.entries.len().saturating_sub(1);
    lib.sel = previous
        .and_then(|name| lib.entries.iter().position(|entry| *entry == name))
        .unwrap_or_else(|| lib.sel.min(last));
    lib.error = None;
    model.mark_dirty();
}

pub fn bg_library_move(model: &mut Model, delta: i32) -> bool {
    let Some(lib) = model.settings.bg_library.as_mut() else {
        return false;
    };
    lib.error = None;
    if lib.entries.is_empty() {
        return false;
    }
    let last = (lib.entries.len() - 1) as i64;
    lib.sel = (lib.sel as i64 + delta as i64).clamp(0, last) as usize;
    model.mark_dirty();
    true
}

pub fn bg_library_set_sel(model: &mut Model, index: usize) -> bool {
    let Some(lib) = model.settings.bg_library.as_mut() else {
        return false;
    };
    if lib.entries.is_empty() {
        return false;
    }
    lib.sel = index.min(lib.entries.len() - 1);
    lib.error = None;
    model.mark_dirty();
    true
}

/// Apply the highlighted library image to the target slot (Enter / click).
pub fn bg_library_select(model: &mut Model) -> SettingsCommand {
    let lang = model.lang;
    let Some(lib) = model.settings.bg_library.as_ref() else {
        return SettingsCommand::None;
    };
    let Some(name) = lib.entries.get(lib.sel).cloned() else {
        return SettingsCommand::Toast(tr_owned(
            lang,
            "背景库里还没有图片 · 按 u 上传".to_string(),
            "No images yet · press u to upload".to_string(),
        ));
    };
    let slot = lib.slot.min(1);
    set_slot_image_name(model, slot, &name);
    model.settings.bg_library = None;
    model.settings.section = 0;
    model.settings.row = if slot == BG_SLOT_STAGE { 5 } else { 3 };
    model.settings.pulse_at = Some(Instant::now());
    model.mark_dirty();
    SettingsCommand::Background
}

/// Start renaming the highlighted library image (pre-filled with its stem).
pub fn begin_bg_rename(model: &mut Model) -> bool {
    let Some(lib) = model.settings.bg_library.as_ref() else {
        return false;
    };
    let Some(name) = lib.entries.get(lib.sel).cloned() else {
        return false;
    };
    let (stem, ext) = split_image_name(&name);
    let mut text = LineEdit::default();
    text.insert_str(&sanitize_bg_stem(&stem));
    text.end();
    model.settings.bg_name = Some(BgNameState {
        kind: BgNameKind::Rename { old_name: name, ext },
        text,
        error: None,
        overwrite: false,
    });
    model.settings.pulse_at = Some(Instant::now());
    model.mark_dirty();
    true
}

/// Start the naming modal for an upload picked in the mini yazi picker.
pub fn begin_bg_upload_name(model: &mut Model, source: &Path) -> bool {
    let Some(file_name) = source.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let (stem, ext) = split_image_name(file_name);
    let mut text = LineEdit::default();
    text.insert_str(&sanitize_bg_stem(&stem));
    text.end();
    model.settings.bg_name = Some(BgNameState {
        kind: BgNameKind::Upload { source: source.to_path_buf(), ext },
        text,
        error: None,
        overwrite: false,
    });
    model.settings.pulse_at = Some(Instant::now());
    model.mark_dirty();
    true
}

/// Cancel the naming modal (returns to the picker or the library underneath).
pub fn cancel_bg_name(model: &mut Model) {
    model.settings.bg_name = None;
    model.mark_dirty();
}

/// Confirm the naming modal: copy the upload into `backgrounds/` or rename the
/// library image, updating slot references and persisting via the returned
/// command. Errors stay inline in the modal.
pub fn bg_name_submit(model: &mut Model, paths: &Paths) -> SettingsCommand {
    let lang = model.lang;
    let Some(state) = model.settings.bg_name.clone() else {
        return SettingsCommand::None;
    };
    let file_name = match bg_name_target(model) {
        Ok(name) => name,
        Err(error) => {
            let message = bg_name_error_text(lang, error);
            if let Some(slot) = model.settings.bg_name.as_mut() {
                slot.error = Some(message);
                slot.overwrite = false;
            }
            model.mark_dirty();
            return SettingsCommand::None;
        }
    };
    if validate_background_image_name(&file_name).is_err() {
        let message = bg_name_error_text(lang, BgNameError::InvalidChars);
        if let Some(slot) = model.settings.bg_name.as_mut() {
            slot.error = Some(message);
            slot.overwrite = false;
        }
        model.mark_dirty();
        return SettingsCommand::None;
    }
    let dir = paths.backgrounds_dir();
    let target = dir.join(&file_name);
    let exists = target.is_file();
    match &state.kind {
        BgNameKind::Upload { source, .. } => {
            if !source.is_file() {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(tr_owned(
                        lang,
                        "源图片不存在".to_string(),
                        "The source image is missing".to_string(),
                    ));
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            let same = source == &target
                || source
                    .canonicalize()
                    .ok()
                    .zip(target.canonicalize().ok())
                    .map(|(a, b)| a == b)
                    .unwrap_or(false);
            if exists && !same && !state.overwrite {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(tr_owned(
                        lang,
                        format!("已存在 {file_name} · 再按 Enter 覆盖"),
                        format!("{file_name} already exists · Enter again to replace"),
                    ));
                    slot.overwrite = true;
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            let copy_result = (|| -> Result<(), String> {
                std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
                if !same {
                    std::fs::copy(source, &target).map_err(|error| format!("{file_name}: {error}"))?;
                }
                Ok(())
            })();
            if let Err(message) = copy_result {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(message);
                    slot.overwrite = false;
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            let slot_idx = model
                .settings
                .bg_library
                .as_ref()
                .map(|lib| lib.slot.min(1))
                .unwrap_or(BG_SLOT_NORMAL);
            set_slot_image_name(model, slot_idx, &file_name);
            model.settings.bg_name = None;
            model.settings.bg_upload = None;
            model.settings.bg_library = None;
            model.settings.bg_delete = None;
            model.settings.section = 0;
            model.settings.row = if slot_idx == BG_SLOT_STAGE { 5 } else { 3 };
            model.settings.pulse_at = Some(Instant::now());
            model.mark_dirty();
            SettingsCommand::Background
        }
        BgNameKind::Rename { old_name, .. } => {
            if old_name == &file_name {
                model.settings.bg_name = None;
                model.mark_dirty();
                return SettingsCommand::None;
            }
            if validate_background_image_name(old_name).is_err() {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(tr_owned(
                        lang,
                        "无法重命名该文件".to_string(),
                        "This file cannot be renamed".to_string(),
                    ));
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            let old_path = dir.join(old_name);
            if !old_path.is_file() {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(tr_owned(
                        lang,
                        "原图片不存在".to_string(),
                        "The original image is missing".to_string(),
                    ));
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            // On a case-insensitive volume (default APFS) renaming city.PNG to
            // the same stem with a different extension case resolves back to
            // the very same file: treat that as a no-op instead of asking to
            // overwrite itself.
            let same_file = old_path == target
                || old_path
                    .canonicalize()
                    .ok()
                    .zip(target.canonicalize().ok())
                    .map(|(a, b)| a == b)
                    .unwrap_or(false);
            if same_file {
                model.settings.bg_name = None;
                refresh_bg_library(model, paths, Some(old_name));
                model.mark_dirty();
                return SettingsCommand::None;
            }
            if exists && !state.overwrite {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(tr_owned(
                        lang,
                        format!("已存在 {file_name} · 再按 Enter 覆盖"),
                        format!("{file_name} already exists · Enter again to replace"),
                    ));
                    slot.overwrite = true;
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            if let Err(error) = std::fs::rename(&old_path, &target) {
                if let Some(slot) = model.settings.bg_name.as_mut() {
                    slot.error = Some(format!("{file_name}: {error}"));
                    slot.overwrite = false;
                }
                model.mark_dirty();
                return SettingsCommand::None;
            }
            let mut changed_refs = false;
            if model.cfg.graphics.background_normal_image == *old_name {
                model.cfg.graphics.background_normal_image = file_name.clone();
                changed_refs = true;
            }
            if model.cfg.graphics.background_stage_image == *old_name {
                model.cfg.graphics.background_stage_image = file_name.clone();
                changed_refs = true;
            }
            model.settings.bg_name = None;
            model.settings.pulse_at = Some(Instant::now());
            refresh_bg_library(model, paths, Some(&file_name));
            model.mark_dirty();
            if changed_refs {
                SettingsCommand::Background
            } else {
                SettingsCommand::Toast(tr_owned(
                    lang,
                    format!("已重命名为 {file_name}"),
                    format!("Renamed to {file_name}"),
                ))
            }
        }
    }
}

/// Delete one library image after confirmation; slot references are cleared
/// and persisted. Only plain image files inside `backgrounds/` can be deleted.
pub fn bg_library_delete(model: &mut Model, paths: &Paths, name: &str) -> SettingsCommand {
    let lang = model.lang;
    let set_error = |model: &mut Model, message: String| {
        if let Some(lib) = model.settings.bg_library.as_mut() {
            lib.error = Some(message);
        }
        model.mark_dirty();
    };
    if validate_background_image_name(name).is_err() {
        set_error(model, tr_owned(lang, "无法删除该文件".to_string(), "This file cannot be removed".to_string()));
        return SettingsCommand::None;
    }
    let dir = paths.backgrounds_dir();
    let target = dir.join(name);
    if !target.is_file() {
        set_error(model, tr_owned(lang, "图片不存在".to_string(), "Image no longer exists".to_string()));
        refresh_bg_library(model, paths, None);
        return SettingsCommand::None;
    }
    if let Err(error) = std::fs::remove_file(&target) {
        set_error(model, format!("{name}: {error}"));
        return SettingsCommand::None;
    }
    let mut changed_refs = false;
    if model.cfg.graphics.background_normal_image == name {
        model.cfg.graphics.background_normal_image.clear();
        changed_refs = true;
    }
    if model.cfg.graphics.background_stage_image == name {
        model.cfg.graphics.background_stage_image.clear();
        changed_refs = true;
    }
    refresh_bg_library(model, paths, None);
    model.mark_dirty();
    if changed_refs {
        SettingsCommand::Background
    } else {
        SettingsCommand::Toast(tr_owned(lang, "已删除背景图片".to_string(), "Image deleted".to_string()))
    }
}

// ---- backdrop-only preview ------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewAction {
    /// Horizontal offset by ±5 (clamped -100..=100).
    X(i32),
    /// Vertical offset by ±5 (clamped -100..=100).
    Y(i32),
    /// Scale by ±0.05 (5% steps, clamped 0.1..=10.0).
    Scale(i32),
    /// Cycle cover → contain → stretch → center.
    FitNext,
    /// Dimming by ±5 (0..=100, snapped to 5% steps first).
    Dim(i32),
    /// Switch the previewed slot (normal ↔ stage).
    ToggleSlot,
}

pub fn preview_entry_hint(lang: Lang, slot: usize) -> String {
    tr_owned(
        lang,
        format!("{} · Esc/s 退出 · Tab 切换 · 方向键位置 · [ ] 缩放 · f 适应 · -/+ 明暗", slot_label(lang, slot)),
        format!("{} · Esc/s exit · Tab switch · arrows move · [ ] scale · f fit · -/+ dim", slot_label(lang, slot)),
    )
}

fn preview_set_hint(model: &mut Model, text: String, until: Instant) {
    model.bg_preview.hint = Some(text);
    model.bg_preview.hint_until = Some(until);
    model.mark_dirty();
}

/// Enter the backdrop-only preview mode for one slot.
pub fn preview_enter(model: &mut Model, slot: usize, held: bool, now: Instant) {
    let slot = slot.min(1);
    let lang = model.lang;
    model.bg_preview.active = true;
    model.bg_preview.slot = slot;
    model.bg_preview.held = held;
    model.settings.preview_slot = slot;
    let hint = preview_entry_hint(lang, slot);
    model.bg_preview.hint = Some(hint);
    model.bg_preview.hint_until = Some(now + Duration::from_millis(2600));
    model.mark_dirty();
}

/// Leave the preview mode; the settings appearance row and preview slot stay.
pub fn preview_exit(model: &mut Model, _now: Instant) {
    if !model.bg_preview.active {
        return;
    }
    model.bg_preview.active = false;
    model.bg_preview.held = false;
    model.bg_preview.hint = None;
    model.bg_preview.hint_until = None;
    model.mark_dirty();
}

/// Visible preview hint (expired hints return None).
pub fn preview_hint(model: &Model, now: Instant) -> Option<&str> {
    if !model.bg_preview.active {
        return None;
    }
    if let Some(until) = model.bg_preview.hint_until {
        if now < until {
            return model.bg_preview.hint.as_deref();
        }
    }
    None
}

fn step_of(delta: i32, size: f32) -> f32 {
    if delta == 0 {
        size
    } else {
        delta.signum() as f32 * size
    }
}

fn signed_offset(value: f32) -> String {
    let rounded = value.round() as i32;
    if rounded > 0 {
        format!("+{rounded}")
    } else {
        format!("{rounded}")
    }
}

fn next_dim(current: u8, dir: i32) -> u8 {
    let snapped = slider_snap(current as f32, 0.0, 100.0, 5.0);
    let step = if dir < 0 { -5.0 } else { 5.0 };
    slider_snap(snapped + step, 0.0, 100.0, 5.0) as u8
}

/// One key action in the backdrop-only preview: updates config in memory and
/// returns the config write so the caller persists it (and the frame re-bakes
/// / re-uploads the backdrop). Position / scale / fit keys explain why they do
/// nothing on a preset slot; dim always applies.
pub fn preview_action(model: &mut Model, action: PreviewAction, now: Instant) -> SettingsCommand {
    let lang = model.lang;
    let slot = model.bg_preview.slot.min(1);
    let until = now + Duration::from_millis(2600);
    let locked = tr_owned(
        lang,
        "预设不可调整位置 · 先选自定义背景".to_string(),
        "Presets cannot be moved · pick a custom image first".to_string(),
    );
    match action {
        PreviewAction::ToggleSlot => {
            let next = if slot == BG_SLOT_STAGE { BG_SLOT_NORMAL } else { BG_SLOT_STAGE };
            model.bg_preview.slot = next;
            model.settings.preview_slot = next;
            let dim = slot_dim(model, next);
            preview_set_hint(model, format!("{} · {dim}%", slot_label(lang, next)), until);
            SettingsCommand::None
        }
        PreviewAction::X(delta) => {
            if slot_image_name(model, slot).is_empty() {
                preview_set_hint(model, locked, until);
                return SettingsCommand::None;
            }
            let next = (slot_x(model, slot) + step_of(delta, 5.0)).clamp(-100.0, 100.0);
            set_slot_x(model, slot, next);
            let hint = format!(
                "x {} · y {} · {}%",
                signed_offset(next),
                signed_offset(slot_y(model, slot)),
                slot_dim(model, slot)
            );
            preview_set_hint(model, hint, until);
            SettingsCommand::Write(slot_key(slot, "x"), next.into())
        }
        PreviewAction::Y(delta) => {
            if slot_image_name(model, slot).is_empty() {
                preview_set_hint(model, locked, until);
                return SettingsCommand::None;
            }
            let next = (slot_y(model, slot) + step_of(delta, 5.0)).clamp(-100.0, 100.0);
            set_slot_y(model, slot, next);
            let hint = format!(
                "x {} · y {} · {}%",
                signed_offset(slot_x(model, slot)),
                signed_offset(next),
                slot_dim(model, slot)
            );
            preview_set_hint(model, hint, until);
            SettingsCommand::Write(slot_key(slot, "y"), next.into())
        }
        PreviewAction::Scale(delta) => {
            if slot_image_name(model, slot).is_empty() {
                preview_set_hint(model, locked, until);
                return SettingsCommand::None;
            }
            let current = slider_snap(slot_scale(model, slot), 0.1, 10.0, 0.05);
            let next = slider_snap(current + step_of(delta, 0.05), 0.1, 10.0, 0.05);
            set_slot_scale(model, slot, next);
            let hint = format!("scale {} · {}%", scale_pct_text(next), slot_dim(model, slot));
            preview_set_hint(model, hint, until);
            SettingsCommand::Write(slot_key(slot, "scale"), next.into())
        }
        PreviewAction::FitNext => {
            if slot_image_name(model, slot).is_empty() {
                preview_set_hint(model, locked, until);
                return SettingsCommand::None;
            }
            let all = BackgroundFit::ALL;
            let current = index_of(&all, &slot_fit(model, slot));
            let next = all[(current + 1) % all.len()];
            set_slot_fit(model, slot, next);
            let hint = format!("fit {} · {}%", next.as_str(), slot_dim(model, slot));
            preview_set_hint(model, hint, until);
            SettingsCommand::Write(slot_key(slot, "fit"), next.as_str().into())
        }
        PreviewAction::Dim(delta) => {
            let next = next_dim(slot_dim(model, slot), delta);
            set_slot_dim(model, slot, next);
            let hint = format!("{} · {next}%", slot_label(lang, slot));
            preview_set_hint(model, hint, until);
            SettingsCommand::Write(slot_key(slot, "dim"), next.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::i18n::Lang;
    use crate::theme::{self, ColorDepth};
    use crate::tui::input::KeyMap;
    use crate::tui::model::ModelInit;
    use crate::tui::style::{Glyphs, Palette};

    fn test_model(lang: Lang) -> Model {
        let cfg = Config::default();
        let resolved = theme::resolve(&cfg.theme, &cfg.theme_auto_dark, &cfg.theme_auto_light, true, None);
        let palette = Palette::new(resolved.tokens, ColorDepth::Truecolor, false);
        let glyphs = Glyphs::resolve(cfg.ui.icons, true);
        let keymap = KeyMap::from_config(&cfg);
        let bands = cfg.graphics.spectrum_bands as usize;
        let animations = cfg.ui.effective_animations() != crate::config::AnimationMode::Off;
        Model::new(ModelInit {
            cfg,
            lang,
            session: "test".into(),
            palette,
            glyphs,
            keymap,
            theme_name: resolved.name,
            theme_source: resolved.source,
            theme_warnings: resolved.warnings,
            animations,
            spectrum_bands: bands,
            themes: vec!["midnight".into(), "amber".into()],
            caps: crate::term::Caps::default(),
            background: None,
        })
    }

    fn write_cmd(cmd: SettingsCommand) -> (&'static str, SettingValue) {
        match cmd {
            SettingsCommand::Write(key, value) => (key, value),
            other => panic!("expected Write, got {other:?}"),
        }
    }

    #[test]
    fn lyrics_section_rows_put_font_size_after_translation() {
        let model = test_model(Lang::Cn);
        let defs = rows(&model, 1);
        let labels: Vec<&str> = defs.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["逐字歌词", "翻译", "字号", "偏移", "跟随歌词", "帧率分频", "显示歌词"]
        );
        assert_eq!(defs[2].kind, RowKind::Chips);
        let chips: Vec<&str> = defs[2].chips.iter().map(String::as_str).collect();
        assert_eq!(chips, vec!["小", "中", "大"]);
        assert_eq!(defs[2].active, 1);
        // Shifted rows keep their former values' active indices.
        let offset_chips: Vec<&str> = defs[3].chips.iter().map(String::as_str).collect();
        assert_eq!(offset_chips, vec!["−50 ms", "0 ms", "+50 ms"]);
        assert_eq!(defs[3].active, 1);
        assert_eq!(defs[4].kind, RowKind::Chips);
        assert_eq!(defs[5].active, 1);
        assert_eq!(defs[6].kind, RowKind::Chips);

        let en = test_model(Lang::En);
        let en_defs = rows(&en, 1);
        assert_eq!(en_defs[2].label, "Font size");
        let en_chips: Vec<&str> = en_defs[2].chips.iter().map(String::as_str).collect();
        assert_eq!(en_chips, vec!["Small", "Medium", "Large"]);
    }

    #[test]
    fn lyrics_section_apply_index_handles_font_size_and_shifted_rows() {
        let mut model = test_model(Lang::En);
        // Row 2 = font size.
        let cmd = apply_index(&mut model, 1, 2, 2);
        assert_eq!(model.cfg.lyrics.font_size, LyricFontSize::Large);
        assert_eq!(write_cmd(cmd), ("lyrics.font_size", SettingValue::String("large".into())));
        let cmd = apply_index(&mut model, 1, 2, 0);
        assert_eq!(model.cfg.lyrics.font_size, LyricFontSize::Small);
        assert_eq!(write_cmd(cmd), ("lyrics.font_size", SettingValue::String("small".into())));

        // Shifted rows: 3 offset, 4 follow, 5 frame divisor, 6 enabled.
        let cmd = apply_index(&mut model, 1, 3, 2);
        assert_eq!(model.cfg.lyrics.offset_ms, 50);
        assert_eq!(write_cmd(cmd).0, "lyrics.offset_ms");
        let cmd = apply_index(&mut model, 1, 4, 1);
        assert!(!model.cfg.ui.lyrics_follow);
        assert!(!model.lyric_follow);
        assert_eq!(write_cmd(cmd).0, "ui.lyrics_follow");
        let cmd = apply_index(&mut model, 1, 5, 2);
        assert_eq!(model.cfg.lyrics.lyric_frame_divisor, 3);
        assert_eq!(write_cmd(cmd).0, "lyrics.lyric_frame_divisor");
        let cmd = apply_index(&mut model, 1, 6, 1);
        assert!(!model.cfg.lyrics.enabled);
        assert!(!model.show_lyrics);
        assert_eq!(write_cmd(cmd).0, "lyrics.enabled");
    }

    #[test]
    fn lyrics_sheet_items_has_seven_rows_in_order() {
        let model = test_model(Lang::Cn);
        let items = lyrics_sheet_items(&model);
        assert_eq!(items.len(), LYRICS_SHEET_ROWS);
        let labels: Vec<&str> = items.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            vec!["逐字歌词", "翻译", "字号", "歌词偏移", "跟随歌词", "帧率分频", "显示歌词"]
        );
        let values: Vec<&str> = items.iter().map(|(_, v)| v.as_str()).collect();
        assert_eq!(values, vec!["开", "开", "中", "0 ms", "开", "2", "开"]);

        let en = test_model(Lang::En);
        let en_items = lyrics_sheet_items(&en);
        assert_eq!(en_items.len(), LYRICS_SHEET_ROWS);
        assert_eq!(en_items[2].0, "Font size");
        assert_eq!(en_items[2].1, "Medium");
    }

    #[test]
    fn lyrics_sheet_adjust_walks_font_size_and_shifted_rows() {
        let mut model = test_model(Lang::Cn);
        // Enter (dir 0) advances the font size: Medium -> Large -> Small -> Medium.
        let (key, value) = write_cmd(lyrics_sheet_adjust(&mut model, 2, 0));
        assert_eq!((key, value), ("lyrics.font_size", SettingValue::String("large".into())));
        assert_eq!(model.cfg.lyrics.font_size, LyricFontSize::Large);
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 2, 0));
        assert_eq!(value, SettingValue::String("small".into()));
        assert_eq!(model.cfg.lyrics.font_size, LyricFontSize::Small);
        // h (dir -1) steps back with wrap-around: Small -> Large -> Medium.
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 2, -1));
        assert_eq!(value, SettingValue::String("large".into()));
        assert_eq!(model.cfg.lyrics.font_size, LyricFontSize::Large);
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 2, -1));
        assert_eq!(value, SettingValue::String("medium".into()));
        assert_eq!(model.cfg.lyrics.font_size, LyricFontSize::Medium);

        // Row 0 / 1 toggles.
        let (key, _) = write_cmd(lyrics_sheet_adjust(&mut model, 0, 0));
        assert_eq!(key, "lyrics.word_lyrics");
        assert!(!model.cfg.lyrics.word_lyrics);
        let (key, _) = write_cmd(lyrics_sheet_adjust(&mut model, 1, 0));
        assert_eq!(key, "lyrics.translation");
        assert!(!model.cfg.lyrics.translation);

        // Row 3 offset: 0 -> +50 -> -50 -> 0 (dir 0 advances).
        let (key, value) = write_cmd(lyrics_sheet_adjust(&mut model, 3, 0));
        assert_eq!(key, "lyrics.offset_ms");
        assert_eq!(value, SettingValue::Integer(50));
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 3, 0));
        assert_eq!(value, SettingValue::Integer(-50));
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 3, 1));
        assert_eq!(value, SettingValue::Integer(0));

        // Row 4 follow lyrics.
        let (key, _) = write_cmd(lyrics_sheet_adjust(&mut model, 4, 0));
        assert_eq!(key, "ui.lyrics_follow");
        assert!(!model.cfg.ui.lyrics_follow);
        assert!(!model.lyric_follow);

        // Row 5 frame divisor 1 -> 2 -> 3 -> 1; h steps back.
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 5, 0));
        assert_eq!(value, SettingValue::Integer(3));
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 5, 0));
        assert_eq!(value, SettingValue::Integer(1));
        let (_, value) = write_cmd(lyrics_sheet_adjust(&mut model, 5, -1));
        assert_eq!(value, SettingValue::Integer(3));
        assert_eq!(model.cfg.lyrics.lyric_frame_divisor, 3);

        // Row 6 show lyrics.
        let (key, _) = write_cmd(lyrics_sheet_adjust(&mut model, 6, 0));
        assert_eq!(key, "lyrics.enabled");
        assert!(!model.cfg.lyrics.enabled);
        assert!(!model.show_lyrics);

        // Out-of-range row is a no-op.
        assert_eq!(lyrics_sheet_adjust(&mut model, 7, 0), SettingsCommand::None);
    }
}
