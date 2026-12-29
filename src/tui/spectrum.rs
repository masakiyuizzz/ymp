//! 频谱模型与 8 样式字符绘制（UI 设计稿 §6 频谱规格 / §7.2 动效 / §8 响应式）。
//!
//! - 守护进程通过 `SessionEvent::Spectrum` 推送频段幅度，本模块不做 FFT。
//! - `Spectrum` 负责指数平滑、峰值帽保持/衰减以及暂停/停止后的衰减收尾，保留旧公开接口。
//! - `draw_spectrum` 按交互原型 `C2-cloud.html` 的 `drawSpec` 字符映射实现 8 种样式；
//!   `draw_mini_spectrum` 实现走带迷你频谱（只表示当前幅度，无峰值帽、无镜像）。
//! - 绘制只写入 `area` 内的单元格（保留调用方设置的单元格背景），不输出宽字符，
//!   不依赖 `crate::config` 的新枚举。

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

/// 峰值帽保持时长（毫秒）：新峰值出现后至少保持 300 ms 才开始衰减。
pub const PEAK_HOLD_MS: u64 = 300;

/// 峰值帽每帧衰减量（设计稿 §6：`●` 峰值帽每帧衰减约 0.035）。
///
/// 既用于 `Spectrum::decay` 的逐次衰减，也用于 `Spectrum::push` 中按距上次推送的
/// 实际时长折算出的帧数衰减（默认按 30 fps 折算）。
pub const PEAK_DECAY_PER_FRAME: f32 = 0.035;

/// 峰值帽时间折算的基准帧间隔（毫秒，默认 30 fps）。
const FRAME_MS: f32 = 1000.0 / 30.0;

/// 频谱模型：平滑频段、维护峰值帽（含 300 ms 保持），并支持暂停/停止后的衰减。
///
/// 公开字段与旧版一致，供 TUI 直接读取 `bands` / `peaks` 绘制。
#[derive(Debug, Clone)]
pub struct Spectrum {
    /// 平滑后的频段幅度（0.0–1.0，长度至少为 1）。
    pub bands: Vec<f32>,
    /// 峰值帽幅度（0.0–1.0，与 `bands` 等长）。
    pub peaks: Vec<f32>,
    /// 每个频段最近一次创下峰值的时刻，用于 300 ms 保持。
    peak_hold: Vec<Option<Instant>>,
    /// 指数平滑系数（0.0–0.95，越大越平滑）。
    pub smoothing: f32,
    /// 最近一次 `push` 的时刻。
    pub last_push: Option<Instant>,
    /// 当前是否仍在衰减（`decay` 后是否还有非零幅度/峰值）。
    pub decaying: bool,
}

impl Spectrum {
    /// 创建指定频段数与平滑系数的频谱模型。
    ///
    /// `bands` 为 0 时按 1 个频段处理；`smoothing` 夹取到 0.0–0.95。
    pub fn new(bands: usize, smoothing: f32) -> Self {
        let bands = bands.max(1);
        Self {
            bands: vec![0.0; bands],
            peaks: vec![0.0; bands],
            peak_hold: vec![None; bands],
            smoothing: clamp_smoothing(smoothing),
            last_push: None,
            decaying: false,
        }
    }

    /// 调整频段数（至少 1）：保留已有频段与峰值，新增频段从 0 开始，缩小时截断。
    pub fn resize(&mut self, bands: usize) {
        let bands = bands.max(1);
        if bands == self.bands.len() {
            return;
        }
        self.bands.resize(bands, 0.0);
        self.peaks.resize(bands, 0.0);
        self.peak_hold.resize(bands, None);
    }

    /// 应用一帧守护进程频段数据（指数平滑）并更新峰值帽。
    ///
    /// - 幅度夹取到 0.0–1.0，非有限值（NaN/∞）按 0 处理，绝不 panic。
    /// - 平滑后幅度不低于当前峰值时刷新峰值并重置 300 ms 保持计时。
    /// - 保持期结束后，峰值按距上次推送的时长折算帧数、每帧衰减
    ///   `PEAK_DECAY_PER_FRAME`（约 0.035），但不会低于当前幅度。
    /// - 传入空切片时把所有现有频段目标视为 0（安全静音）。
    pub fn push(&mut self, bands: &[f32], now: Instant) {
        let previous_push = self.last_push;
        self.resize(bands.len().max(1));
        let count = self.bands.len();
        let smoothing = clamp_smoothing(self.smoothing);
        let elapsed_ms = previous_push
            .map(|last| now.saturating_duration_since(last).as_secs_f32() * 1000.0)
            .unwrap_or(0.0);
        let frames = if elapsed_ms.is_finite() {
            (elapsed_ms / FRAME_MS).clamp(0.0, 120.0)
        } else {
            0.0
        };
        let peak_drop = PEAK_DECAY_PER_FRAME * frames;
        let hold = Duration::from_millis(PEAK_HOLD_MS);
        for index in 0..count {
            let raw = bands.get(index).copied().unwrap_or(0.0);
            let target = clamp01(raw);
            let previous = self.bands[index];
            let smoothed = clamp01(previous * smoothing + target * (1.0 - smoothing));
            self.bands[index] = smoothed;

            let hold_expired = match self.peak_hold[index] {
                Some(start) => now.saturating_duration_since(start) >= hold,
                None => true,
            };
            if hold_expired && self.peaks[index] > 0.0 {
                self.peaks[index] = clamp01(self.peaks[index] - peak_drop);
            }
            if smoothed >= self.peaks[index] {
                self.peaks[index] = smoothed;
                self.peak_hold[index] = Some(now);
            }
        }
        self.last_push = Some(now);
        self.decaying = false;
    }

    /// 暂停/停止时向零衰减：频段每次乘 0.7，峰值帽保持 300 ms 后每次减 `PEAK_DECAY_PER_FRAME`。
    ///
    /// 返回本次调用是否改动了任何幅度/峰值（最后一次归零也会返回 `true`，便于 UI 重绘清屏；
    /// 下一次调用返回 `false`）。衰减结束后 `decaying` 为 `false`，`is_quiet` 为 `true`。
    pub fn decay(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let hold = Duration::from_millis(PEAK_HOLD_MS);
        for index in 0..self.bands.len() {
            let previous_band = self.bands[index];
            let scaled = previous_band * 0.7;
            let next_band = if scaled < 0.01 { 0.0 } else { scaled };
            if next_band != previous_band {
                changed = true;
            }
            self.bands[index] = next_band;

            let hold_expired = match self.peak_hold[index] {
                Some(start) => now.saturating_duration_since(start) >= hold,
                None => true,
            };
            if hold_expired && self.peaks[index] > 0.0 {
                let next_peak = clamp01(self.peaks[index] - PEAK_DECAY_PER_FRAME);
                if next_peak != self.peaks[index] {
                    changed = true;
                }
                self.peaks[index] = next_peak;
            }
        }
        let still_nonzero = self.bands.iter().any(|value| *value > 0.0)
            || self.peaks.iter().any(|value| *value > 0.0);
        self.decaying = still_nonzero;
        changed
    }

    /// 是否完全静止（没有衰减中的频段/峰值，且全部为 0），空闲时无需重绘。
    pub fn is_quiet(&self) -> bool {
        !self.decaying
            && self.bands.iter().all(|value| *value <= 0.0)
            && self.peaks.iter().all(|value| *value <= 0.0)
    }

    /// 当前平滑频段的最大幅度（用于判断音量/是否静音）。
    #[allow(dead_code)]
    pub fn max_band(&self) -> f32 {
        self.bands.iter().copied().fold(0.0, f32::max)
    }
}

/// 8 种频谱样式（对应 UI 设计稿 §6 与 `[graphics] spectrum_style`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpectrumKind {
    /// 峰值帽（默认）：竖柱 `▁▂▃▄▅▆▇█` + 漂浮峰顶 `●`。
    #[default]
    Caps,
    /// 竖柱：`▁▂▃▄▅▆▇█` 经典均衡器。
    Bars,
    /// 镜像：低频居中、上下对称。
    Mirror,
    /// 点阵：`●` 组成柱体，末点加亮，`○` 为峰值。
    Dots,
    /// 分段 LED：`▄` + `▁▂▃▄▅▆▇` 电平 + `▀` 峰值帽。
    Blocks,
    /// 示波器：`●` 与 `·` 的三正弦波线。
    Wave,
    /// 矢量：盲文 U+2800–28FF 的 2:3 利萨如曲线。
    Vector,
    /// 径向：盲文双环谱 + 圆心，圆周角度映射频段。
    Rings,
}

impl SpectrumKind {
    /// 全部 8 种样式（供 `b` 键循环/设置预览遍历）。
    #[allow(dead_code)] // 公开 API，保留给测试与样式预览
    pub const ALL: [SpectrumKind; 8] = [
        SpectrumKind::Caps,
        SpectrumKind::Bars,
        SpectrumKind::Mirror,
        SpectrumKind::Dots,
        SpectrumKind::Blocks,
        SpectrumKind::Wave,
        SpectrumKind::Vector,
        SpectrumKind::Rings,
    ];

    /// 由配置/字符串名称解析样式（大小写不敏感、忽略首尾空白）。
    ///
    /// 接受 `caps/bars/mirror/dots/blocks/wave/vector/rings`；兼容旧值 `peaks`（等同 `caps`）；
    /// 无法识别时回退到默认 `Caps`。
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "caps" | "peaks" => Self::Caps,
            "bars" => Self::Bars,
            "mirror" => Self::Mirror,
            "dots" => Self::Dots,
            "blocks" => Self::Blocks,
            "wave" => Self::Wave,
            "vector" => Self::Vector,
            "rings" => Self::Rings,
            _ => Self::Caps,
        }
    }

    /// 样式的规范小写名称（`caps/bars/mirror/dots/blocks/wave/vector/rings`）。
    #[allow(dead_code)] // 公开 API，保留给测试与样式预览
    pub fn name(&self) -> &'static str {
        match self {
            Self::Caps => "caps",
            Self::Bars => "bars",
            Self::Mirror => "mirror",
            Self::Dots => "dots",
            Self::Blocks => "blocks",
            Self::Wave => "wave",
            Self::Vector => "vector",
            Self::Rings => "rings",
        }
    }
}

