# ymp 技术文档

[返回中文 README](../../README.md) · [English Technical Documentation](../en-US/technical.md) · [版权与许可声明](license.md)

> 适用版本：ymp 0.0.2（macOS 13+）

## 1. 概览

ymp 使用 Rust 编写，界面基于 ratatui 0.29 与 crossterm 0.28，运行形态是「后台会话守护进程 + 可脱离/重连的 TUI 客户端」。主要依赖：Symphonia（解码）、cpal/CoreAudio（输出）、lofty（标签/歌词/ReplayGain 标签）、rustfft（频谱分析）、image（封面/背景图缩放与编码）、serde/serde_json、toml_edit（保注释配置写回）。不依赖 ffmpeg 或外部播放器。

设计目标：本地音乐库、不接第三方音乐平台；后台持续播放；音频回调无锁无分配；Kitty 图形优先并做好回退；配置集中到 `~/.config/ym/ymp/` 且可迁移；鼠标与键盘都能完整操作；仅适配 macOS。

## 2. 模块结构

```text
src/main.rs            入口路由：--daemon-internal / 信息类 / CLI 控制 / 裸 UI / --render / --selftest
src/cli.rs             CLI 解析、精简子命令、彩色帮助/版本/错误、探针输出
src/config.rs          Config 模型/默认值/校验、路径规则、旧配置迁移、保注释写回 helper
src/theme.rs           35 token 主题、4 套内置配色、主题 TOML 解析、背景图配置/写回
src/term.rs            非阻塞终端探测（kitty/iTerm2/背景/单元格/tmux/ssh）
src/guide.rs           终端安装引导数据与一次性状态
src/graphics.rs        CoverTarget/sync 状态机、Kitty/iTerm2/blocks 后端、封面缓存/请求代次、负 z 支持
src/backend.rs         RealSessionBackend：串起 AudioEngine、曲库扫描/索引、事件桥与频谱泵
src/core/              纯逻辑：track/mode/history/queue/rng/view/library/index/cover_probe/playlist/lyrics
src/audio/
  ring.rs              SPSC PCM/marker/callback 事件 ring 与 lock-free tap
  shared.rs            跨线程原子状态、Cue/Marker、播放状态
  render.rs            输出回调核心：无锁/无分配渲染、可听时间线、增益/淡出、采样转换
  worker.rs            解码 worker：Load/Seek/预载/无缝切换/generation 丢弃过期任务
  decoder.rs           Symphonia 解码 + 重采样封装
  resampler.rs         固定相位窗函数 sinc 重采样器
  dsp.rs               音量曲线/平滑/ReplayGain/下混/限幅
  replaygain.rs        lofty 读取 ReplayGain 标签
  alac.rs              macOS AudioToolbox/ExtAudioFile 原生 ALAC 解码
  output.rs            OutputBackend 抽象、CpalOutput（CoreAudio）与虚拟输出
  engine.rs            AudioEngine 线程、命令/事件/状态 API
  compat.rs            兼容旧 0.0.1 Player API 的轻量壳
src/daemon/
  protocol.rs          协议版本/握手/RPC 命令与事件/StatusSnapshot/LibraryView/Spectrum
  backend.rs           SessionBackend trait 与 BackendCommand/BackendEvent
  actor.rs             会话 actor 状态机：队列、播放状态、快照去抖保存、错误跳曲保护
  server.rs            会话 Unix socket 服务、单实例 flock、权限、广播、会话列表
  client.rs            SessionClient（hello/request/status/library/事件/频谱）
  runtime.rs           --daemon-internal、拉起/重连守护进程、setsid 与信号
  snapshot.rs          会话快照原子读写/损坏容错
  spectrum.rs          守护进程侧频谱分析器（FFT→对数频段）
  playlist.rs          会话侧播放列表操作
src/tui/
  mod.rs / app.rs      TUI 入口、事件循环、daemon 客户端、鼠标/键盘路由、背景集成
  layout.rs            响应式布局、分栏/折叠/队列面板/封面包裹舞台几何
  model.rs             客户端状态、下钻栈、过滤、队列、设置/浮层状态
  actions.rs           57 个可配置动作实现与 RPC 调用
  input.rs             键名候选解析（space/修饰键/大小写）
  overlay.rs / help.rs / palette.rs   浮层栈、命中几何、帮助与命令面板
  file_picker.rs       yazi 风格文件/文件夹树选择器（状态/读取/过滤/预览/命中）
  settings.rs          设置页行模型、控件与持久化命令
  background.rs        背景图转码缓存、fit/scale/position/dim、Kitty 独立图层
  cover.rs             封面前端引擎：异步加载、代次、缓存、按假目标同步与遮挡策略
  spectrum.rs          客户端频谱平滑/衰减
  draw/*               顶栏/列表/舞台/队列/底栏/浮层/设置/文件选择器/页面绘制
  style.rs / strings.rs / text.rs / anim.rs  主题调色板、字形档、文案、宽度工具、动效
src/app.rs, ui.rs, model.rs, scan.rs, spectrum.rs, selftest.rs   旧版 0.0.1 UI 与 --selftest 保留的兼容代码
```

