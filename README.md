# ymp

中文 | [English](README_en-US.md)

**文档：** [技术文档](docs/zh-CN/technical.md) · [版权与许可声明](docs/zh-CN/license.md)

ymp 0.0.2 是 macOS 终端里的本地音乐播放器：后台守护进程持续播放，TUI 只是可以随时脱离、重连的界面。它扫描本地曲库，读取标题/作者/专辑/封面与本地歌词，用自研无锁音频引擎播放，支持 Kitty 封面与负 z 图层、主题配色、自定义背景图、队列/播放列表、设置页、文件选择器和可配置键位。

![ymp 初始主界面](docs/zh-CN/images/normal.webp)

*图：ymp 初始主界面（截图时按 `y` 关闭歌词以保持画面简洁）：顶栏包含视图标签与快捷按钮；左侧为曲库列表与可折叠队列面板；右侧舞台为封面、曲目信息与频谱。*

## 实现简介

- 使用 Rust 编写，界面由 ratatui / crossterm 绘制，**仅适配 macOS 13+**（在 Apple Silicon 上开发验证）。
- **后台会话**：每个会话有一个独立守护进程（Unix socket + JSON Lines 协议），关闭 UI（`q` / `Ctrl+C`）只是脱离，播放继续；再次运行 `ymp` 自动重连；状态快照保存队列、位置、音量与模式。
- **音频引擎**：Symphonia 解码 + macOS 原生 AudioToolbox 解码 ALAC；cpal / CoreAudio 输出；无锁 SPSC 环形缓冲与独立频谱 tap，解码 worker 负责预载与无缝衔接，支持高质量窗函数 sinc 重采样、ReplayGain、感知音量曲线、多声道下混与设备切换。
- **曲库**：目录/单文件/`.m3u8` 输入，持久化索引缓存（按 path+mtime+size 增量复用），扫描阶段不读取封面负载；支持全部/专辑/艺术家/文件夹视图、实时过滤、排序、播放列表与本地 LRC/内嵌歌词。
- **图形与主题**：Kitty 图形协议显示封面（支持负 `z` 分层，浮层可直接遮挡封面）、iTerm2 内联图与半块字符回退；35 个语义 token 与 `midnight / paper / glass / amber` 四套内置主题，支持 `themes/*.toml` 自定义与终端背景图（含 Kitty 转码缓存）。
- **TUI**：新布局、鼠标拖拽调整/折叠面板、设置页、yazi 风格文件/文件夹树选择器、命令面板、动态键位帮助、终端安装引导与多种动效；所有交互优先支持鼠标与键盘两种方式。

## 界面展示

### 命令行帮助（`ymp -h`）

![ymp -h 命令行帮助](docs/zh-CN/images/cli-help.webp)

*图：`ymp -h` 的分类彩色帮助：命令按用途分组，标题/内容分级，宽度自适应并支持 CJK 折行。*

### TUI 键位帮助（`?`）

![TUI 键位帮助浮层](docs/zh-CN/images/tui-help.webp)

*图：按 `?` 打开的动态键位帮助浮层：按当前键位配置生成，支持键盘与鼠标滚动。*

### 设置页面

![设置页面](docs/zh-CN/images/setting.webp)

*图：设置页面（`s` 循环切换到“设置”）：切换主题与语言、选择/导入/清除背景图并调整参数，开关鼠标、动画等；改动即时预览并以保留注释的方式写回配置或主题文件。*

### 仅舞台视图

![仅舞台视图：左侧歌曲元数据，右侧歌词](docs/zh-CN/images/s-full.webp)

*图：折叠左栏后的仅舞台视图：左侧为封面与歌曲元数据，右侧为同步滚动的歌词。*

## 功能

### 会话与后台播放

- 按会话名（`--session NAME`，默认 `default`）启动或附加守护进程；多会话互相隔离。
- `q` / `Ctrl+C` 关闭 UI 但后台继续播放；`Ctrl+Q` 或 `ymp quit` 停止播放并结束会话。
- 会话快照保存在 `~/.local/state/ym/ymp/`，重启恢复队列/位置/音量/模式（默认暂停态）；无 UI 且未播放超过 `session.idle_exit_secs` 自动退出。
- CLI 可远程控制正在运行的会话（播放/暂停/切歌/跳转/音量/状态/退出）。

### 曲库与浏览