/// 绘制频谱时的选项（颜色与主题解耦，由调用方从调色板传入）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectrumDrawOpts {
    /// 频谱样式。
    pub kind: SpectrumKind,
    /// 是否显示峰值帽（`●` / `○` / `▀`；只影响 `caps` / `dots` / `blocks`）。
    pub peaks: bool,
    /// 是否上下镜像（只影响 `bars` / `caps` / `dots` / `blocks`；`mirror` 样式恒镜像）。
    pub mirror: bool,
    /// `[low, mid, high, peak]`：低/中/高频渐变三色与峰值帽颜色。
    pub colors: [Color; 4],
    /// 动画相位（秒/无量纲）：驱动 `wave` / `vector` / `rings`；为 0 时画面静态确定。
    pub phase: f32,
}

impl Default for SpectrumDrawOpts {
    /// 默认选项：`caps` 样式、峰值帽开、镜像关、phase = 0、终端基础四色。
    fn default() -> Self {
        Self {
            kind: SpectrumKind::Caps,
            peaks: true,
            mirror: false,
            colors: [Color::Green, Color::Cyan, Color::Yellow, Color::White],
            phase: 0.0,
        }
    }
}

impl SpectrumDrawOpts {
    /// 以样式与四色（low/mid/high/peak）构造默认选项（峰值帽开、镜像关、phase = 0）。
    #[allow(dead_code)] // 公开 API，保留给测试与样式预览
    pub fn new(kind: SpectrumKind, colors: [Color; 4]) -> Self {
        Self {
            kind,
            peaks: true,
            mirror: false,
            colors,
            phase: 0.0,
        }
    }
}

/// 8 级块字符（索引 0 为空格，1–8 对应 `▁▂▃▄▅▆▇█`）。
const BLOCK8: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
/// 上半块字符（索引 0 为空格，1–2 为 `▔`，3–4 为 `▀`）。
const TOP_BLOCKS: [&str; 5] = [" ", "▔", "▔", "▀", "▀"];

/// 绘制完整频谱（舞台主频谱 / 设置实时预览）。
///
/// - 按区域宽度把频段线性插值到每一列（`u = c / (W - 1)`，单列取中点）。
/// - 颜色使用 `opts.colors` 的 low/mid/high 组成纵向/横向/径向渐变，峰值帽使用 peak 色。
/// - 只写 `area` 与缓冲区交集内的单元格：先把交集内单元格重置为干净空白（保留调用方
///   背景色，清除字符、前景色、modifier、skip 等残留属性），再绘制；区域外单元格不受影响；
///   `area` 宽或高为 0 时直接返回。
/// - `opts.phase` 只驱动 `wave` / `vector` / `rings`；为 0 或非有限值时静态确定。
pub fn draw_spectrum(
    buf: &mut Buffer,
    area: Rect,
    bands: &[f32],
    peaks: &[f32],
    opts: &SpectrumDrawOpts,
) {
    let Some((x0, y0, width, height)) = clip_to_buffer(buf, area) else {
        return;
    };
    clear_area(buf, x0, y0, width, height);
    let gradient = Gradient::new(opts.colors);
    let phase = if opts.phase.is_finite() {
        opts.phase
    } else {
        0.0
    };
    match opts.kind {
        SpectrumKind::Caps => {
            draw_bars(buf, x0, y0, width, height, bands, opts.mirror, &gradient);
            if opts.peaks {
                draw_caps_overlay(buf, x0, y0, width, height, bands, peaks, &gradient);
            }
        }
        SpectrumKind::Bars => draw_bars(buf, x0, y0, width, height, bands, opts.mirror, &gradient),
        SpectrumKind::Mirror => draw_mirror(buf, x0, y0, width, height, bands, &gradient),
        SpectrumKind::Dots => draw_dots(
            buf,
            x0,
            y0,
            width,
            height,
            bands,
            peaks,
            opts.peaks,
            opts.mirror,
            &gradient,
        ),
        SpectrumKind::Blocks => draw_blocks(
            buf,
            x0,
            y0,
            width,
            height,
            bands,
            peaks,
            opts.peaks,
            opts.mirror,
            &gradient,
        ),
        SpectrumKind::Wave => draw_wave(buf, x0, y0, width, height, bands, phase, &gradient),
        SpectrumKind::Vector => draw_vector(buf, x0, y0, width, height, bands, phase, &gradient),
        SpectrumKind::Rings => draw_rings(buf, x0, y0, width, height, bands, phase, &gradient),
    }
}

/// 绘制走带迷你频谱（单行，只表示当前幅度，不含峰值帽/镜像）。
///
/// - 按 `area` 宽度把 `bands` 线性插值到每一列，每列在区域首行输出一个 `▁▂▃▄▅▆▇█`
///   字符（全静音时仍输出最低档 `▁`）；区域高度大于 1 时只用首行，其余行清为空白。
/// - `colors` 为 `[low, mid, high]`，按列位置做横向渐变。
/// - 与 `draw_spectrum` 一样只写区域与缓冲区的交集，保留单元格背景并把交集内其余属性清成
///   干净空白；零尺寸直接返回。
pub fn draw_mini_spectrum(buf: &mut Buffer, area: Rect, bands: &[f32], colors: [Color; 3]) {
    let Some((x0, y0, width, height)) = clip_to_buffer(buf, area) else {
        return;
    };
    clear_area(buf, x0, y0, width, height);
    let gradient = Gradient::new([colors[0], colors[1], colors[2], colors[2]]);
    for col in 0..width {
        let c = col as f32;
        let amp = col_amp(bands, c, width);
        let step = step8(amp);
        let u = if width > 1 {
            c / (width - 1) as f32
        } else {
            0.5
        };
        let color = gradient.grad3(u);
        put_glyph(
            buf,
            x0,
            y0,
            width,
            height,
            col as i32,
            0,
            BLOCK8[step],
            color,
        );
    }
}

// ---- 内部实现 --------------------------------------------------------------

/// 把非法平滑值回退到默认 0.5，其余夹取到 0.0–0.95。
fn clamp_smoothing(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 0.95)
    } else {
        0.5
    }
}

/// 把任意 f32 安全夹取到 0.0–1.0；NaN/∞ 统一按 0.0 处理。
fn clamp01(value: f32) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        0.0
    } else if value >= 1.0 {
        1.0
    } else {
        value
    }
}

/// 按归一化位置 `u`（0.0–1.0）在频段数组上线性插值；空数组返回 0.0。
fn amp_u(values: &[f32], u: f32) -> f32 {
    let len = values.len();
    if len == 0 {
        return 0.0;
    }
    if len == 1 {
        return clamp01(values[0]);
    }
    let u = clamp01(u);
    let pos = u * (len - 1) as f32;
    let index = (pos.floor() as usize).min(len - 2);
    let frac = pos - index as f32;
    let a = clamp01(values[index]);
    let b = clamp01(values[index + 1]);
    a + (b - a) * frac
}

/// 原型 `colAmp`：把列号 `col` 映射到频段插值；单列时取频段中点。
fn col_amp(values: &[f32], col: f32, width: usize) -> f32 {
    let u = if width > 1 {
        col / (width - 1) as f32
    } else {
        0.5
    };
    amp_u(values, u)
}

/// 块字符档位：`clamp(round(value * 8), 1, 8)`。
fn step8(value: f32) -> usize {
    let k = (value * 8.0).round();
    if !k.is_finite() {
        1
    } else {
        k.clamp(1.0, 8.0) as usize
    }
}

/// 上块字符档位：`clamp(round(value * 4), 1, 4)`。
fn step4(value: f32) -> usize {
    let k = (value * 4.0).round();
    if !k.is_finite() {
        1
    } else {
        k.clamp(1.0, 4.0) as usize
    }
}

/// 分段 LED 档位：`clamp(round(value * 7), 1, 7)`。
fn step7(value: f32) -> usize {
    let k = (value * 7.0).round();
    if !k.is_finite() {
        1
    } else {
        k.clamp(1.0, 7.0) as usize
    }
}

/// 计算 `area` 与缓冲区可见区域的交集（列数、行数），完全不可见时返回 `None`。
fn clip_to_buffer(buf: &Buffer, area: Rect) -> Option<(u16, u16, usize, usize)> {
    if area.width == 0 || area.height == 0 || buf.area.width == 0 || buf.area.height == 0 {
        return None;
    }
    let buf_area = buf.area;
    let x0 = area.x.max(buf_area.x);
    let y0 = area.y.max(buf_area.y);
    let area_right = u32::from(area.x) + u32::from(area.width);
    let area_bottom = u32::from(area.y) + u32::from(area.height);
    let buf_right = u32::from(buf_area.x) + u32::from(buf_area.width);
    let buf_bottom = u32::from(buf_area.y) + u32::from(buf_area.height);
    let x1 = area_right.min(buf_right);
    let y1 = area_bottom.min(buf_bottom);
    if x1 <= u32::from(x0) || y1 <= u32::from(y0) {
        return None;
    }
    let width = (x1 - u32::from(x0)) as usize;
    let height = (y1 - u32::from(y0)) as usize;
    Some((x0, y0, width, height))
}

/// 将裁剪后区域内的单元格重置为空白并保留原背景色：同时清除前景色、modifier、
/// underline color 与 skip 标记，避免上一帧的 BOLD/宽字符/skip 等属性残留。
fn clear_area(buf: &mut Buffer, x0: u16, y0: u16, width: usize, height: usize) {
    for row in 0..height {
        for col in 0..width {
            let x = x0.saturating_add(col as u16);
            let y = y0.saturating_add(row as u16);
            if let Some(cell) = buf.cell_mut((x, y)) {
                let bg = cell.bg;
                cell.reset();
                cell.set_bg(bg);
            }
        }
    }
}

/// 在裁剪区域的 `(col, row)` 处写入单格字符与前景色；越界自动忽略。
fn put_glyph(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    col: i32,
    row: i32,
    glyph: &str,
    fg: Color,
) {
    if col < 0 || row < 0 || col as usize >= width || row as usize >= height {
        return;
    }
    let x = x0.saturating_add(col as u16);
    let y = y0.saturating_add(row as u16);
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_symbol(glyph);
        cell.set_fg(fg);
    }
}