## 3. 会话守护进程与协议

- 每个会话名（`[A-Za-z0-9._-]{1,64}`，默认 `default`）对应一个守护进程、一个 Unix socket（`~/.local/state/ym/ymp/run/<name>.sock`，路径过长时回退 `/tmp/ym-<uid>/ymp/`）、一个单实例 `flock` 与一个快照文件 `sessions/<name>.json`；运行目录 0700、socket 0600。
- 守护进程不持有终端 fd；`SIGTERM` 优雅保存后退出，`SIGINT`/`SIGHUP` 忽略；UI 关闭不会停止播放。`session.background=true` 时无 UI 且非 playing 持续超过 `idle_exit_secs`（0 表示永不）自动退出并保存。
- 协议基于 Unix socket 的 JSON Lines，每条消息带协议版本 `v=1`。握手：
  - 客户端：`{"type":"hello","v":1,"protocol":1,"app_version":"0.0.2","role":"ui"|"ctl"}`
  - 服务端：`hello_ok` 或 `hello_error`（版本不匹配明确拒绝，不杀旧会话）。
- 请求：`{"type":"request","v":1,"id":N,"cmd":"...",...}`。RPC 支持 `status`、`play`、`pause`、`toggle`、`stop`、`next`、`prev`、`seek`、`volume`、`mute`、`mode`、`repeat`、`queue`（list/add/next/remove/move/clear/play）、`playlist`（list/show/save/play/remove）、`library`、`set_library_roots`、`sessions`、`quit` 等（CLI 仅暴露常用子集，TUI 使用完整能力）。
- 事件广播：`status`（包含 `buffering`）、`queue`、`library_updated`（仅发 UI 角色，轻量摘要 `roots/track_count/errors/scanning`，UI 收到后重新 `library()` 拉完整快照）、`notice`（kind/message）、`shutdown`（reason）、`spectrum`（`bands: [f32; spectrum_bands]`，0..1，低频在前）。
- 会话 actor 负责播放状态、队列、快照保存与后端事件：自然播完推进、`repeat` 语义、曲目级错误自动跳下一首、连续失败达到队列长度时停止并保留错误（输出设备错误不跳歌）。状态快照原子写（去抖 150ms + 定时 `autosave_secs` + 退出必写），恢复时缺失路径剔除、位置夹取，默认恢复为暂停态（`restore_playback=true` 才自动播放）。
- 守护进程启动通过同二进制隐藏入口 `ymp --daemon-internal --session NAME`（`setsid` 脱离控制终端，stdio 重定向到日志或 `/dev/null`）；客户端先尝试连接，不存在时由 `daemon::ensure_daemon_session` 拉起并等待 ready。
- 真实后端 `RealSessionBackend` 持有 `AudioEngine`、曲库快照/扫描线程与事件桥：启动先读索引缓存立即可用，后台用 `scan_and_cache` 增量扫描并触发 `library_updated`，不覆盖播放队列。频谱泵仅在至少一个 UI 客户端连接且状态为 playing 时读取 `AudioEngine::tap()` 并用 `output_rate()` 计算 FFT，无 UI/暂停/停止时不计算不发送。