- 递归/单层扫描本地目录，支持单个音频文件与 `.m3u8` 播放列表；跳过隐藏目录与常见无关目录。
- 读取标题、艺术家、专辑艺人、专辑、碟号、音轨号、年份、时长；缺标签时自动回退（标题=文件名、专辑=目录名、艺术家=Unknown Artist）。
- 视图：**全部 / 专辑 / 艺术家 / 文件夹 / 设置**；专辑/艺术家/文件夹支持逐层下钻，面包屑显示完整层级（如 `艺术家 / Akami / piano_BenTenz`），`Esc` 逐级返回。
- 实时搜索过滤、多种排序（专辑/艺术家/标题/年份/路径/音轨）、跳转当前播放（`Ctrl+G`）、列表跟随播放（`f`）。
- 播放列表：打开/播放/删除/保存当前队列或曲库为 `~/.config/ym/ymp/playlists/*.m3u8`（支持覆盖确认）。

### 队列与播放模式

- 队列与浏览列表分离：`Enter` 以当前可见列表替换并播放；`e` 下一首播放、`a` 加入队尾、`x`/`Delete` 移除、`K`/`J` 队内上下移动、`Ctrl+U` 清空。
- 五种预设：`seq` 顺序、`rev` 倒序、`shuffle` 洗牌（一次不重复，当前曲固定首位）、`one` 单曲循环、`all` 列表循环；支持单独切换 repeat；`prev` 优先回到实际播放历史。
- 播放失败的曲目自动跳过并提示；连续失败达到队列长度时停止并保留错误，不无限循环；输出设备错误不会误跳歌。

### 音频

- 格式：`mp3 / flac / m4a(AAC/ALAC) / aac / wav / aiff / ogg / opus` 等（取决于 Symphonia 与 macOS 系统解码能力；ALAC 走原生 AudioToolbox）。
- 无缝播放与下一首预载、可听位置与设备延迟感知的结束判定、复用解码器的精确 seek、窗口 sinc 重采样、ReplayGain（track/album、preamp、防削波）、感知/线性音量曲线与平滑静音、多声道下混。
- 输出设备选择、缺失回退默认设备与默认设备变化恢复；缓冲请求超出设备范围时自动夹取到合法范围。
- 频谱只在使用者界面连接且正在播放时由守护进程计算并推送（1024 点 FFT、对数频带、可配频段/行数/样式/帧率/平滑）；暂停或无 UI 时不耗 CPU。

### 本地歌词

- 自动加载同目录同名 `.lrc`（不区分大小写）或内嵌歌词（Vorbis / ID3 USLT）。
- 支持多时间戳、`[offset:]`、中英文混排、纯文本降级；随播放/seek/暂停同步当前行并自动滚动（`lyrics_follow` 可关）；无歌词显示居中空态。

### 主题、配色与背景图

- 四套内置主题：`midnight`（Tokyo Night 冷蓝夜）、`paper`（Gruvbox Light 暖纸）、`glass`（Rosé Pine 透明终端友好，`bg.base` 不绘制）、`amber`（琥珀 CRT 单色暖调）。
- `theme = "auto"` 根据 OSC 11 探测的终端背景明暗选择 `theme_auto_dark` / `theme_auto_light`；终端不回应时偏向深色。
- 自定义主题：`~/.config/ym/ymp/themes/<name>.toml`，可覆盖 35 个语义 token（`[bg] [text] [accent] [state] [border] [spectrum] [lyrics] [progress] [hint]`），支持 256 色/ANSI16 回退、`NO_COLOR` 与 `icons = auto|unicode|nerd|ascii` 降级。
- **背景图**：主题 TOML 支持 `background_image / background_fit / background_scale / background_position / background_x / background_y / background_dim`；源图可放在 `~/.config/ym/ymp/backgrounds/`，Kitty 转码缓存保存在 `~/.config/ym/ymp/backgrounds/.kitty/`（命中复用、参数/终端尺寸变化自动重建、限制变体数）。背景图以独立 Kitty 图层画在封面与文字之下，需要 `[graphics] kitty_z = "on"`（Kitty 协议且支持负 z 时生效，否则跳过并提示）。
- 背景图可在设置页导入/选择/调整并自动启用 `kitty_z`：导入确认或选择背景图时自动把 `[graphics] kitty_z = "on"` 保注释写回 `config.toml`，无需手写配置。

### TUI 布局与交互