/// 在裁剪区域的 `(col, row)` 处写入单个字符与前景色（盲文用）；越界自动忽略。
fn put_char(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    col: usize,
    row: usize,
    ch: char,
    fg: Color,
) {
    if col >= width || row >= height {
        return;
    }
    let x = x0.saturating_add(col as u16);
    let y = y0.saturating_add(row as u16);
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_char(ch);
        cell.set_fg(fg);
    }
}

/// 单色混合：两个 `Color::Rgb` 按 `t` 线性插值（逐通道四舍五入）；
/// 非 RGB（命名色/索引色/Reset）保持终端色深，仅在 `t >= 0.5` 时切到 `b`。
fn mix_color(a: Color, b: Color, t: f32) -> Color {
    let t = clamp01(t);
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    if a == b {
        return a;
    }
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            let mix = |x: u8, y: u8| -> u8 {
                (x as f32 + (y as f32 - x as f32) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            Color::Rgb(mix(ar, br), mix(ag, bg), mix(ab, bb))
        }
        _ => {
            if t < 0.5 {
                a
            } else {
                b
            }
        }
    }
}

/// 频谱四色渐变（低/中/高三色 + 峰值色），对应原型 `grad3` / `specCol`。
#[derive(Debug, Clone, Copy)]
struct Gradient {
    low: Color,
    mid: Color,
    high: Color,
    peak: Color,
}

impl Gradient {
    fn new(colors: [Color; 4]) -> Self {
        Self {
            low: colors[0],
            mid: colors[1],
            high: colors[2],
            peak: colors[3],
        }
    }

    /// 原型 `grad3(f)`：0–0.45 从 low 混到 mid，0.45–1 从 mid 混到 high。
    fn grad3(&self, f: f32) -> Color {
        let f = clamp01(f);
        if f < 0.45 {
            mix_color(self.low, self.mid, f / 0.45)
        } else {
            mix_color(self.mid, self.high, (f - 0.45) / 0.55)
        }
    }

    /// 原型 `specCol(r, H)`：自上而下由 high 渐变到 low。
    fn row_color(&self, row: usize, height: usize) -> Color {
        let f = 1.0 - (row as f32 + 0.5) / height as f32;
        self.grad3(f)
    }
}

/// `bars` 竖柱绘制（`caps` 的柱体也复用它）；`mirror` 为真时上下镜像、基准在中线。
fn draw_bars(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    mirror: bool,
    gradient: &Gradient,
) {
    let peak = gradient.peak;
    for col in 0..width {
        let a = col_amp(bands, col as f32, width);
        if !mirror {
            let total = a * height as f32;
            for row in 0..height {
                let lv = total - (height - 1 - row) as f32;
                let base = gradient.row_color(row, height);
                if lv >= 0.995 {
                    put_glyph(
                        buf, x0, y0, width, height, col as i32, row as i32, BLOCK8[8], base,
                    );
                } else if lv > 0.06 {
                    let step = step8(lv);
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        row as i32,
                        BLOCK8[step],
                        mix_color(base, peak, 0.35),
                    );
                }
            }
        } else {
            let half = height / 2;
            for r in 0..half {
                // 下半部分：向上生长，使用 ▁▂▃▄▅▆▇█。
                let lv = a * half as f32 - (half - 1 - r) as f32;
                let bottom_row = height - half + r;
                let col_bottom = gradient.row_color(bottom_row, height);
                if lv >= 0.995 {
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        bottom_row as i32,
                        BLOCK8[8],
                        col_bottom,
                    );
                } else if lv > 0.06 {
                    let step = step8(lv);
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        bottom_row as i32,
                        BLOCK8[step],
                        mix_color(col_bottom, peak, 0.3),
                    );
                }
                // 上半部分：向下生长，使用 ▔▀ 上半块。
                let lt = a * half as f32 - r as f32;
                let col_top = gradient.row_color(height - 1 - r, height);
                if lt >= 0.995 {
                    put_glyph(
                        buf, x0, y0, width, height, col as i32, r as i32, BLOCK8[8], col_top,
                    );
                } else if lt > 0.06 {
                    let step = step4(lt);
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        r as i32,
                        TOP_BLOCKS[step],
                        mix_color(col_top, peak, 0.3),
                    );
                }
            }
        }
    }
}

/// `caps` 峰值帽叠加层（原型 `specCaps`）：在柱体上方漂浮 `●`，使用 peak 色。
fn draw_caps_overlay(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    peaks: &[f32],
    gradient: &Gradient,
) {
    if peaks.is_empty() {
        return;
    }
    let peak = gradient.peak;
    for col in 0..width {
        let a = col_amp(bands, col as f32, width);
        let pk = col_amp(peaks, col as f32, width);
        if pk <= a + 0.045 {
            continue;
        }
        let cap_row =
            ((height as i32 - 1) - (pk * height as f32).floor() as i32).clamp(0, height as i32 - 1);
        for row in 0..height {
            let lv = a * height as f32 - (height - 1 - row) as f32;
            if lv > 0.75 {
                continue;
            }
            let lvp = pk * height as f32 - (height - 1 - row) as f32;
            if lvp >= 0.99 {
                continue;
            }
            if row as i32 == cap_row {
                put_glyph(
                    buf, x0, y0, width, height, col as i32, row as i32, "●", peak,
                );
            }
        }
    }
}

/// `mirror` 样式（原型 `specMirror`）：按离中心距离映射频段（低频居中），恒上下对称。
fn draw_mirror(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    gradient: &Gradient,
) {
    let half = height / 2;
    if half == 0 {
        return;
    }
    let peak = gradient.peak;
    for col in 0..width {
        let u = if width > 1 {
            let center = (width - 1) as f32 / 2.0;
            (col as f32 - center).abs() / center
        } else {
            0.0
        };
        let a = amp_u(bands, u);
        for r in 0..half {
            let lv = a * half as f32 - (half - 1 - r) as f32;
            let col_top = gradient.row_color(r, height);
            if lv >= 0.995 {
                put_glyph(
                    buf, x0, y0, width, height, col as i32, r as i32, BLOCK8[8], col_top,
                );
            } else if lv > 0.06 {
                let step = step8(lv);
                put_glyph(
                    buf,
                    x0,
                    y0,
                    width,
                    height,
                    col as i32,
                    r as i32,
                    BLOCK8[step],
                    mix_color(col_top, peak, 0.3),
                );
            }
            let lb = a * half as f32 - r as f32;
            let bottom_row = height - 1 - r;
            let col_bottom = gradient.row_color(bottom_row, height);
            if lb >= 0.995 {
                put_glyph(
                    buf,
                    x0,
                    y0,
                    width,
                    height,
                    col as i32,
                    bottom_row as i32,
                    BLOCK8[8],
                    col_bottom,
                );
            } else if lb > 0.06 {
                let step = step4(lb);
                put_glyph(
                    buf,
                    x0,
                    y0,
                    width,
                    height,
                    col as i32,
                    bottom_row as i32,
                    TOP_BLOCKS[step],
                    mix_color(col_bottom, peak, 0.3),
                );
            }
        }
    }
}

/// `dots` 点阵（原型 `specDots`）：每列 `round(a·H)` 个 `●`，顶点加亮，`○` 为峰值。
#[allow(clippy::too_many_arguments)]
fn draw_dots(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    peaks: &[f32],
    show_peaks: bool,
    mirror: bool,
    gradient: &Gradient,
) {
    let peak = gradient.peak;
    for col in 0..width {
        let a = col_amp(bands, col as f32, width);
        let half_h = if mirror { height / 2 } else { height };
        let count = if half_h == 0 {
            0
        } else {
            (a * half_h as f32).round().clamp(0.0, half_h as f32) as usize
        };
        for k in 0..count {
            let bottom_row = height - 1 - k;
            let color = if k + 1 == count {
                peak
            } else {
                gradient.grad3((k as f32 + 0.5) / half_h as f32)
            };
            put_glyph(
                buf,
                x0,
                y0,
                width,
                height,
                col as i32,
                bottom_row as i32,
                "●",
                color,
            );
            if mirror {
                let top_row = k;
                if top_row != bottom_row {
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        top_row as i32,
                        "●",
                        color,
                    );
                }
            }
        }
        if show_peaks && !peaks.is_empty() {
            let pk = col_amp(peaks, col as f32, width);
            if pk > a + 0.06 {
                let rp = ((height as i32 - 1) - (pk * half_h as f32).round() as i32)
                    .clamp(0, height as i32 - 1);
                if rp < height as i32 - count as i32 || mirror {
                    put_glyph(buf, x0, y0, width, height, col as i32, rp, "○", peak);
                }
            }
        }
    }
}

/// `blocks` 分段 LED（原型 `specBlocks`）：`▄` + 电平块 + `▀` 峰值帽。
#[allow(clippy::too_many_arguments)]
fn draw_blocks(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    peaks: &[f32],
    show_peaks: bool,
    mirror: bool,
    gradient: &Gradient,
) {
    let peak = gradient.peak;
    for col in 0..width {
        let a = col_amp(bands, col as f32, width);
        if !mirror {
            let total = a * height as f32;
            for row in 0..height {
                let lv = total - (height - 1 - row) as f32;
                let base = gradient.row_color(row, height);
                if lv >= 0.85 {
                    put_glyph(
                        buf, x0, y0, width, height, col as i32, row as i32, "▄", base,
                    );
                } else if lv > 0.06 {
                    let step = step7(lv);
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        row as i32,
                        BLOCK8[step],
                        mix_color(base, peak, 0.3),
                    );
                }
            }
            if show_peaks && !peaks.is_empty() {
                let pk = col_amp(peaks, col as f32, width);
                if pk > a + 0.06 {
                    let rp = ((height as i32 - 1) - (pk * height as f32).floor() as i32)
                        .clamp(0, height as i32 - 1);
                    let filled = (a * height as f32).ceil() as i32;
                    if rp < height as i32 - filled {
                        put_glyph(buf, x0, y0, width, height, col as i32, rp, "▀", peak);
                    }
                }
            }
        } else {
            let half = height / 2;
            for r in 0..half {
                let lv = a * half as f32 - (half - 1 - r) as f32;
                let bottom_row = height - half + r;
                let col_bottom = gradient.row_color(bottom_row, height);
                if lv >= 0.85 {
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        bottom_row as i32,
                        "▄",
                        col_bottom,
                    );
                } else if lv > 0.06 {
                    let step = step7(lv);
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        bottom_row as i32,
                        BLOCK8[step],
                        mix_color(col_bottom, peak, 0.3),
                    );
                }
                let lt = a * half as f32 - r as f32;
                let col_top = gradient.row_color(height - 1 - r, height);
                if lt >= 0.85 {
                    put_glyph(
                        buf, x0, y0, width, height, col as i32, r as i32, "▀", col_top,
                    );
                } else if lt > 0.06 {
                    let step = step4(lt);
                    put_glyph(
                        buf,
                        x0,
                        y0,
                        width,
                        height,
                        col as i32,
                        r as i32,
                        TOP_BLOCKS[step],
                        mix_color(col_top, peak, 0.3),
                    );
                }
            }
        }
    }
}