## 4. 音频引擎

### 数据流

```text
解码 worker（按需加载/预载下一曲/seek 复用 decoder）
  Symphonia 解码 / 原生 AudioToolbox 解码 ALAC
  → 立体声 f32（多声道下混、单声道复制）
  → 必要时窗口 sinc 重采样
  → ReplayGain（每曲增益/限幅）
  → SPSC PCM ring（约 decode_ahead_ms 预读）
输出回调（cpal/CoreAudio，无锁、无分配、无 I/O）
  → 音量曲线/25ms 平滑/暂停淡出/硬限幅/采样格式转换
  → 写输出 + 写 lock-free tap ring
  → 更新可听时间线、位置、结束/欠载事件
```

- 旧版线性重采样与回调内互斥锁全部移除；ring/tap 为自实现无锁结构（无新增外部依赖）。
- **无缝播放**：当前曲剩余不足预载窗口时 worker 预解码下一首并接在 ring 后；同采样率样本连续（0 静音帧）。gapless 关闭时每曲按新采样率重建输出流并自动续播。
- **结束判定**：可听位置按设备时间线 `min(consumed, rendered_since_origin - latency)` 计算；暂停冻结；欠载静音推进设备时间但不计入已播帧。曲线结束事件在真实播放完毕后发出，避免提前切歌；`repeat=one` 由会话层处理。
- **Seek**：worker 复用已打开 decoder 做精确 seek 并 flush ring/重采样器，快速连续 seek 由 generation 丢弃旧请求，确认最后一次目标；暂停中 seek 保持暂停；worker 完成前不阻塞引擎/UI。
- **重采样**：固定相位窗函数 sinc（high/medium 两档，Blackman-Harris 窗、相位表线性插值），补偿群延迟并在曲末 flush 精确帧数；仅在源采样率与输出不一致时使用。
- **音量与 ReplayGain**：`volume_curve = perceptual`（默认 `(v/100)^3`）或 `linear`，一阶平滑时间常数约 25ms 并按输出采样率归一；`replaygain = off|track|album` + preamp + clipping 保护，换曲用约 20ms 斜坡。
- **下混**：单声道复制；Symphonia 按声道布局，原生路径按位置矩阵（FL/FR 1.0、FC/环绕 -3dB、LFE 丢弃）下混到立体声。
- **设备与采样率**：列出/选择输出设备（名或 UID），缺失回退默认并提示；每秒检测默认设备变化并重建流续播；`sample_rate = auto` 优先用设备支持的源采样率，否则选默认/最近率并重采样，固定率则强制重采样。`output_buffer_ms` 超出设备支持范围时静默 clamp 到合法范围（异常范围回退默认缓冲），仅 `YMP_DEBUG=1` 写调试日志。
- **格式**：Symphonia 处理 mp3/flac/m4a(AAC)/wav/aiff/ogg/opus 等；ALAC 通过 macOS AudioToolbox ExtAudioFile 解码（并保留 Symphonia ALAC 兜底）；本机 macOS 26 的 Opus 由 AudioToolbox 解码，旧版系统可能不支持。解码失败发 Error 事件，会话层提示并自动跳下一首。
- **限制**：`crossfade_ms > 0` 未实现，启动/更新时告警回退 gapless；真实听感、设备热插拔与延迟精度仍建议真机验证。

## 5. 曲库、索引、播放列表与歌词