- 顶栏：当前会话/状态、视图标签（全部/专辑/艺术家/文件夹/设置）、`[s] [t] [v]` 折叠/队列按钮、命令面板、快捷菜单、搜索、帮助及模式/音量等可点击控件。
- 左侧（`s`）：上方当前视图内容，下方可折叠队列面板（行为类似 VS Code 底部面板）。拖动分隔条调整高度，拖到过小自动收起；收起时保留一条 1 行高整宽按钮，点击或按 `v` 展开/收起；**设置与文件夹视图不显示队列条/面板**。
- 舞台（`t`）：左侧封面+信息+频谱、右侧歌词作为一个视觉组水平与垂直居中；左栏/舞台分隔条可鼠标拖动改宽，过小自动折叠，点击顶栏 `[s]` / `[t]` 或对应按键恢复尺寸；关闭封面/频谱/歌词后剩余内容重新居中。
- 设置页（`s` → 设置）：切换主题（内置/用户/auto）、切换中文/English、选择/导入/清除背景图并调整 fit/position/scale/x/y/dim、开关鼠标/动画/背景层模式；改动即时预览并保注释写回配置或当前主题文件。
- 文件/文件夹选择器：设置页「导入图片…」打开图片文件树；`Ctrl+O` / 快捷菜单打开文件夹树选择曲库根。yazi 风格弹窗支持路径面包屑、目录优先排序、图标降级、过滤（`/`）、隐藏文件（`.`）、`Ctrl+L` 路径跳转（支持粘贴）、右侧预览/元数据、鼠标滚轮/单击/双击与按钮；保留手输路径作为备选。
- 命令面板（`Ctrl+K`）：分类标签（全部/动作/曲目/播放列表/主题）支持鼠标点击切换，条目支持滚轮/单击选中/双击执行。
- 帮助浮层（`?`）根据 `effective_keymap()` 动态生成；终端安装引导（`Ctrl+T` / `--terminal-guide`）提供 Kitty/Ghostty/WezTerm 的 Homebrew 命令、链接与 tmux/SSH 提示。
- 鼠标：顶栏/底栏按钮、标签、列表/队列单击选中、双击播放、进度条点击/拖动、覆盖层列表滚轮/点击、分隔条拖拽；所有原先只能快捷键打开的窗口都有可点击入口（快捷菜单 `≡` 等）。
- 动效：选中/焦点、浮层进出、toast、进度平滑、频谱、加载、歌词等遵循帧预算与 `ui.max_fps`；`ui.animations`/`reduce_motion` 可关闭；空闲不重绘。

## 环境要求

- **macOS 13 或更高版本**（Apple Silicon 上开发与验证）。
- 支持 **Kitty 图形协议** 的终端（kitty、Ghostty、WezTerm、ELYTerminal 等）可获得最佳封面/背景图/负 z 分层效果；iTerm2 内联图与半块字符（Blocks）作为回退，任何终端都可使用（`-g auto|kitty|iterm|blocks|off`）。
- 无需 ffmpeg 或其他外部播放器；`ymp --probe` 可查看终端与音频后端能力。
- 不支持 Kitty 的终端首次会显示安装引导（含 `brew install --cask kitty` 等命令与链接）。

## 安装

需要 Rust 工具链（`rustup` 或 Homebrew 的 `rust`，`rust-version = "1.75"`）。

### 从源码构建

```bash
git clone https://github.com/masakiyuizzz/ymp.git
cd ymp
./install.sh          # cargo build --release，安装到 ~/.local/bin/ymp
```

`install.sh` 会构建 release、写入目标目录临时文件并自检，再用原子 `rename` 替换 `~/.local/bin/ymp`，避免原地覆盖正在运行的旧 ymp 守护进程映射的二进制（覆盖会让 macOS 代码签名页失效，之后启动报 `Killed: 9` / 退出码 137）；可用 `YMP_INSTALL_DIR` 更换安装目录。若安装时仍有旧会话在运行，会提示旧进程保留旧版本直到执行 `ymp quit --all` 或重启会话。

### 其他安装方式

| 方式 | 命令 | 前提 |
| --- | --- | --- |
| crates.io | `cargo install ymp` | 已安装 Rust |
| 源码仓库 | `cargo install --git https://github.com/masakiyuizzz/ymp` | 已安装 Rust |
| 免编译包 | 解开 `ymp-<版本>-<arch>.tar.gz`，`cp ymp ~/.local/bin/`，执行 `xattr -c ~/.local/bin/ymp` | 无 |