/// `wave` 示波器（原型 `specWave`）：`●` 主波点 + `·` 连接符，三正弦叠加并按频段包络摆动。
fn draw_wave(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    phase: f32,
    gradient: &Gradient,
) {
    let center_y = (height as f32 - 1.0) / 2.0;
    let mut previous: Option<usize> = None;
    for col in 0..width {
        let c = col as f32;
        let u = if width > 1 {
            c / (width - 1) as f32
        } else {
            0.5
        };
        let env = 0.32 + 0.68 * col_amp(bands, c, width);
        let wave = 0.55 * (u * 17.0 + phase * 6.2).sin()
            + 0.30 * (u * 31.0 - phase * 9.1).sin()
            + 0.15 * (u * 8.0 + phase * 3.3).sin();
        let raw_row = center_y - wave * env * center_y * 0.95;
        let row = raw_row.round().clamp(0.0, (height - 1) as f32) as usize;
        let color = gradient.grad3(u);
        if let Some(prev) = previous {
            if prev != row {
                let lo = prev.min(row);
                let hi = prev.max(row);
                for mid in (lo + 1)..hi {
                    // 原型把连接符向 bg.base 混合 0.4；选项里没有背景色，这里直接用列颜色。
                    put_glyph(
                        buf, x0, y0, width, height, col as i32, mid as i32, "·", color,
                    );
                }
            }
        }
        put_glyph(
            buf, x0, y0, width, height, col as i32, row as i32, "●", color,
        );
        previous = Some(row);
    }
}

/// `vector` 矢量（原型 `specVector`）：盲文 2W×4H 网格上的 2:3 利萨如曲线，振幅取频段包络。
fn draw_vector(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    phase: f32,
    gradient: &Gradient,
) {
    let grid_w = width * 2;
    let grid_h = height * 4;
    let mut canvas = BrailleCanvas::new(width, height);
    let n = width.saturating_mul(height).saturating_mul(6).max(220);
    let n_f = n as f32;
    for k in 0..n {
        let th = (k as f32 / n_f) * std::f32::consts::PI * 4.0 + phase * 0.8;
        // 设计稿：振幅取频段包络（按 th 在 4π 周期内归一化）。
        let mut u = th / 12.566;
        u -= u.floor();
        let env = 0.5 + 0.5 * amp_u(bands, u);
        let px = 0.5 + 0.43 * (2.0 * th + phase * 1.7).sin() * env;
        let py = 0.5 + 0.42 * (3.0 * th + 0.5 * (phase * 0.9).sin()).sin();
        let dc = (px * grid_w as f32).floor() as i32;
        let dr = (py * grid_h as f32).floor() as i32;
        canvas.plot(dc, dr);
    }
    canvas.render(buf, x0, y0, width, height, |col, _row| {
        gradient.grad3((col as f32 + 0.5) / width as f32)
    });
}

/// `rings` 径向（原型 `specRings`）：盲文双环谱 + 圆心，角度映射频段（左右对称）。
fn draw_rings(
    buf: &mut Buffer,
    x0: u16,
    y0: u16,
    width: usize,
    height: usize,
    bands: &[f32],
    phase: f32,
    gradient: &Gradient,
) {
    let grid_w = (width * 2) as f32;
    let grid_h = (height * 4) as f32;
    let center_x = grid_w / 2.0;
    let center_y = grid_h / 2.0;
    let max_radius = grid_h / 2.0 - 0.5;
    let samples = 420usize;
    let mut canvas = BrailleCanvas::new(width, height);
    for k in 0..samples {
        let th = (k as f32 / samples as f32) * std::f32::consts::TAU;
        let u = (1.0 - th.cos()) / 2.0;
        let a = amp_u(bands, u);
        let radius = (0.30 + 0.60 * a) * max_radius * 0.94;
        let angle_outer = th + phase * 1.5;
        canvas.plot(
            (center_x + angle_outer.cos() * radius).round() as i32,
            (center_y + angle_outer.sin() * radius).round() as i32,
        );
        let angle_inner = th - phase * 1.5;
        let inner_radius = radius * 0.56;
        canvas.plot(
            (center_x + angle_inner.cos() * inner_radius).round() as i32,
            (center_y + angle_inner.sin() * inner_radius).round() as i32,
        );
    }
    canvas.plot(center_x.round() as i32, center_y.round() as i32);
    canvas.render(buf, x0, y0, width, height, |col, row| {
        let dx = (col as f32 + 0.5 - center_x) / (grid_w / 2.0);
        let dy = (row as f32 + 0.5 - center_y) / (grid_h / 2.0);
        gradient.grad3((dx * dx + dy * dy).sqrt())
    });
}

/// 盲文点阵画布：每个终端格对应 2 列 × 4 行凸点（U+2800–U+28FF）。
struct BrailleCanvas {
    width: usize,
    height: usize,
    grid_w: i32,
    grid_h: i32,
    dots: Vec<u16>,
}

impl BrailleCanvas {
    fn new(width: usize, height: usize) -> Self {
        let grid_w = width.saturating_mul(2).min(i32::MAX as usize) as i32;
        let grid_h = height.saturating_mul(4).min(i32::MAX as usize) as i32;
        Self {
            width,
            height,
            grid_w,
            grid_h,
            dots: vec![0u16; width.saturating_mul(height)],
        }
    }

    /// 在盲文点坐标 `(dc, dr)` 置位；越界自动忽略。
    fn plot(&mut self, dc: i32, dr: i32) {
        if dc < 0 || dr < 0 || dc >= self.grid_w || dr >= self.grid_h {
            return;
        }
        let cell_x = (dc / 2) as usize;
        let cell_y = (dr / 4) as usize;
        if cell_x >= self.width || cell_y >= self.height {
            return;
        }
        let bit = braille_bit(dc & 1, dr & 3);
        self.dots[cell_y * self.width + cell_x] |= bit;
    }

    /// 把有点的格子渲染为盲文字符，颜色由 `color(col, row)` 决定。
    fn render<F>(&self, buf: &mut Buffer, x0: u16, y0: u16, width: usize, height: usize, color: F)
    where
        F: Fn(usize, usize) -> Color,
    {
        for row in 0..self.height.min(height) {
            for col in 0..self.width.min(width) {
                let bits = self.dots[row * self.width + col];
                if bits == 0 {
                    continue;
                }
                let ch = char::from_u32(0x2800 + bits as u32).unwrap_or(' ');
                put_char(buf, x0, y0, width, height, col, row, ch, color(col, row));
            }
        }
    }
}