- **扫描**：按 `[library]` 配置递归/深度、符号链接、隐藏项、忽略目录与扩展名（默认 `mp3 flac m4a aac alac wav aiff ogg oga opus`）；并行提取线程数 `metadata_threads`（0 自动，上限 8）；只读当前目录元数据，不递归封面。
- **封面懒引用**：扫描用头部探测判断内嵌封面存在性（FLAC PICTURE、ID3v2 APIC/PIC、MP4 covr、WAV/AIFF id3、Ogg 头 128KiB best-effort），`CoverRef::{None,Embedded{path,index},Loose{path}}` 仅存引用，不读取图片负载；松散封面按目录缓存查找。
- **排序与分组**：默认 album（忽略大小写）→ disc_no → track_no（缺失排后）→ title（忽略大小写）→ path；支持 `[library] sort` 与 `sort_reverse`；视图 All / Albums / Artists / Folders，艺术家下钻为专辑组，分组行可整组播放/入队。
- **索引缓存**：`~/.cache/ym/ymp/index.sqlite`（JSON 内容，可删除重建）按 path+mtime+size 复用元数据，`index_cache=false` 不读不写，损坏/版本不符自动忽略；二次启动先用缓存立即展示，再后台增量扫描。
- **播放列表**：`core::playlist` 实现 UTF-8 M3U/M3U8 解析/写入（`#EXTINF`、相对路径相对文件目录解析、缺失跳过统计、文件名校验防路径穿越）；存储于 `~/.config/ym/ymp/playlists/`。
- **歌词**：同目录同名 `.lrc`（不区分大小写）优先，其次内嵌歌词（Vorbis LYRICS / ID3 USLT）；解析多时间戳、`[offset:]`、`lyrics.offset_ms` 叠加、CRLF/BOM、纯文本行与非 UTF-8 lossy；输出当前行、滚动窗口与空态。正值 offset 按常见 LRC 语义提前显示。
- **错误处理**：损坏文件标记错误、不可读目录提示；自动跳过的连续失败保护见 `3。

## 6. 图形：封面、负 z 与背景图

### 封面状态机

- 每帧显式调用 `Graphics::sync(out, &CoverTarget, image)`（或 `sync_encoded`），包括 `CoverTarget::None`（无封面/隐藏/加载中/解码失败/窗口过小），不得只在封面可见时调用。
- `CoverKey` 包含内容标识 `CoverId`（内容哈希/来源标识，而不是曲目索引）、目标列行/像素尺寸、位置、后端、`z` 与布局版本；key 不变零流量，变化时先精确删除自己的旧 placement/image 再上传/放置。
- 只使用本会话自有 image/placement id 范围；退出调用 `clear_own` 仅清理自己的图，**任何路径都不发送 `d=A` 广播删除**。
- 异步封面请求带 generation/cover_id：`CoverRequestTracker` 丢弃迟到/乱序结果；`CoverCache` 两级 LRU（解码原图 + 按内容哈希/像素尺寸/后端缓存的编码结果），受 `cover_cache_items`/`cover_cache_mb` 限制。
- 硬约束：封面对应的 Kitty 负 z 图层位于文字与非默认背景色单元格之下，封面矩形内单元格必须保持默认背景且不写文字/边框，否则封面会被自己遮住；渲染测试对此有断言。

### Kitty 负 z 分层与回退

- `[graphics] kitty_z = auto|on|off`、`kitty_z_index`（默认 `-1100000000`，范围 -2147483648..0）。`on` 时上传命令附带 `z=...`；`auto` 依据终端白名单判断（当前白名单为空，等价按 `off` 处理）；tmux/SSH 下保守为 off。
- `on` 时弹窗/遮罩用不透明单元格背景直接盖住封面，开关零图形命令/零重传；`off` 时采用相交判定：浮层与封面矩形相交时隐藏封面（`CoverTarget::None` 精确删除），关闭后按缓存恢复重放。iTerm2 无法精确删除单图，用整矩形不透明覆盖；Blocks/Off 走纯文字重绘。
- 覆盖层按类型管理（modal/drawer/popover/palette/toast），焦点陷阱；底层界面保持可见（使用 dim 修饰而非纯黑铺底），错误 modal 优先且不覆盖顶栏/底栏。

### 背景图

- 配置来自主题 TOML 顶层 `background_image / background_fit / background_scale / background_position / background_x / background_y / background_dim`，解析后成为 `BackgroundSpec`；路径解析支持绝对路径、`~/` 与相对 `~/.config/ym/ymp/backgrounds/`。
- `src/tui/background.rs` 在原始图上按 `fit/scale/position/dim` 缩放裁剪/留透明边到终端像素尺寸，输出转码 PNG 缓存到 `~/.config/ym/ymp/backgrounds/.kitty/bg-<pathhash>-<variant>.png`（variant 含版本、源文件指纹、目标尺寸与参数）；命中直接复用，参数/尺寸变化重建，损坏缓存删除重建，每源图最多 4 变体、全目录最多 24 个文件。
- 渲染使用独立 image/placement id 与 `z = kitty_z_index - 900_000_000`（默认 `-2000000000`，低于封面），只在目标变化时上传一次；退出只删除自己的 image id。要求当前协议为 Kitty 且负 z 生效，否则跳过并一次性提示。
- 背景图启用时主界面大面积底层单元格使用终端默认背景以便透出壁纸，选中行/浮层仍保留实底保证可读；设置页导入或选择背景图会自动把 `[graphics] kitty_z = "on"` 保注释写回 `config.toml` 并即时应用。

## 7. 主题、配置与设置页

- **配置路径**：`YM_CONFIG_DIR` > `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`，工具子目录 `ymp/`；主配置 `config.toml`；旧 `~/.config/ymp/config` 的 `lang` 自动读取迁移，旧文件保留。`--config <FILE>` 可用于单次指定。
- **校验与写回**：未知键带行号警告一次；类型/范围错误退出码 2 并给出 `file:line: key`；`--lang`、主题切换、语言、设置页开关、背景图字段、`kitty_z` 自动启用等使用 `toml_edit` 保注释/其它键/顺序写回并原子替换；文件不存在时按需创建最小配置；损坏 TOML 不覆盖并提示。
- **主题**：35 个语义 token：`[bg] (base/surface/elevated/scrim/selection) [text] (primary/secondary/muted/inverse) [accent] (primary/secondary/tertiary) [state] (playing/selected/focus/danger/warning/success/info) [border] (subtle/strong/focus) [spectrum] (low/mid/high/peak) [lyrics] (current/past/future) [progress] (played/track/head/tick) [hint] (key/label)`。每个 token 含 24-bit HEX、ANSI256 与 ANSI16 回退。
- **内置主题**：`midnight`（Tokyo Night 冷蓝夜：`#1A1B26` 底、`#7AA2F7`/`#7DCFFF`/`#BB9AF7` 强调）、`glass`（Rosé Pine 透明友好，`bg.base=none`，`#1F1D2E` 表面、rose/iris/foam 强调）、`paper`（Gruvbox Light 暖纸，`#FBF1C7` 表面、暖强调）、`amber`（琥珀 CRT 单色暖调）。`theme="auto"` 按 OSC 11 终端亮度选 `theme_auto_dark`/`theme_auto_light`（探测失败按深色）。
- **主题文件**：`~/.config/ym/ymp/themes/<name>.toml`，`[meta] base = "dark"|"light"` 继承内置基础，再覆盖任意 token 与 `background_*`；未知 token 警告、缺失回退基础主题、坏值报错并安全回退。
- **设置页持久化**：主题/语言/鼠标/动画/背景层模式写 `config.toml`（`write_theme_to_paths`/`write_lang_to_paths`/`write_ui_*`）；背景字段写入当前实际解析主题对应的 `themes/<name>.toml`（新建时仅写 background_* 与 `[meta] base`；已有文件保留原 token/注释；`theme="auto"` 写入当前解析主题如 midnight，不改 `config.theme`；清除背景删除全部 `background_*`）。`paths::backgrounds_dir()/background_cache_dir()` 提供背景目录与缓存路径。
- **降级**：`NO_COLOR` 时 TUI 不输出颜色只保留结构；`CLICOLOR_FORCE`/`NO_COLOR`/非 TTY 决定 CLI 帮助着色；`ui.icons = auto|unicode|nerd|ascii` 三/四档字形；256 色终端用 token 的 ANSI256 回退。