> 从浏览器下载的二进制带 quarantine 属性，直接执行会被系统终止（`Killed: 9`，退出码 137），因此 `xattr -c` 是必需步骤。

## 使用方式

```bash
ymp ~/Music                           # 打开/附加会话并扫描曲库
ymp ~/Music --play -m shuffle         # 扫描后随机播放
ymp --session work ~/Music            # 使用命名会话
ymp --probe                           # 查看终端/音频能力
ymp status --json                     # 机器可读状态
ymp play ~/Music/Album                # 在运行中的会话里替换队列并播放
ymp toggle                            # 播放/暂停切换
ymp volume 60                         # 设置音量
ymp next / ymp prev                   # 切歌
ymp seek +30                          # 相对跳转 30 秒
ymp sessions                          # 列出运行中的会话
ymp quit --all                        # 停止并结束所有会话
```

- 界面内 `Space` 播放/暂停，`?` 查看动态键位帮助，`q` 脱离后台继续播放，`Ctrl+Q` 停止并结束会话。
- 不带路径启动时使用当前目录（或配置 `[library] default_dir`）；目录/文件/`.m3u8` 均可作为启动参数。

## 命令行（精简版）

`ymp` 的 CLI 已刻意精简，日常操作集中在 TUI；未列出的旧命令/选项（如 `queue`、`playlist`、`mode`、`repeat`、`mute`、`stop` 子命令及部分生僻启动参数）已移除，输入时会给出提示（退出码 2），对应能力仍在 TUI 内完整提供。

### 启动参数

| 参数 | 取值 | 默认 | 作用 |
| --- | --- | --- | --- |
| `[PATH]...` | 目录 / 音频文件 / `.m3u8` | 当前目录/配置 | 曲库与队列输入，可多个；合并去重 |
| `--session <NAME>` | `[A-Za-z0-9._-]{1,64}` | `default` | 会话名；不存在则启动 |
| `-m, --mode <MODE>` | `seq` `rev` `shuffle` `one` `all` | `seq` | 播放模式预设 |
| `--volume <0-100>` | 0–100 | `80` | 初始音量（运行时调整写入会话快照） |
| `--play` | 开关 | 关 | 建立曲库后立即播放 |
| `-g, --graphics <BACKEND>` | `auto` `kitty` `iterm` `blocks` `off` | `auto` | 封面后端 |
| `--no-guide` / `--terminal-guide` | 开关 | — | 跳过/显示终端安装引导 |
| `--probe [--json]` | 开关 | — | 打印终端/音频/配置路径探测后退出 |
| `--lang <cn|en>` | `cn` / `en` | 读取配置 | 界面语言；单独使用只写配置并退出 |
| `-h` / `--help` / `-v` / `-V` / `--version` | — | — | 简洁/完整帮助、版本信息 |

隐藏调试入口保留：`--config <FILE>`、`--no-restore`、`--quit`（旧别名）、`--daemon-internal`、`--render`、`--selftest`、`--print-default-config`。

### 控制命令

| 命令 | 作用 |
| --- | --- |
| `status [--json]` | 显示当前曲、位置、音量、模式、队列与客户端；无会话退出 3 |
| `play [PATH...]` | 不带路径继续当前队列；带路径替换队列并播放第一首 |
| `pause` / `toggle` | 暂停 / 播放-暂停切换 |
| `next` / `prev` | 下一首 / 上一首（`prev` 优先实际历史） |
| `seek <+5|-5|mm:ss>` | 相对或绝对跳转（夹到曲长） |
| `volume <0-100|+5|-5>` | 设置或相对调整音量 |
| `sessions [--json]` | 列出运行中的会话 |
| `quit [--all]` | 停止并结束会话（`--all` 结束全部） |

退出码：`0` 成功、`1` 运行时/音频错误、`2` 用法或配置错误、`3` 找不到运行中的会话、`4` 终端不支持且用户选择退出。

帮助与错误输出使用分类彩色、标题/内容分级、宽度自适应与 CJK 折行；遵循 `NO_COLOR`、`CLICOLOR_FORCE` 与非 TTY 自动去色。

## 配置

主配置：`~/.config/ym/ymp/config.toml`（优先级：`YM_CONFIG_DIR` > `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`；可用隐藏 `--config <FILE>` 指定单次文件）。