/// 盲文点阵位：`dx` 为行内第几列（0 左 / 1 右），`dy` 为格内第几行（0–3）。
fn braille_bit(dx: i32, dy: i32) -> u16 {
    match (dy, dx) {
        (0, 0) => 0x01,
        (0, _) => 0x08,
        (1, 0) => 0x02,
        (1, _) => 0x10,
        (2, 0) => 0x04,
        (2, _) => 0x20,
        (_, 0) => 0x40,
        _ => 0x80,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    const LOW: Color = Color::Rgb(10, 40, 200);
    const MID: Color = Color::Rgb(20, 180, 90);
    const HIGH: Color = Color::Rgb(230, 80, 10);
    const PEAK: Color = Color::Rgb(250, 245, 230);
    const COLORS: [Color; 4] = [LOW, MID, HIGH, PEAK];

    fn opts(kind: SpectrumKind, peaks: bool, mirror: bool, phase: f32) -> SpectrumDrawOpts {
        SpectrumDrawOpts {
            kind,
            peaks,
            mirror,
            colors: COLORS,
            phase,
        }
    }

    fn sample_bands() -> Vec<f32> {
        vec![
            0.95, 0.72, 0.58, 0.81, 0.44, 0.33, 0.67, 0.90, 0.55, 0.28, 0.61, 0.77, 0.39, 0.52,
            0.83, 0.46,
        ]
    }

    fn sample_peaks() -> Vec<f32> {
        sample_bands()
            .iter()
            .map(|value| (value + 0.18).min(1.0))
            .collect()
    }

    fn snapshot(buf: &Buffer) -> Vec<(String, Color, Color)> {
        buf.content
            .iter()
            .map(|cell| (cell.symbol().to_string(), cell.fg, cell.bg))
            .collect()
    }

    fn sentinel_buffer(w: u16, h: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
        for cell in buf.content.iter_mut() {
            cell.set_symbol("x");
            cell.set_fg(Color::Yellow);
            cell.set_bg(Color::Blue);
        }
        buf
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1e-3
    }

    // ---- Spectrum 模型 ------------------------------------------------------

    #[test]
    fn new_clamps_smoothing_and_has_at_least_one_band() {
        let spectrum = Spectrum::new(0, 5.0);
        assert_eq!(spectrum.bands.len(), 1);
        assert_eq!(spectrum.peaks.len(), 1);
        assert_eq!(spectrum.smoothing, 0.95);
        assert!(spectrum.is_quiet());
        let spectrum = Spectrum::new(4, -1.0);
        assert_eq!(spectrum.bands.len(), 4);
        assert_eq!(spectrum.smoothing, 0.0);
        let spectrum = Spectrum::new(2, f32::NAN);
        assert_eq!(spectrum.smoothing, 0.5);
    }

    #[test]
    fn push_smooths_and_tracks_peaks() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(4, 0.5);
        spectrum.push(&[1.0, 0.0, 0.5, 0.25], t0);
        assert!(approx(spectrum.bands[0], 0.5));
        assert!(approx(spectrum.bands[1], 0.0));
        assert!(approx(spectrum.bands[2], 0.25));
        assert!(approx(spectrum.bands[3], 0.125));
        assert_eq!(spectrum.peaks, spectrum.bands);
        assert_eq!(spectrum.last_push, Some(t0));
        assert!(!spectrum.decaying);
        assert!(!spectrum.is_quiet());
        assert!(approx(spectrum.max_band(), 0.5));

        let t1 = t0 + Duration::from_millis(33);
        spectrum.push(&[1.0, 0.0, 0.5, 0.25], t1);
        assert!(approx(spectrum.bands[0], 0.75));
        assert!(approx(spectrum.bands[1], 0.0));
        assert!(approx(spectrum.bands[2], 0.375));
        assert!(approx(spectrum.bands[3], 0.1875));
        assert!(approx(spectrum.peaks[0], 0.75));
        assert_eq!(spectrum.last_push, Some(t1));
    }

    #[test]
    fn push_holds_peak_for_300ms_then_decays_per_frame() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(1, 0.0);
        spectrum.push(&[1.0], t0);
        assert!(approx(spectrum.peaks[0], 1.0));

        // 100 ms / 200 ms：仍处于 300 ms 保持期，峰值不衰减。
        spectrum.push(&[0.2], t0 + Duration::from_millis(100));
        assert!(approx(spectrum.bands[0], 0.2));
        assert!(approx(spectrum.peaks[0], 1.0));
        spectrum.push(&[0.2], t0 + Duration::from_millis(200));
        assert!(approx(spectrum.peaks[0], 1.0));

        // 300 ms：保持期刚过；距上次推送 100 ms ≈ 3 帧 → 峰值下降约 0.105。
        spectrum.push(&[0.2], t0 + Duration::from_millis(300));
        let after_expire = spectrum.peaks[0];
        assert!(approx(after_expire, 1.0 - 0.105), "peak = {after_expire}");
        assert!(after_expire < 1.0);

        // 之后每 33 ms 一帧，峰值每帧再降约 0.035，且不会低于当前幅度。
        let mut previous = after_expire;
        for step in 1..=3 {
            let now = t0 + Duration::from_millis(300 + step * 33);
            spectrum.push(&[0.2], now);
            let drop = previous - spectrum.peaks[0];
            assert!(
                (drop - PEAK_DECAY_PER_FRAME).abs() <= 0.004,
                "drop = {drop}"
            );
            assert!(spectrum.peaks[0] >= spectrum.bands[0] - 1e-4);
            previous = spectrum.peaks[0];
        }

        // 新峰值出现时立刻回升并重新开始保持。
        spectrum.push(&[0.95], t0 + Duration::from_millis(500));
        assert!(approx(spectrum.peaks[0], 0.95));
        spectrum.push(&[0.2], t0 + Duration::from_millis(600));
        assert!(approx(spectrum.peaks[0], 0.95), "新峰值应重新保持 300 ms");
    }

    #[test]
    fn decay_holds_then_falls_and_reaches_quiet() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(2, 0.0);
        spectrum.push(&[1.0, 0.5], t0);

        // 保持期内：频段按 0.7 衰减，峰值不动。
        assert!(spectrum.decay(t0 + Duration::from_millis(100)));
        assert!(approx(spectrum.bands[0], 0.7));
        assert!(approx(spectrum.bands[1], 0.35));
        assert!(approx(spectrum.peaks[0], 1.0));
        assert!(approx(spectrum.peaks[1], 0.5));
        assert!(spectrum.decaying);
        assert!(!spectrum.is_quiet());

        spectrum.decay(t0 + Duration::from_millis(299));
        assert!(approx(spectrum.peaks[0], 1.0), "299 ms 仍在保持期");
        assert!(approx(spectrum.peaks[1], 0.5));

        // 300 ms：保持结束，峰值每次减 0.035。
        spectrum.decay(t0 + Duration::from_millis(300));
        assert!(approx(spectrum.peaks[0], 1.0 - PEAK_DECAY_PER_FRAME));
        assert!(approx(spectrum.peaks[1], 0.5 - PEAK_DECAY_PER_FRAME));

        let now = t0 + Duration::from_millis(400);
        for _ in 0..60 {
            spectrum.decay(now);
        }
        assert!(spectrum.is_quiet(), "暂停后频谱应衰减到静止");
        assert!(!spectrum.decaying);
        assert!(!spectrum.decay(now), "静止后再次 decay 不应报告移动");
    }

    #[test]
    fn decay_final_zeroing_step_reports_change_for_redraw() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(1, 0.0);
        spectrum.push(&[0.01], t0);
        let later = t0 + Duration::from_millis(500);
        // 这一次调用把频段与峰值都归零：应返回 true 让 UI 重绘清屏，但已经 quiet。
        assert!(spectrum.decay(later));
        assert!(spectrum.is_quiet());
        assert_eq!(spectrum.bands[0], 0.0);
        assert_eq!(spectrum.peaks[0], 0.0);
        assert!(!spectrum.decay(later));
    }

    #[test]
    fn decay_matches_legacy_40_call_contract() {
        // 与 tui/tests.rs 的旧测试契约一致：40 次 decay 后必须完全静止。
        let now = Instant::now();
        let mut spectrum = Spectrum::new(4, 0.0);
        assert!(spectrum.is_quiet());
        spectrum.push(&[1.0, 0.5, 0.25, 0.0], now);
        assert!(!spectrum.is_quiet());
        assert!(spectrum.max_band() > 0.9);
        for _ in 0..40 {
            spectrum.decay(now + Duration::from_millis(500));
        }
        assert!(spectrum.is_quiet(), "a paused spectrum must decay to zero");
    }

    #[test]
    fn push_empty_and_non_finite_inputs_are_safe() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(3, 0.5);
        spectrum.push(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY], t0);
        assert!(spectrum.bands.iter().all(|v| v.is_finite() && *v == 0.0));
        assert!(spectrum.peaks.iter().all(|v| v.is_finite() && *v == 0.0));

        let mut spectrum = Spectrum::new(3, 0.0);
        spectrum.push(&[5.0, -3.0, 0.5], t0);
        assert!(approx(spectrum.bands[0], 1.0));
        assert!(approx(spectrum.bands[1], 0.0));
        assert!(approx(spectrum.bands[2], 0.5));

        // 空频段：不 panic，长度收缩到 1，目标视为 0，峰值保持后仍可衰减。
        spectrum.push(&[], t0 + Duration::from_millis(50));
        assert_eq!(spectrum.bands.len(), 1);
        assert_eq!(spectrum.peaks.len(), 1);
        assert!(spectrum.bands[0].is_finite());

        // 时间倒退/重复也安全。
        spectrum.push(&[0.5], t0 + Duration::from_millis(10));
        spectrum.push(&[0.5], t0 + Duration::from_millis(10));
        assert!(approx(spectrum.bands[0], 0.5));
    }

    #[test]
    fn resize_preserves_existing_bands_and_peaks() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(3, 0.0);
        spectrum.push(&[0.2, 0.4, 0.6], t0);
        spectrum.resize(5);
        assert_eq!(spectrum.bands.len(), 5);
        assert_eq!(spectrum.peaks.len(), 5);
        assert!(approx(spectrum.bands[0], 0.2));
        assert!(approx(spectrum.bands[1], 0.4));
        assert!(approx(spectrum.bands[2], 0.6));
        assert_eq!(spectrum.bands[3], 0.0);
        assert_eq!(spectrum.bands[4], 0.0);
        assert!(approx(spectrum.peaks[2], 0.6));
        assert_eq!(spectrum.peaks[3], 0.0);
        spectrum.resize(2);
        assert_eq!(spectrum.bands.len(), 2);
        assert_eq!(spectrum.peaks.len(), 2);
        assert!(approx(spectrum.bands[0], 0.2));
        spectrum.resize(0);
        assert_eq!(spectrum.bands.len(), 1);
        spectrum.resize(1);
        assert_eq!(spectrum.bands.len(), 1);
    }

    #[test]
    fn push_after_decay_restarts_activity() {
        let t0 = Instant::now();
        let mut spectrum = Spectrum::new(2, 0.0);
        spectrum.push(&[0.8, 0.4], t0);
        for _ in 0..5 {
            spectrum.decay(t0 + Duration::from_millis(400));
        }
        assert!(spectrum.decaying);
        let t1 = t0 + Duration::from_millis(500);
        spectrum.push(&[0.9, 0.3], t1);
        assert!(!spectrum.decaying);
        assert_eq!(spectrum.last_push, Some(t1));
        assert!(approx(spectrum.bands[0], 0.9));
        assert!(approx(spectrum.peaks[0], 0.9));
        assert!(!spectrum.is_quiet());
    }

    // ---- 样式名称与选项 ------------------------------------------------------

    #[test]
    fn spectrum_kind_names_round_trip() {
        let cases = [
            ("caps", SpectrumKind::Caps),
            ("bars", SpectrumKind::Bars),
            ("mirror", SpectrumKind::Mirror),
            ("dots", SpectrumKind::Dots),
            ("blocks", SpectrumKind::Blocks),
            ("wave", SpectrumKind::Wave),
            ("vector", SpectrumKind::Vector),
            ("rings", SpectrumKind::Rings),
        ];
        assert_eq!(SpectrumKind::ALL.len(), 8);
        for (name, kind) in cases {
            assert_eq!(SpectrumKind::from_name(name), kind);
            assert_eq!(kind.name(), name);
            let padded = format!("  {}  ", name.to_uppercase());
            assert_eq!(SpectrumKind::from_name(&padded), kind);
        }
        assert_eq!(SpectrumKind::from_name("peaks"), SpectrumKind::Caps);
        assert_eq!(SpectrumKind::from_name("unknown"), SpectrumKind::Caps);
        assert_eq!(SpectrumKind::from_name(""), SpectrumKind::Caps);
        assert_eq!(SpectrumKind::default(), SpectrumKind::Caps);

        let default_opts = SpectrumDrawOpts::default();
        assert_eq!(default_opts.kind, SpectrumKind::Caps);
        assert!(default_opts.peaks);
        assert!(!default_opts.mirror);
        assert_eq!(default_opts.phase, 0.0);

        let custom = SpectrumDrawOpts::new(SpectrumKind::Rings, COLORS);
        assert_eq!(custom.kind, SpectrumKind::Rings);
        assert_eq!(custom.colors, COLORS);
        assert!(custom.peaks);
        assert!(!custom.mirror);
        assert_eq!(custom.phase, 0.0);
    }

    // ---- 8 样式绘制 ----------------------------------------------------------

    #[test]
    fn all_styles_draw_nonempty_deterministic_and_single_width() {
        let bands = sample_bands();
        let peaks = sample_peaks();
        for kind in SpectrumKind::ALL {
            for (w, h) in [(12u16, 4u16), (24, 6), (32, 7)] {
                let area = Rect::new(0, 0, w, h);
                let o = opts(kind, true, false, 0.37);
                let mut first = Buffer::empty(area);
                draw_spectrum(&mut first, area, &bands, &peaks, &o);
                let mut second = Buffer::empty(area);
                draw_spectrum(&mut second, area, &bands, &peaks, &o);
                assert_eq!(
                    snapshot(&first),
                    snapshot(&second),
                    "{kind:?} {w}x{h} 应确定性"
                );
                let mut count = 0usize;
                for (row, line) in first.content.chunks(w as usize).enumerate() {
                    for (col, cell) in line.iter().enumerate() {
                        let symbol = cell.symbol();
                        assert!(
                            UnicodeWidthStr::width(symbol) <= 1,
                            "{kind:?} {w}x{h} 输出宽字符 {symbol:?} at ({col},{row})"
                        );
                        if symbol != " " {
                            count += 1;
                        }
                    }
                }
                assert!(count > 0, "{kind:?} {w}x{h} 应非空");
            }
        }
    }

    #[test]
    fn eight_styles_produce_distinct_output() {
        let bands = sample_bands();
        let peaks = sample_peaks();
        for (w, h) in [(12u16, 4u16), (32, 7)] {
            let area = Rect::new(0, 0, w, h);
            let mut rendered: Vec<(SpectrumKind, Vec<(String, Color, Color)>)> = Vec::new();
            for kind in SpectrumKind::ALL {
                let mut buf = Buffer::empty(area);
                draw_spectrum(
                    &mut buf,
                    area,
                    &bands,
                    &peaks,
                    &opts(kind, true, false, 0.37),
                );
                rendered.push((kind, snapshot(&buf)));
            }
            for i in 0..rendered.len() {
                for j in (i + 1)..rendered.len() {
                    assert_ne!(
                        rendered[i].1, rendered[j].1,
                        "{w}x{h} {:?} 与 {:?} 的输出应有区分",
                        rendered[i].0, rendered[j].0
                    );
                }
            }
        }
    }

    #[test]
    fn peaks_flag_controls_peak_markers_and_peak_color() {
        let bands = vec![0.2f32; 12];
        let peaks = vec![0.9f32; 12];

        // caps：开时 row 0 画 peak 色 ●；关时没有 ●/○/▀ 且输出不同。
        let area = Rect::new(0, 0, 12, 6);
        let mut on = Buffer::empty(area);
        draw_spectrum(
            &mut on,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Caps, true, false, 0.0),
        );
        let mut off = Buffer::empty(area);
        draw_spectrum(
            &mut off,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Caps, false, false, 0.0),
        );
        assert_ne!(snapshot(&on), snapshot(&off));
        for col in 0..12usize {
            let cell = &on.content[col];
            assert_eq!(cell.symbol(), "●");
            assert_eq!(cell.fg, PEAK);
        }
        assert!(off
            .content
            .iter()
            .all(|cell| !matches!(cell.symbol(), "●" | "○" | "▀")));

        // dots：● 末点加亮为 peak 色，○ 峰值帽为 peak 色；关时无 ○。
        let mut dots_on = Buffer::empty(area);
        draw_spectrum(
            &mut dots_on,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Dots, true, false, 0.0),
        );
        let mut dots_off = Buffer::empty(area);
        draw_spectrum(
            &mut dots_off,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Dots, false, false, 0.0),
        );
        assert_ne!(snapshot(&dots_on), snapshot(&dots_off));
        for col in 0..12usize {
            let cap = &dots_on.content[col];
            assert_eq!(cap.symbol(), "○");
            assert_eq!(cap.fg, PEAK);
            let tip = &dots_on.content[5 * 12 + col];
            assert_eq!(tip.symbol(), "●");
            assert_eq!(tip.fg, PEAK);
        }
        assert!(dots_off.content.iter().all(|cell| cell.symbol() != "○"));

        // blocks：▀ 峰值帽为 peak 色；关时无 ▀。
        let mut blocks_on = Buffer::empty(area);
        draw_spectrum(
            &mut blocks_on,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Blocks, true, false, 0.0),
        );
        let mut blocks_off = Buffer::empty(area);
        draw_spectrum(
            &mut blocks_off,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Blocks, false, false, 0.0),
        );
        assert_ne!(snapshot(&blocks_on), snapshot(&blocks_off));
        for col in 0..12usize {
            let cap = &blocks_on.content[col];
            assert_eq!(cap.symbol(), "▀");
            assert_eq!(cap.fg, PEAK);
        }
        assert!(blocks_off.content.iter().all(|cell| cell.symbol() != "▀"));

        // 其余样式不受 peaks 开关影响。
        for kind in [
            SpectrumKind::Bars,
            SpectrumKind::Mirror,
            SpectrumKind::Wave,
            SpectrumKind::Vector,
            SpectrumKind::Rings,
        ] {
            let mut a = Buffer::empty(area);
            draw_spectrum(&mut a, area, &bands, &peaks, &opts(kind, true, false, 0.3));
            let mut b = Buffer::empty(area);
            draw_spectrum(&mut b, area, &bands, &peaks, &opts(kind, false, false, 0.3));
            assert_eq!(snapshot(&a), snapshot(&b), "{kind:?} 不应受 peaks 开关影响");
        }
    }

    #[test]
    fn mirror_flag_and_mirror_style() {
        let bands = sample_bands();
        let peaks = sample_peaks();
        let area = Rect::new(0, 0, 12, 6);
        for kind in [
            SpectrumKind::Caps,
            SpectrumKind::Bars,
            SpectrumKind::Dots,
            SpectrumKind::Blocks,
        ] {
            let mut plain = Buffer::empty(area);
            draw_spectrum(
                &mut plain,
                area,
                &bands,
                &peaks,
                &opts(kind, true, false, 0.0),
            );
            let mut mirrored = Buffer::empty(area);
            draw_spectrum(
                &mut mirrored,
                area,
                &bands,
                &peaks,
                &opts(kind, true, true, 0.0),
            );
            assert_ne!(
                snapshot(&plain),
                snapshot(&mirrored),
                "{kind:?} mirror 应改变输出"
            );
        }

        // bars 镜像：H 为偶数时上下占用对称。
        let (w, h) = (12usize, 6usize);
        let mut bars = Buffer::empty(area);
        draw_spectrum(
            &mut bars,
            area,
            &bands,
            &peaks,
            &opts(SpectrumKind::Bars, false, true, 0.0),
        );
        let mut mirrored_cells = 0usize;
        for col in 0..w {
            for row in 0..h / 2 {
                let top_blank = bars.content[row * w + col].symbol() == " ";
                let bottom_blank = bars.content[(h - 1 - row) * w + col].symbol() == " ";
                assert_eq!(top_blank, bottom_blank, "bars mirror ({col},{row}) 应对称");
                if !top_blank {
                    mirrored_cells += 1;
                }
            }
        }
        assert!(mirrored_cells > 0);

        // mirror 样式：低频居中、左右对称。
        let mirror_area = Rect::new(0, 0, 12, 5);
        let low_bands = [1.0f32, 0.0, 0.0, 0.0];
        let mut mirrored = Buffer::empty(mirror_area);
        draw_spectrum(
            &mut mirrored,
            mirror_area,
            &low_bands,
            &[],
            &opts(SpectrumKind::Mirror, false, false, 0.0),
        );
        let mw = 12usize;
        let mh = 5usize;
        let col_count = |col: usize| -> usize {
            (0..mh)
                .filter(|row| mirrored.content[row * mw + col].symbol() != " ")
                .count()
        };
        assert!(col_count(0) == 0 && col_count(mw - 1) == 0, "高频两端无柱");
        assert!(
            col_count(mw / 2 - 1) > 0 && col_count(mw / 2) > 0,
            "低频居中"
        );
        assert!(col_count(mw / 2) >= col_count(1));
        for row in 0..mh {
            for col in 0..mw / 2 {
                let left = &mirrored.content[row * mw + col];
                let right = &mirrored.content[row * mw + (mw - 1 - col)];
                assert_eq!(
                    left.symbol(),
                    right.symbol(),
                    "mirror 样式左右对称 ({row},{col})"
                );
                assert_eq!(left.fg, right.fg, "mirror 样式左右颜色一致 ({row},{col})");
            }
        }
    }

    #[test]
    fn gradient_colors_follow_low_mid_high_and_peak() {
        // 8x4 全满竖柱：底行 f = 1 - 3.5/4 = 0.125（low→mid），
        // 顶行 f = 1 - 0.5/4 = 0.875（mid→high）。期望值按原型 mix 规则手算。
        let full = vec![1.0f32; 8];
        let area = Rect::new(0, 0, 8, 4);
        let mut bars = Buffer::empty(area);
        draw_spectrum(
            &mut bars,
            area,
            &full,
            &[],
            &opts(SpectrumKind::Bars, false, false, 0.0),
        );
        let expected_bottom = Color::Rgb(13, 79, 169);
        let expected_top = Color::Rgb(182, 103, 28);
        for col in 0..8usize {
            assert_eq!(bars.content[3 * 8 + col].symbol(), "█");
            assert_eq!(bars.content[3 * 8 + col].fg, expected_bottom);
            assert_eq!(bars.content[col].symbol(), "█");
            assert_eq!(bars.content[col].fg, expected_top);
            assert_ne!(bars.content[2 * 8 + col].fg, expected_bottom);
            assert_ne!(bars.content[1 * 8 + col].fg, expected_top);
        }
        assert!(bars.content.iter().all(|cell| cell.fg != PEAK));

        // 自定义四色确实生效：换色后同一位置颜色随之改变。
        let mut swapped = Buffer::empty(area);
        let alt = [
            Color::Rgb(200, 10, 10),
            Color::Rgb(10, 200, 10),
            Color::Rgb(10, 10, 200),
            Color::Rgb(255, 255, 0),
        ];
        draw_spectrum(
            &mut swapped,
            area,
            &full,
            &[],
            &SpectrumDrawOpts {
                kind: SpectrumKind::Bars,
                peaks: false,
                mirror: false,
                colors: alt,
                phase: 0.0,
            },
        );
        assert_ne!(bars.content[3 * 8].fg, swapped.content[3 * 8].fg);
        assert_ne!(bars.content[0].fg, swapped.content[0].fg);

        // 峰值帽精确使用 colors[3]（peak 色）。
        let bands = vec![0.2f32; 8];
        let peaks = vec![0.9f32; 8];
        let tall = Rect::new(0, 0, 8, 6);
        let mut caps = Buffer::empty(tall);
        draw_spectrum(
            &mut caps,
            tall,
            &bands,
            &peaks,
            &opts(SpectrumKind::Caps, true, false, 0.0),
        );
        let caps_peaks: Vec<_> = caps
            .content
            .iter()
            .filter(|cell| cell.symbol() == "●")
            .collect();
        assert!(!caps_peaks.is_empty());
        assert!(caps_peaks.iter().all(|cell| cell.fg == PEAK));

        // 非 RGB 颜色不升格色深：只在两个端点色之间切换。
        let named = [Color::Red, Color::Green, Color::Blue, Color::Yellow];
        let mut named_bars = Buffer::empty(area);
        draw_spectrum(
            &mut named_bars,
            area,
            &full,
            &[],
            &SpectrumDrawOpts {
                kind: SpectrumKind::Bars,
                peaks: false,
                mirror: false,
                colors: named,
                phase: 0.0,
            },
        );
        for cell in &named_bars.content {
            assert!(
                matches!(cell.fg, Color::Red | Color::Green | Color::Blue),
                "命名色应保持色深，实际 {:?}",
                cell.fg
            );
        }
    }

    #[test]
    fn phase_animates_wave_vector_and_rings_only() {
        let bands = sample_bands();
        let peaks = sample_peaks();
        for kind in [
            SpectrumKind::Wave,
            SpectrumKind::Vector,
            SpectrumKind::Rings,
        ] {
            for (w, h) in [(12u16, 4u16), (32, 7)] {
                let area = Rect::new(0, 0, w, h);
                let mut base = Buffer::empty(area);
                let mut base_again = Buffer::empty(area);
                let mut shifted = Buffer::empty(area);
                let mut shifted_more = Buffer::empty(area);
                draw_spectrum(
                    &mut base,
                    area,
                    &bands,
                    &peaks,
                    &opts(kind, true, false, 0.0),
                );
                draw_spectrum(
                    &mut base_again,
                    area,
                    &bands,
                    &peaks,
                    &opts(kind, true, false, 0.0),
                );
                draw_spectrum(
                    &mut shifted,
                    area,
                    &bands,
                    &peaks,
                    &opts(kind, true, false, 0.45),
                );
                draw_spectrum(
                    &mut shifted_more,
                    area,
                    &bands,
                    &peaks,
                    &opts(kind, true, false, 0.9),
                );
                let s0 = snapshot(&base);
                assert_eq!(s0, snapshot(&base_again), "{kind:?} phase=0 应静态确定");
                let s1 = snapshot(&shifted);
                let s2 = snapshot(&shifted_more);
                assert_ne!(s0, s1, "{kind:?} {w}x{h} phase 应驱动动画");
                assert_ne!(s1, s2, "{kind:?} {w}x{h} 不同 phase 应产生不同画面");
                assert_ne!(s0, s2, "{kind:?} {w}x{h} phase=0 与 0.9 应不同");
            }
        }

        // 其余 5 种静态样式忽略 phase。
        let area = Rect::new(0, 0, 24, 6);
        for kind in [
            SpectrumKind::Caps,
            SpectrumKind::Bars,
            SpectrumKind::Mirror,
            SpectrumKind::Dots,
            SpectrumKind::Blocks,
        ] {
            let mut a = Buffer::empty(area);
            draw_spectrum(&mut a, area, &bands, &peaks, &opts(kind, true, true, 0.0));
            let mut b = Buffer::empty(area);
            draw_spectrum(&mut b, area, &bands, &peaks, &opts(kind, true, true, 0.7));
            assert_eq!(snapshot(&a), snapshot(&b), "{kind:?} 不应受 phase 影响");
        }
    }

    // ---- 迷你频谱 ------------------------------------------------------------

    #[test]
    fn mini_spectrum_maps_width_and_uses_three_colors() {
        let colors = [LOW, MID, HIGH];
        let bands = [0.0f32, 1.0];
        let area = Rect::new(0, 0, 9, 1);
        let mut buf = Buffer::empty(area);
        draw_mini_spectrum(&mut buf, area, &bands, colors);
        let symbols: Vec<&str> = buf.content.iter().map(|cell| cell.symbol()).collect();
        assert_eq!(
            symbols,
            vec!["▁", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"],
            "迷你频谱应按列宽线性插值映射 8 档块字符"
        );
        assert_eq!(buf.content[0].fg, LOW, "首列应为 low 色");
        assert_eq!(buf.content[8].fg, HIGH, "末列应为 high 色");
        assert_ne!(buf.content[4].fg, LOW);
        assert_ne!(buf.content[4].fg, HIGH);
        for cell in &buf.content {
            assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
        }

        // 确定性
        let mut again = Buffer::empty(area);
        draw_mini_spectrum(&mut again, area, &bands, colors);
        assert_eq!(snapshot(&buf), snapshot(&again));

        // 不同宽度（6/10/14/16 列）均可绘制且每列都有字符。
        let sample = sample_bands();
        for w in [1u16, 6, 10, 14, 16] {
            let strip = Rect::new(0, 0, w, 1);
            let mut strip_buf = Buffer::empty(strip);
            draw_mini_spectrum(&mut strip_buf, strip, &sample, colors);
            assert_eq!(strip_buf.content.len(), w as usize);
            for cell in &strip_buf.content {
                assert_ne!(cell.symbol(), " ");
                assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
            }
            let mut strip_again = Buffer::empty(strip);
            draw_mini_spectrum(&mut strip_again, strip, &sample, colors);
            assert_eq!(
                snapshot(&strip_buf),
                snapshot(&strip_again),
                "宽 {w} 应静态确定"
            );
        }

        // 高度大于 1：只使用首行，其余行清为空白。
        let two_rows = Rect::new(0, 0, 6, 2);
        let mut tall = Buffer::empty(two_rows);
        draw_mini_spectrum(&mut tall, two_rows, &sample, colors);
        assert!(tall.content[..6].iter().all(|cell| cell.symbol() != " "));
        assert!(tall.content[6..].iter().all(|cell| cell.symbol() == " "));
    }

    #[test]
    fn mini_spectrum_handles_zero_size_empty_and_bad_input() {
        for area in [
            Rect::new(0, 0, 0, 0),
            Rect::new(0, 0, 0, 3),
            Rect::new(0, 0, 8, 0),
        ] {
            let mut buf = sentinel_buffer(8, 3);
            let before = snapshot(&buf);
            draw_mini_spectrum(&mut buf, area, &sample_bands(), [LOW, MID, HIGH]);
            assert_eq!(snapshot(&buf), before, "零尺寸区域不应写入");
        }
        let area = Rect::new(0, 0, 8, 1);
        let mut empty = Buffer::empty(area);
        draw_mini_spectrum(&mut empty, area, &[], [LOW, MID, HIGH]);
        assert!(empty.content.iter().all(|cell| cell.symbol() == "▁"));

        let mut bad = Buffer::empty(area);
        let bad_bands = [f32::NAN, f32::INFINITY, -2.0, 3.0];
        draw_mini_spectrum(&mut bad, area, &bad_bands, [LOW, MID, HIGH]);
        for cell in &bad.content {
            assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
        }
    }

    // ---- 裁剪、边界与安全性 --------------------------------------------------

    #[test]
    fn drawing_stays_inside_area_and_preserves_background() {
        let bands = sample_bands();
        let peaks = sample_peaks();
        let (bw, bh) = (12usize, 6usize);
        let area = Rect::new(2, 1, 8, 4);
        for kind in SpectrumKind::ALL {
            let mut buf = sentinel_buffer(bw as u16, bh as u16);
            let before = snapshot(&buf);
            draw_spectrum(
                &mut buf,
                area,
                &bands,
                &peaks,
                &opts(kind, true, true, 0.37),
            );
            let after = snapshot(&buf);
            for row in 0..bh {
                for col in 0..bw {
                    let inside = col >= area.x as usize
                        && col < (area.x + area.width) as usize
                        && row >= area.y as usize
                        && row < (area.y + area.height) as usize;
                    let index = row * bw + col;
                    if inside {
                        assert_eq!(
                            after[index].2,
                            Color::Blue,
                            "{kind:?} 应保留背景色 ({col},{row})"
                        );
                    } else {
                        assert_eq!(
                            before[index], after[index],
                            "{kind:?} 不应覆盖区域外单元格 ({col},{row})"
                        );
                    }
                }
            }
        }

        // 区域越出缓冲区：不 panic，只改交集内单元格，完全在外时保持哨兵。
        for kind in SpectrumKind::ALL {
            for clipped in [
                Rect::new(8, 4, 10, 10),
                Rect::new(0, 0, 20, 20),
                Rect::new(11, 5, 3, 3),
                Rect::new(30, 30, 4, 4),
            ] {
                let mut buf = sentinel_buffer(10, 5);
                draw_spectrum(
                    &mut buf,
                    clipped,
                    &bands,
                    &peaks,
                    &opts(kind, true, false, 0.2),
                );
                let outside_all = u32::from(clipped.x) >= 10 || u32::from(clipped.y) >= 5;
                if outside_all {
                    assert!(
                        buf.content
                            .iter()
                            .all(|cell| cell.symbol() == "x" && cell.fg == Color::Yellow),
                        "{kind:?} 完全在外的区域不应改动缓冲"
                    );
                }
            }
        }

        // 迷你频谱同样只在区域内写入并保留背景。
        let mut mini = sentinel_buffer(12, 3);
        let before = snapshot(&mini);
        let mini_area = Rect::new(9, 1, 8, 2);
        draw_mini_spectrum(&mut mini, mini_area, &bands, [LOW, MID, HIGH]);
        let after = snapshot(&mini);
        for row in 0..3usize {
            for col in 0..12usize {
                let inside = col >= 9 && row >= 1;
                let index = row * 12 + col;
                if inside {
                    assert_eq!(after[index].2, Color::Blue);
                } else {
                    assert_eq!(
                        before[index], after[index],
                        "迷你频谱覆盖区域外 ({col},{row})"
                    );
                }
            }
        }
        assert!(
            mini.content[12 + 9].symbol() != " ",
            "迷你频谱应写入区域首行"
        );
    }

    #[test]
    fn zero_size_empty_bands_and_all_zero_are_safe() {
        let bands = sample_bands();
        let peaks = sample_peaks();
        let mini_colors = [LOW, MID, HIGH];

        for kind in SpectrumKind::ALL {
            let mut zero = Buffer::empty(Rect::new(0, 0, 0, 0));
            draw_spectrum(
                &mut zero,
                Rect::new(0, 0, 0, 0),
                &bands,
                &peaks,
                &opts(kind, true, true, 0.0),
            );
            draw_mini_spectrum(&mut zero, Rect::new(0, 0, 0, 0), &bands, mini_colors);
            assert!(zero.content.is_empty());

            let mut buf = sentinel_buffer(8, 3);
            let before = snapshot(&buf);
            draw_spectrum(
                &mut buf,
                Rect::new(0, 0, 0, 3),
                &bands,
                &peaks,
                &opts(kind, true, true, 0.0),
            );
            draw_spectrum(
                &mut buf,
                Rect::new(0, 0, 8, 0),
                &bands,
                &peaks,
                &opts(kind, true, true, 0.0),
            );
            draw_mini_spectrum(&mut buf, Rect::new(0, 0, 8, 0), &bands, mini_colors);
            draw_mini_spectrum(&mut buf, Rect::new(0, 0, 0, 3), &bands, mini_colors);
            assert_eq!(snapshot(&buf), before, "{kind:?} 零宽/零高不应写入");
        }

        // 空 bands：全部样式不 panic；再叠加非空 peaks 也不 panic。
        let area = Rect::new(0, 0, 12, 4);
        for kind in SpectrumKind::ALL {
            let mut buf = Buffer::empty(area);
            draw_spectrum(&mut buf, area, &[], &[], &opts(kind, true, true, 0.3));
            for cell in &buf.content {
                assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
            }
            let mut with_peaks = Buffer::empty(area);
            draw_spectrum(
                &mut with_peaks,
                area,
                &[],
                &peaks,
                &opts(kind, true, false, 0.3),
            );
            for cell in &with_peaks.content {
                assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
            }
        }
        let mut mini = Buffer::empty(Rect::new(0, 0, 12, 1));
        draw_mini_spectrum(&mut mini, Rect::new(0, 0, 12, 1), &[], mini_colors);
        assert!(mini.content.iter().all(|cell| cell.symbol() == "▁"));

        // 全 0：柱状类清空为空白；波形/矢量/径向仍安全绘制基线/图形。
        let zeros = vec![0.0f32; 16];
        for kind in [
            SpectrumKind::Caps,
            SpectrumKind::Bars,
            SpectrumKind::Mirror,
            SpectrumKind::Dots,
            SpectrumKind::Blocks,
        ] {
            let mut buf = sentinel_buffer(12, 4);
            draw_spectrum(
                &mut buf,
                area,
                &zeros,
                &zeros,
                &opts(kind, true, false, 0.0),
            );
            assert!(
                buf.content.iter().all(|cell| cell.symbol() == " "),
                "{kind:?} 全 0 时应清空为空白"
            );
        }
        for kind in [
            SpectrumKind::Wave,
            SpectrumKind::Vector,
            SpectrumKind::Rings,
        ] {
            let mut buf = Buffer::empty(area);
            draw_spectrum(
                &mut buf,
                area,
                &zeros,
                &zeros,
                &opts(kind, true, false, 0.0),
            );
            assert!(
                buf.content.iter().any(|cell| cell.symbol() != " "),
                "{kind:?} 全 0 仍应绘制基线/图形"
            );
        }
    }

    #[test]
    fn non_finite_and_out_of_range_inputs_do_not_panic() {
        let bands = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            5.0,
            -3.0,
            0.5,
            1.0,
            0.0,
        ];
        let peaks = [f32::NAN, 2.0, f32::INFINITY, -1.0, 0.7, 0.4, 1.5, 0.2];
        for kind in SpectrumKind::ALL {
            for mirror in [false, true] {
                for phase in [0.0f32, f32::NAN, f32::INFINITY, -0.75] {
                    for (w, h) in [(12u16, 4u16), (32, 7)] {
                        let area = Rect::new(0, 0, w, h);
                        let mut buf = Buffer::empty(area);
                        draw_spectrum(
                            &mut buf,
                            area,
                            &bands,
                            &peaks,
                            &opts(kind, true, mirror, phase),
                        );
                        for cell in &buf.content {
                            assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
                        }
                    }
                }
            }
        }

        // 非有限 phase 等价于 phase=0（静态确定）。
        let sample = sample_bands();
        let area = Rect::new(0, 0, 12, 4);
        for kind in [
            SpectrumKind::Wave,
            SpectrumKind::Vector,
            SpectrumKind::Rings,
        ] {
            let mut base = Buffer::empty(area);
            draw_spectrum(
                &mut base,
                area,
                &sample,
                &[],
                &opts(kind, false, false, 0.0),
            );
            for bad_phase in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut buf = Buffer::empty(area);
                draw_spectrum(
                    &mut buf,
                    area,
                    &sample,
                    &[],
                    &opts(kind, false, false, bad_phase),
                );
                assert_eq!(
                    snapshot(&base),
                    snapshot(&buf),
                    "{kind:?} 非有限 phase 应回退静态"
                );
            }
        }
    }

    #[test]
    fn redraw_clears_stale_glyphs_inside_area() {
        let bands = sample_bands();
        let area = Rect::new(0, 0, 12, 4);
        let mut buf = Buffer::empty(area);
        draw_spectrum(
            &mut buf,
            area,
            &bands,
            &sample_peaks(),
            &opts(SpectrumKind::Wave, true, false, 0.5),
        );
        assert!(buf.content.iter().any(|cell| cell.symbol() != " "));
        let zeros = vec![0.0f32; 16];
        draw_spectrum(
            &mut buf,
            area,
            &zeros,
            &zeros,
            &opts(SpectrumKind::Bars, true, false, 0.0),
        );
        assert!(
            buf.content.iter().all(|cell| cell.symbol() == " "),
            "重绘应在区域内清除旧字符"
        );
    }

    #[test]
    fn redraw_clears_stale_bold_skip_and_wide_glyph_attributes() {
        use ratatui::style::Modifier;

        let make_stale = |w: u16, h: u16| -> Buffer {
            let mut buf = sentinel_buffer(w, h);
            for (index, cell) in buf.content.iter_mut().enumerate() {
                cell.set_symbol(if index % 2 == 0 { "界" } else { "x" });
                cell.set_fg(Color::Yellow);
                cell.set_bg(Color::Blue);
                cell.modifier = Modifier::BOLD | Modifier::UNDERLINED;
                cell.set_skip(true);
            }
            buf
        };

        let area = Rect::new(0, 0, 12, 4);
        let assert_clean = |kind: &str, buf: &Buffer| {
            for cell in &buf.content {
                assert_eq!(cell.bg, Color::Blue, "{kind}: 应保留调用方背景色");
                assert!(
                    cell.modifier.is_empty(),
                    "{kind}: stale modifier 不应残留: {:?}",
                    cell.modifier
                );
                assert!(!cell.skip, "{kind}: stale skip 标记不应残留");
                assert!(
                    UnicodeWidthStr::width(cell.symbol()) <= 1,
                    "{kind}: 宽字符残留 {:?}",
                    cell.symbol()
                );
            }
            for cell in buf.content.iter().filter(|cell| cell.symbol() == " ") {
                assert_eq!(cell.fg, Color::Reset, "{kind}: 空白格前景色应重置");
            }
        };

        // 全 0 的柱状类只做清空：旧宽字符/BOLD/skip 全部消失，背景保留。
        let zeros = vec![0.0f32; 16];
        for kind in [
            SpectrumKind::Caps,
            SpectrumKind::Bars,
            SpectrumKind::Mirror,
            SpectrumKind::Dots,
            SpectrumKind::Blocks,
        ] {
            let mut buf = make_stale(12, 4);
            draw_spectrum(
                &mut buf,
                area,
                &zeros,
                &zeros,
                &opts(kind, true, false, 0.0),
            );
            assert!(
                buf.content.iter().all(|cell| cell.symbol() == " "),
                "{kind:?}: 全 0 应清空"
            );
            assert_clean(&format!("{kind:?} clear"), &buf);
        }

        // 有数据的 8 种样式：重绘格与保留空白格都不残留旧属性。
        let bands = sample_bands();
        let peaks = sample_peaks();
        for kind in SpectrumKind::ALL {
            let mut buf = make_stale(12, 4);
            draw_spectrum(
                &mut buf,
                area,
                &bands,
                &peaks,
                &opts(kind, true, true, 0.3),
            );
            assert_clean(&format!("{kind:?} draw"), &buf);
        }

        // 迷你频谱同样清掉交集内旧属性并保留背景；交集外的行保持原样。
        let mut mini = make_stale(12, 3);
        draw_mini_spectrum(&mut mini, Rect::new(0, 0, 12, 1), &bands, [LOW, MID, HIGH]);
        for row in 0..3usize {
            for col in 0..12usize {
                let cell = &mini.content[row * 12 + col];
                assert_eq!(cell.bg, Color::Blue);
                if row == 0 {
                    assert!(
                        cell.modifier.is_empty(),
                        "mini stale modifier: {:?}",
                        cell.modifier
                    );
                    assert!(!cell.skip, "mini stale skip");
                    assert!(UnicodeWidthStr::width(cell.symbol()) <= 1);
                } else {
                    assert_eq!(
                        cell.modifier,
                        Modifier::BOLD | Modifier::UNDERLINED,
                        "mini 区域外 modifier 不应改动"
                    );
                    assert!(cell.skip, "mini 区域外 skip 不应改动");
                }
            }
        }
    }
}