## 8. TUI 架构与交互

- **布局**：顶栏（状态、视图 tabs、`[s] [t] [v]`、命令面板/快捷菜单/帮助/搜索/播放列表/模式/音量等可点击控件）、主体「左栏 + 舞台」、底栏（传输按钮/曲目信息/进度条/键提示）。窄屏（<46×12）显示终端过小页；46×12 为最小可用；各断点动态隐藏/压缩次要列与控制。
- **左栏 (`s`)**：上方为当前视图（列表/设置）；下方为可折叠队列面板。水平分隔条拖动调高度，低于 3 行收起；收起态为左栏整宽单行居中按钮「队列」，点击或 `v` 展开；设置/文件夹视图完全隐藏队列条与面板，切回其它视图恢复状态。
- **舞台 (`t`)**：封面列（封面/信息/频谱）+ 歌词列作为视觉组水平/垂直居中；左栏折叠时舞台占满剩余宽度并重新分配封面/歌词宽度、居中；歌词空态居中；`c`/`z`/`y` 关闭某部分后重新居中。左栏/舞台间竖分隔条拖动改宽，过小自动折叠并保留边缘把手，点击顶栏 `[s]`/`[t]` 或按键恢复；折叠状态记录偏好宽度/高度。
- **输入**：键名候选函数把 `KeyCode::Char(' ')` 归一为 `"space"`（保留 `" "` 兼容），支持 ctrl/alt/shift 组合；文本输入态优先消费字符，支持 bracketed paste（`Event::Paste` 路由到设置路径/搜索/各浮层输入，单行折叠换行）；`settings_key` 仅吞掉真正会影响音乐的播放/队列动作，`c/z/y` 等视觉切换在设置页仍生效。
- **浮层**：统一 overlay 栈与命中矩形（绘制与输入共享 geometry）；Help/命令面板/文件选择器/路径输入等模态放大到接近主体全屏；底层界面保持可见（DIM 修饰非纯黑遮罩）；命令面板分类标签支持鼠标单击/Tab；点击外部关闭（会话语义特殊弹窗除外）。
- **文件选择器**：`src/tui/file_picker.rs` 纯状态 + 共享几何；只读当前目录、目录优先排序、隐藏切换（`.`）、过滤（`/`）、`Ctrl+L` 路径跳转（`~/`、×引号/反引号、`file://`、空格/中文）、符号链接 canonicalize 防循环、权限错误提示保留原目录；右侧预览/元数据（目录子项统计上限 512，图片 ≤12MiB 解码半块预览 ≤18×6 格）；图片模式仅确认 png/jpg/jpeg/webp，文件夹模式 `Space`/按钮确认当前目录；鼠标滚轮/单击/双击/快捷位置/按钮/外部关闭。设置页「导入图片…」、曲库目录 `Ctrl+O`/快捷菜单默认走此选择器，手输路径保留为备选。
- **动效与性能**：选中/焦点/浮层/toast/进度/频谱/歌词等按帧预算与 `ui.animations`/`reduce_motion`/`max_fps` 运行；空闲不重绘；频谱消费 daemon `spectrum` 事件，暂停本地衰减；Kitty 封面/背景只在目标变化时同步；`ui.background = terminal|solid|tint` 与背景图状态共同决定大面积底色。
- **CLI 帮助渲染**：分组彩色（会话/播放/画面/诊断/其它/命令）、`▌` 组标题 + 粗体 + 英文 uppercase 标签、flag/占位符/枚举/默认值/路径（下划线）/退出码分级着色；宽度来自 ioctl/`COLUMNS`/非 TTY 80，按显示宽度折行并处理 CJK 禁则；`NO_COLOR` 优先于 `CLICOLOR_FORCE`；子命令级 `--help` 可用；配置路径与旧路径迁移说明固定展示。