- 旧 `~/.config/ymp/config` 中的 `lang` 会自动迁移到新文件，旧文件保留；可手动清理。
- `ymp --lang cn|en` 与设置页切换语言/主题等都以保注释方式写回 `config.toml`；未知键给出警告，类型/范围错误退出码 2 并指出 `file:line: key`。
- 主题：`~/.config/ym/ymp/themes/<name>.toml`；背景图源目录：`~/.config/ym/ymp/backgrounds/`；Kitty 转码缓存：`~/.config/ym/ymp/backgrounds/.kitty/`；播放列表：`~/.config/ym/ymp/playlists/*.m3u8`。
- 会话状态/快照：`~/.local/state/ym/ymp/`；索引/封面缓存：`~/.cache/ym/ymp/`。
- 完整默认配置可用 `ymp --print-default-config` 打印（包含 `[playback] [audio] [library] [graphics] [lyrics] [session] [integration] [ui] [keys]` 全部可调项）。

最小示例：

```toml
# ~/.config/ym/ymp/config.toml
lang = "cn"                # cn | en
theme = "auto"             # auto | midnight | paper | glass | amber | 自定义主题名
theme_auto_dark = "midnight"
theme_auto_light = "paper"

[playback]
volume = 80
gapless = true
replaygain = "off"         # off | track | album

[audio]
device = "default"         # 设备名或 UID
sample_rate = "auto"       # auto | 44100 | 48000 | 96000
output_buffer_ms = 150

[graphics]
backend = "auto"           # auto | kitty | iterm | blocks | off
kitty_z = "auto"           # auto | on | off；背景图/浮层零重传需要 on
spectrum = true
spectrum_bands = 16

[ui]
mouse = true
animations = "auto"        # auto | on | off
icons = "auto"             # auto | unicode | nerd | ascii
background = "terminal"    # terminal | solid | tint
max_fps = 30

# [keys] 覆盖默认键位，例如：
# play_pause = ["space"]
```

### 主题与背景图示例

```toml
# ~/.config/ym/ymp/themes/midnight.toml（顶部 background_* 写在 [meta] 之前）
background_image = "night.png"   # 相对 backgrounds/；也可绝对路径或 ~/...
background_fit = "cover"         # cover | contain | stretch | center
background_scale = 1.0           # 0.1..=10.0
background_position = "center"   # center | top | bottom | left | right | 四角 | custom
background_x = 0                 # -100..=100
background_y = 0
background_dim = 0.0             # 0.0..=1.0

[meta]
base = "dark"                    # 该主题基于内置暗色/亮色 token
```

在设置页导入或选择背景图时，`ymp` 会自动把 `[graphics] kitty_z = "on"` 写入 `config.toml` 并立即生效；若手动配置主题背景图，需自行开启 `kitty_z`（或通过设置页选择一次）。

## 快捷键

默认键位可在 `~/.config/ym/ymp/config.toml` 的 `[keys]` 中按动作名覆盖（一个动作可绑多个键，`[]` 解绑，冲突会在加载时报错）；帮助浮层与底栏提示会按当前键位动态生成。

| 键 / 操作 | 作用 |
| --- | --- |
| `q` / `Ctrl+C` | 脱离 UI，后台继续播放 |
| `Ctrl+Q` | 停止播放并结束当前会话 |
| `Esc` | 逐级：关浮层 → 清过滤/退出输入 → 返回上一级分组/设置 → 脱离 |
| `?` / `h` | 帮助浮层 |
| `Space` | 播放 / 暂停（空闲时播放当前选中项） |
| `Enter` / `l` | 播放选中项（以当前可见列表替换队列）/ 进入分组 |
| `n` / `Tab`、`p` / `Shift+Tab` | 下一首 / 上一首 |
| `←`/`→`、`,`/`.` | 后退 / 前进 5 秒 |
| `Shift+←/→` | 后退 / 前进 30 秒 |
| `+`/`-`、`0` | 音量 ±5、静音切换 |
| `j`/`k` 或 `↓`/`↑`、`d`/`u`、`g`/`G` | 列表移动、翻页、首尾 |
| `1`–`5`、`m`、`r` | 五种模式预设、循环模式、切换 repeat |
| `s` | 循环视图（全部→专辑→艺术家→文件夹→设置）；左栏折叠时先恢复左栏 |
| `t` | 折叠 / 恢复舞台（封面+歌词区） |
| `v` | 展开 / 收起左侧队列面板（设置/文件夹视图下不可用并提示） |
| `y` / `c` / `z` | 切换歌词 / 封面 / 频谱显隐 |
| `/` | 搜索过滤（Enter 以结果替换队列，Esc 取消） |
| `e` / `a` / `x` / `K` / `J` / `Ctrl+U` | 下一首播放 / 加入队尾 / 移除 / 队列上移 / 下移 / 清空 |
| `Ctrl+G` / `f` | 选中当前播放曲 / 切换跟随播放 |
| `Ctrl+P` / `Ctrl+S` | 打开播放列表 / 保存当前队列为播放列表 |
| `F5` / `Ctrl+R` / `Ctrl+T` | 重新扫描曲库 / 刷新封面缓存 / 终端安装引导 |
| `w` / `Ctrl+←` | 焦点循环 / 反向焦点 |
| `Ctrl+K` | 命令面板（分类标签可点击） |
| `Ctrl+O` | 打开曲库文件夹选择器 |
| `Alt+1~4` | 直接切到全部/专辑/艺术家/文件夹 |
| 鼠标 | 顶栏/底栏按钮、列表/队列点击与双击、滚轮、进度条点击/拖动、弹窗点击与滚轮、分隔条拖动折叠/恢复 |