## 9. 测试、诊断与开发

```bash
ymp --probe [--json]              # 终端/图形/背景/单元格/音频后端/路径/kitty_z 判定
ymp --terminal-guide              # 打印终端安装引导（brew 命令/链接/tmux 提示）
ymp --print-default-config        # 打印完整默认 config.toml
ymp --render                      # 新版 TUI 离屏文本渲染；YMP_RENDER_W/H 指定尺寸
ymp <dir> --selftest              # 旧版兼容自检路径
YMP_DEBUG=1 ymp ...               # 调试日志（守护进程日志/调试 info）
```

- 测试：`cargo test --all-targets` 包含 400+ 单元测试、CLI/daemon 进程级测试（`tests/cli_daemon.rs`）、真实 PTY 鼠标/终端序列与 bracketed paste 测试（`tests/tui_mouse_pty.rs`）、新版 TUI 离屏渲染测试（`tests/tui_render.rs`）；音频模块在可用声卡环境下运行静音 CoreAudio smoke，无设备时跳过。测试开关 `YMP_AUDIO_VIRTUAL=1` 仅供 PTY/进程测试使用虚拟输出。
- 排查思路：
  - 无封面/封面被遮挡：先 `ymp --probe --json` 看 `kitty`/`kitty_z`；负 z 终端需设 `kitty_z="on"`；仅支持 iTerm2/blocks 时走回退。
  - 背景图不显示：检查协议是否 Kitty、`kitty_z` 是否为 `on`、主题文件 `background_image` 路径与 `~/.config/ym/ymp/backgrounds/.kitty/` 缓存；通过设置页选择一次会自动开启 `kitty_z`。
  - 无声音/无声卡：检查 `[audio] device`、`ymp --probe --json` 的音频后端与 `YMP_DEBUG=1` 日志；输出缓冲请求会自动夹取到设备范围。
  - 找不到会话：`ymp sessions` 查看运行中的会话与 socket；`--session` 名称需匹配校验规则。
  - 配置错误：错误信息含 `file:line: key`；可用 `--config` 验证单文件配置。

## 10. 构建与分发

- Rust `edition = "2021"`，`rust-version = "1.75"`，macOS 13+；`cargo build --release` 生成单一二进制 `ymp`（包含守护进程与 TUI 客户端角色，无额外安装文件）。
- `./install.sh`：构建 release → 写入目标目录临时文件 → 自检可执行 → 原子 `rename` 替换 `~/.local/bin/ymp`（不原地覆盖运行中守护进程映射的旧 inode，避免 macOS 代码签名失效导致 `Killed: 9`）→ 校验安装后版本并提示仍在运行的旧会话；`YMP_INSTALL_DIR` 可更改目录。
- `./release.sh`：生成 `dist/ymp-<版本>-<架构>.tar.gz`（二进制、`README.md`、`LICENSE`、`INSTALL.txt`）及 SHA-256；只构建当前架构，Intel/交叉编译需在对应目标执行。
- 从浏览器下载的二进制需先 `xattr -c`；版本号来自 `Cargo.toml`（当前 `0.0.2`）。

## 11. 已知限制与验证状态

- 仅 macOS 13+；无跨平台适配。
- `crossfade_ms > 0` 未实现（P1）；启动/更新设置时告警并回退 gapless。
- `kitty_z = "auto"` 的白名单目前为空（实际按 off），封面零重传负 z 与背景图需显式 `kitty_z="on"`；真实 Kitty/Ghostty/WezTerm/tmux 下负 z 行为仍需真机矩阵验证。
- 背景图在非 Kitty、`kitty_z=off`、iTerm2/Blocks/Off 下跳过；首次转码/参数变化同步执行，超大图可能短暂停顿；透明/半透明遮罩不可用（仅 `background_dim` 压暗图片）。
- 系统 Now Playing/媒体键集成尚未实现（配置键 `[integration]` 预留）；`notifications` 仅预留。
- 终端不上报无按键移动，故无 hover 悬停态；46×12 等窄屏下设置页标签可能截断（可滚动操作）。
- 真机验证边界：真实 CoreAudio 可听输出与设备热插拔仅做了静音 smoke/虚拟注入验证；真实图形终端下的封面/背景/覆盖层/iTerm2 覆盖、PTY 之外的鼠标手感与动效观感需要手动验收；旧版 macOS 的 Opus 支持取决于系统 AudioToolbox。
- 旧 `app.rs/ui.rs` 等与 `--selftest` 保留为兼容/历史路径；新版日常入口为新 TUI 与守护进程。