在文本输入状态（搜索、路径/保存名/过滤、命令面板过滤）中字符键归输入框；设置页非编辑状态下 `c`/`z`/`y` 仍可切换封面/频谱/歌词。

## 界面布局与鼠标

- **顶栏**：状态灯牌（可点击播放/暂停）、视图标签、`[s] [t] [v]` 面板按钮、`[cmd]`、快捷菜单 `[≡]`、帮助、搜索、播放列表、模式/音量等；所有浮层都有可点击入口。
- **左栏**：列表/设置页 + 可拖动队列面板。拖动左栏右边界或舞台边界调整宽度，小于最小宽度自动折叠；折叠后边缘把手可拖回，或点击顶栏 `[s]` / `[t]` 恢复。队列收起条为整宽单行居中按钮。
- **舞台**：封面（含曲目信息/频谱）与歌词并排，按可用宽度动态分配并整体水平/垂直居中；左栏折叠时占满剩余宽度重新居中；歌词空态和关闭某一部分后都重新居中。
- **弹窗**：Help、命令面板、文件选择器、设置导入提示等使用实底面板并保留底层界面可见（不铺纯黑遮罩）；支持键盘、鼠标滚轮、单击/双击与点击外部关闭。

## 已知限制

- 仅支持 macOS 13+，无 Linux/Windows 版本。
- `crossfade_ms > 0` 目前未实现，启动/更新时告警并回退为无缝（gapless）。
- `kitty_z = "auto"` 的实测终端白名单目前为空（默认按 `off` 处理）；封面负 z 分层与背景图需在支持 Kitty 图形协议的终端显式设置 `kitty_z = "on"`（设置页导入/选择背景图会自动开启）。
- 背景图依赖 Kitty 负 z；`kitty_z=off`、iTerm2、Blocks、Off 会跳过背景图并提示。首次生成/尺寸参数变化时转码同步执行，超大图片可能有短暂停顿。
- 系统级 Now Playing / 媒体键集成尚未实现（`[integration]` 配置项预留）。
- 终端鼠标协议不上报无按键移动，因此没有 hover 悬停高亮；窄窗口（如 46×12）设置页部分标签可能截断，仍可滚动操作。
- 真实终端下的负 z 层级、iTerm2 覆盖、半块字符真彩预览、真实 CoreAudio 听感与设备热插拔仍建议按终端矩阵手工确认；旧版 macOS 的 Opus 支持取决于系统 AudioToolbox。
- `--selftest` 保留旧版自检路径；`--render` 渲染新版 TUI 离屏文本。

## 反馈与贡献

欢迎通过 GitHub 的 [Issues](https://github.com/masakiyuizzz/ymp/issues) 报告问题，或通过 [Pull Requests](https://github.com/masakiyuizzz/ymp/pulls) 提交改进。涉及终端/图形问题时附上 `ymp --probe --json` 输出与终端类型会更有帮助。

## 文档与许可

- [技术文档](docs/zh-CN/technical.md)：会话协议、音频管线、曲库索引、图形/主题、布局与测试细节
- [版权与许可声明](docs/zh-CN/license.md)：MIT + NO CLAUDE License（MITNC-1.0）
- [English README](README_en-US.md)
