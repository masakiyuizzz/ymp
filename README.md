# ymp

中文 | [English](README_en-US.md)

**文档：** [技术文档](docs/zh-CN/technical.md) · [版权与许可声明](docs/zh-CN/license.md)

ymp 0.0.3 是 macOS 终端里的音乐播放器：本地优先，后台守护进程持续播放，TUI 只是可以随时脱离、重连的界面；界面重构为「云幕 II」——封面馆首页、全宽走带、全屏舞台与三形态弹层。v0.0.3 新增可选的网易云在线源（默认关闭、按需加载）：四种登录方式、在线搜索与歌单/专辑/艺术家浏览、无损 / Hi-Res 播放、逐字歌词与翻译、缓存与下载；本地曲库、播放与本地歌词完整保留。

> **截图说明**：以下为 v0.0.3「云幕 II」真实终端截屏（macOS 终端，midnight 主题 + 自定义背景，1920×1206 原图已压缩为 1600px WebP；截图中的昵称、歌单与曲目来自演示账号）。`docs/*/images/` 中其余旧截图（`normal` / `s-full` / `setting` / `cli-help` / `tui-help`）为 0.0.2 旧界面，仅作历史文件保留。

## 界面截图与宣传视频

![ymp 0.0.3 本地首页（云幕 II）](docs/zh-CN/images/home.webp)

*本地：顶栏 + 3 张推荐卡 + 艺术家封面墙（谱号图标）+ 全宽走带；midnight 主题与双背景*

![ymp 0.0.3 网易云在线首页（我的歌单）](docs/zh-CN/images/online.webp)

*网易云：已登录在线首页，每日推荐 / 私人漫游 / 我的歌单卡片与真实封面网格*

| 舞台（`Ctrl+F`） | 设置 › 外观 |
| --- | --- |
| ![舞台](docs/zh-CN/images/stage.webp) | ![设置 › 外观](docs/zh-CN/images/settings.webp) |
| *左栏封面/频谱/元数据与音量·收藏·音质；右栏居中歌词与渐隐* | *主题/语言、双槽背景与自定义图、8 条滑条与实时预览* |

[![ymp 0.0.3 宣传视频](docs/media/poster.webp)](docs/media/ymp-code-video.mp4)

*宣传视频（62.5 秒，1920×1080 源转 1280×720 H.264/AAC，约 2.8 MB，含代码合成的配乐与音效）：[ymp-code-video.mp4](docs/media/ymp-code-video.mp4)*

## 实现简介

- Rust 编写（`rust-version = "1.95"`），界面由 ratatui 0.29 / crossterm 0.28 绘制，**仅适配 macOS 13+**（在 Apple Silicon 上开发验证）。
- **后台会话**：每个会话独立守护进程（Unix socket + JSON Lines 协议，当前协议 v2，拒绝旧 v1 握手），关闭 UI（`q` / `Ctrl+C`）只是脱离，播放继续；再次运行 `ymp` 自动重连；快照保存队列、位置、音量与模式。远程曲目以 `online://netease/song/<id>` 身份进入同一队列与快照。
- **音频引擎**：Symphonia 解码 + macOS 原生 AudioToolbox 解码 ALAC；cpal / CoreAudio 输出；无锁 SPSC 环形缓冲与独立频谱 tap；解码 worker 预载与无缝衔接、窗口 sinc 重采样、ReplayGain、**10 段图示均衡器（默认关闭，`s` 设置页内调，带 8 组预设/前级增益/实时生效）**、感知音量曲线、多声道下混与设备切换。在线无损 / Hi-Res 通常为 FLAC，由 Symphonia 解码（输出采样率 `auto` 或重采样；无损解码不等于独占 bit-perfect）。
- **曲库**：目录/单文件/`.m3u8` 输入，持久化索引缓存（path+mtime+size 增量复用），扫描阶段不读封面负载；首页封面馆（专辑 / 艺术家 / 歌单 / 文件夹馆藏）、实时过滤、排序、本地播放列表与本地 `.lrc` / 内嵌歌词。
- **在线网易云（首个在线源）**：网络层由 CRIA（`cria-api` 0.1.2，MIT 许可）提供，运行在独立 compio worker 线程；默认不加载、不联网，登录或首次在线操作时才按需启动。仅使用用户本人账号与 API 权限内的普通未加密流（合规边界见下）。
- **图形与视觉**：Kitty 图形协议封面（负 z 分层，浮层可直接遮挡）、iTerm2 内联图与半块字符（Blocks）回退；四套内置主题 `midnight / paper（默认暖纸）/ glass / amber` + `auto`；8 种频谱样式与设置内实时预览；首页 Kitty 高清 tile 图层（z=0，内嵌 512×512 谱号 PNG 与异步加载缩放 ≤512px 的歌单封面 PNG；非 Kitty / 非首页不输出）；正常 / 舞台双背景（程序化预设，或各槽自定义图片并独立调整适应 / 缩放 / 位置 / 明暗；设置内背景库、mini yazi 上传与命名、仅背景预览）。
- **TUI「云幕 II」**：底层首页 + 全宽走带，整窗页 / 保留底层背景的压暗居中模态 / 右侧 sheet 三种弹窗形态，设置 7 分区（外观 8 条 5% 步进滑条、进度条样式实时预览、仅背景预览；播放音量滑条与 10 段均衡器），整页帮助，命令面板，搜索与详情整窗页，yazi 风格文件选择器（mini 上传面板带 Kitty 图片预览），终端引导，响应式 L / M / S / C / XS 档（最小 46×12）与完整 / 精简 / 关闭三档动效；键鼠并重。

## 功能

### 会话与后台播放

- 按会话名（`--session NAME`，默认 `default`）启动或附加守护进程；多会话互相隔离。
- `q` / `Ctrl+C` 关闭 UI 但后台继续播放；`Ctrl+Q` 或 `ymp quit` 停止播放并结束会话。
- 会话快照保存在 `~/.local/state/ym/ymp/`，重启恢复队列/位置/音量/模式（默认暂停态）；无 UI 且未播放超过 `session.idle_exit_secs` 自动退出。
- CLI 可远程控制正在运行的会话（播放/暂停/切歌/跳转/音量/状态/退出）；在线下载与缓存在后台会话继续，重连后可继续看到进度与状态。

### 曲库与浏览

- 递归/单层扫描本地目录，支持单个音频文件与 `.m3u8` 播放列表；跳过隐藏目录与常见无关目录。
- 读取标题、艺术家、专辑艺人、专辑、碟号、音轨号、年份、时长；缺标签时自动回退（标题=文件名、专辑=目录名、艺术家=Unknown Artist）。
- 首页封面馆：本地馆藏 tab（专辑 / 艺术家 / 歌单 / 文件夹；`Alt+1`–`Alt+4` 可直达全部/专辑/艺术家/文件夹视图）、封面墙（专辑下钻）、歌单 tab 的方形封面块 + 下方名称/首数网格、歌单条与顶部 3 张推荐卡（继续听 / 最近播放 / 新入库）；**文件夹、本地专辑与艺术家默认图标使用内嵌的高音谱号图标（附件 alto-clef：深色圆角底 + 米白谱号）**，舞台无封面占位与底部迷你封面占位同图；在线馆藏 tab 见「在线音乐」。
- 搜索整窗页（`/`）：输入即时过滤本地曲库，可切换范围（全部 / 曲目 / 专辑 / 艺术家）；`Enter` 播放、`e` 下一首、`a` 入队尾、`i` 详情。
- 排序 `o` 仅在本次界面切换（默认 album → artist → title → year → path → track）。
- 播放列表：打开/播放/删除/保存当前队列或曲库为 `~/.config/ym/ymp/playlists/*.m3u8`（支持覆盖确认）；含在线曲目的队列保存/加载时保留 `online://` 远程身份（在线条目的元数据与缓存范围属 P1，离线未缓存项不丢项但不可播放）。

### 队列与播放模式

- 队列与浏览列表分离：`Enter` 以当前可见列表替换并播放；`e` 下一首播放、`a` 加入队尾、`x`/`Delete` 移除、`K`/`J` 队内上下移动、`Ctrl+U` 清空（需确认模态）。
- 队列为右侧 sheet（`v` 或走带/顶栏入口），两行制：行 1 = 来源标（`本` / `云`）+ 标题 + 时长；行 2 = 状态（解析地址 / 缓存进度 / 下一首预取 / 命中缓存 / 失败保留）。
- 五种预设：`seq` 顺序、`rev` 倒序、`shuffle` 洗牌（一轮不重复，当前曲固定首位）、`one` 单曲循环、`all` 列表循环（`1`–`5`）；`r` 单独切换 repeat；`prev` 优先实际播放历史。
- 本地曲目播放失败自动跳过并提示；连续失败达到队列长度时停止并保留错误，不无限循环；输出设备错误不会误跳歌。**远程（在线）错误不会自动跳歌**：队列项保留并给出结构化错误与重试入口。
- 本地 + 在线默认混排（`[playback] mix_queue = true`）；关闭后仅本地入队。修改该开关写入配置后提示「重启会话后生效」。

### 音频

- 格式：`mp3 / flac / m4a(AAC/ALAC) / aac / wav / aiff / ogg / opus` 等（取决于 Symphonia 与 macOS 系统解码能力；ALAC 走原生 AudioToolbox）。
- 无缝播放与下一首预载、可听位置与设备延迟感知的结束判定、复用解码器的精确 seek、窗口 sinc 重采样、ReplayGain（track/album、preamp、防削波）、感知/线性音量曲线与平滑静音、多声道下混。
- 输出设备选择、缺失回退默认设备与默认设备变化恢复；缓冲请求超出设备范围时自动夹取到合法范围。
- 频谱只在使用者界面连接且正在播放时由守护进程计算并推送（1024 点 FFT、对数频带、可配频段/行数/样式/帧率/平滑/峰值/镜像）；暂停或无 UI 时不耗 CPU。
- 在线播放链路：解析请求档位 → 按档位完整缓存音频到本地 → 交给现有解码引擎播放；下一首预取；命中缓存不再请求音频地址；在线 FLAC（`lossless` / `hires`）可直接播放、seek 与 gapless。

### 歌词

- **本地歌词**：自动加载同目录同名 `.lrc`（不区分大小写）或内嵌歌词（Vorbis / ID3 USLT / MP4 歌词）；支持多时间戳、`[offset:]`、中英文混排、纯文本降级。
- **在线歌词**：`lyric_new` 获取 `yrc / ytlrc / tlyric / lrc`；YRC 支持两种格式（LRC 风格 `[start,dur](start,dur,0)word...` 与逐行 JSON），增强 LRC（`<mm:ss.xx>` 词标签）；翻译优先 `ytlrc` 否则 `tlyric`，按 ±120ms 对齐；普通括号内容保留；缺词时间不伪造（回退整行）。
- **舞台歌词**：逐字着色、当前行约 220ms 渐入、**仅当前播放行加粗**（当前行译文不加粗）、长行按进度水平滚动、普通 LRC 整行扫光、无歌词空态；按右栏高度动态计算可见上下行并铺满可用高度、当前行及翻译整体垂直居中；前后行按距离淡出（距离 1 行 LyricsPast/LyricsFuture、距离 2 行 TextSecondary、距离 ≥3 或最外缘可见行 TextMuted + DIM）；默认行距比旧版更宽，`[lyrics] font_size = "small|medium|large"`（默认 medium；条目间空行 0/1/2 行；终端无法改变字形像素大小，字号档位以行距/留白与可见行数呈现）；暂停 / seek 立即重算；`lyrics.word_lyrics` / `translation` / `font_size` / `offset_ms` / `lyrics_follow` / `lyric_frame_divisor` 可调。
- `y` 在舞台上循环四态：逐字 + 翻译 → 逐字 → 整行 → 关闭；`l` 打开歌词选项 sheet（7 行：逐字歌词、翻译、字号、歌词偏移、跟随歌词、帧率分频、显示歌词；小屏可滚动；其他页面按 `l` 跳到设置 › 歌词）。
- 缓存：`~/Music/ymp/cache/netease/lyrics/<id>.json`（空歌词不缓存）；下载未加密曲目时写入同名 `.lrc` sidecar。

### 在线音乐 · 网易云

- **按需加载与默认关闭**：`[providers.netease] enabled = false`。默认不创建在线 worker、不联网；配置启用或用户点击登录/在线操作时懒加载；`online_status` / 认证状态 / 配置写回 / 缓存命中 / 本地清理都不会启动 worker。未登录可匿名浏览/搜索公开内容（受限操作由接口返回提示登录）；登出删除凭据并写回 `enabled = false`。
- **四种登录**：
  - 二维码（ANSI 半块二维码：按模块 1:1 精确绘制、不重采样不裁剪，固定深底浅色高对比（Truecolor / 256 色 / ANSI16 自适应），按终端尺寸自动收窄顶部标签页与留白，空间不足时显示中英提示而不画残缺二维码；约 1.4s 轮询；支持 `r` 刷新、`Esc` 取消、过期提示；二维码与 key 不写日志）；
  - 邮箱 / 账号 + 密码（掩码输入；错误码映射为「账号或密码错误」等提示）；
  - 手机号 + 短信验证码（60s 发送冷却；验证码不写日志）；
  - Cookie 导入（仅接受 `https` 网易域名，校验 `login_status` 成功后保存，错误不回显）。
- **账号**：登录后显示昵称、会员 / VIP 提示与状态；登录过期给出就地提示与重新登录入口。设置 › 在线 可启用/停用、切换音质、退出登录、查看隐私 / 免责声明。
- **浏览**：在线搜索（歌曲 / 专辑 / 艺术家 / 歌单，分页，30 条/页，回车提交、可取消，滚动到底加载更多）；**推荐歌单**（`personalized`，游客可浏览，方形封面块网格 + 真实封面缩略图，`Enter` 打开歌单详情）；**每日推荐**（需登录，`recommend_songs_v1`，失败时降级 `recommend_songs` 一次；点击 tab 或首页「每日推荐」卡片打开今日推荐详情页，可播放全部 / 加入队列 / 下载全部，`R` 重新加载）；**私人漫游**（需登录，`personal_fm` → `/api/v1/radio/get`；点击 tab 或首页卡片打开私人漫游详情页，重新进入/`R` 可换一批）；我的歌单（分页，方形封面块 + 下方歌单名/创建者·首数网格）；歌单详情与曲目；专辑详情；艺术家详情（热门歌曲 / 歌曲 / 专辑）。首页在线馆藏：`推荐歌单` / `每日推荐` / `私人漫游` / `我的歌单` 均可用（未登录时每日推荐/私人漫游显示「登录后解锁」，`Enter` 打开登录；游客仍可浏览推荐歌单与搜索）；`专辑` / `艺术家` tab 直接以对应范围打开在线搜索。
- **歌单真实封面图标**：推荐歌单与我的歌单 tile 使用接口返回的 `coverImgUrl` —— 在线 worker 抓取并缓存封面（URL 设 `param=512y512`；缓存 `~/Music/ymp/cache/netease/covers/playlists/<id>.<ext>` 不变，纳入缓存统计/淘汰/清理）；Kitty 终端下首页高清 tile 图层（`HomeArtEngine`，z=0）直接显示异步读取、按 tile 像素缩放（最长边 ≤512px）并 PNG 编码的封面（缓存 16 张），非 Kitty / 非 Truecolor 仍解码 24×24 RGB 缩略图并用半块字符绘制；最多 6 个封面请求并发、按可见窗口懒请求；无封面/加载中/失败/非 Truecolor 时回退为谱号图标（不弹错误，按列表刷新/`R` 可重试）。
- **音质**：基础五档 `standard / higher / exhigh / lossless / hires`（默认请求 `hires`）；特殊档位 `jyeffect / vivid / sky / dolby / jymaster` 仅在 API 获取/返回可用时动态展示、属实验性，遇不支持解码会提示回退。请求档位按原样发送，实际档位/格式/码率/大小以响应为准；发生降级时明确提示 `downgraded`，不静默改写偏好。
- **格式**：保留响应中的实际格式（`mp3 / flac / m4a / aac / wav / ogg / opus` 受支持；`.ncm` 等加密/DRM 格式直接拒绝）。`lossless` / `hires` 通常返回 FLAC。
- **错误提示**：登录 / VIP / 版权 / 地区 / 空 URL / 降级 / 限流 / 超时 / 离线 / 磁盘等结构化提示（`online_notice` 与报错模态）；远程错误不自动跳歌，队列项保留，可 `r` 重试或 `n` 下一首。
- **缓存**：`~/Music/ymp/cache/netease/` 下 `audio/<id>/<quality>.<ext>` + `meta.json`（不含 cookie / 签名 URL）、`covers/<id>.<ext>`、`lyrics/<id>.json`、`tmp/`；写入采用 `tmp/.part.<pid>.<unique>` → 原子 `rename`；启动清理孤儿 `.part`；按 `max_size_mb`（默认 2048）与 `max_age_days`（默认 30）驱逐，保护当前曲、下一首、待解析项、预取项与下载中的目录；清理在线缓存不碰 `downloads/` 与本地曲库。
- **下载**：`~/Music/ymp/downloads/netease/<artist>/<album>/<disc>-<track> <title>.<ext>`，附 `cover.<ext>` 与同名 `.lrc`（仅未加密、可保存内容；VIP / 加密 / 不支持项跳过并说明）；目录与文件名清洗，重名自动加编号后缀；`disc`/`track` 缺省补零。入口在各歌单/专辑详情的「下载全部」（带确认模态），下载队列与失败重试在「下载与缓存」sheet（首页/舞台按 `d`）与设置 › 缓存。单曲独立下载入口暂无。
- **转码与入库**：默认 `transcode = "original"`，保留原始编码不转码；`aac`（AAC 256k）为 P1 占位（可选，但请求返回「暂未支持」，不内置 FFmpeg）。`add_to_library = false` 默认不自动加入本地曲库；设为 `true` 时下载成功会把下载目录加入曲库 roots 并触发重扫（保留原有曲库）。

### 主题、配色、双背景与频谱

- 四套内置主题：`midnight`（Tokyo Night 冷蓝夜）、`paper`（Gruvbox Light 暖纸，**默认**，`bg.base = #FBF1C7`）、`glass`（Rosé Pine 透明终端友好，`bg.base` 不绘制）、`amber`（琥珀 CRT 单色暖调）。
- `theme = "auto"` 根据 OSC 11 探测的终端背景明暗选择 `theme_auto_dark` / `theme_auto_light`（默认 midnight / paper）；终端不回应时偏向深色。
- 自定义主题：`~/.config/ym/ymp/themes/<name>.toml`，可覆盖 35 个语义 token（`[bg] [text] [accent] [state] [border] [spectrum] [lyrics] [progress] [hint]`），支持 256 色/ANSI16 回退、`NO_COLOR` 与 `icons = auto|unicode|nerd|ascii` 降级。
- **双背景：预设或自定义图片（每槽独立）**：
  - 正常背景 `[graphics] background_normal`：`yun` 云纹（默认）/ `shan` 远山 / `xing` 星图 / `none`；舞台背景 `background_stage`：`spot` 追光（默认）/ `aurora` 极光 / `star` 星海 / `none`。变暗 `background_dim_normal`（默认 35）/ `background_dim_stage`（默认 50）：配置接受 0..=100，设置页以 5% 步进滑条调节（同时作用于预设与自定义图；旧档位值仍合法）。
  - **自定义槽图**：`background_normal_image` / `background_stage_image` 填 `~/.config/ym/ymp/backgrounds/` 内的纯文件名（png / jpg / jpeg / webp，禁止路径分隔符、`..`、隐藏名）；留空表示用该槽预设。每槽独立参数：`background_{normal,stage}_fit`（`cover` 默认 / `contain` / `stretch` / `center`）、`background_{normal,stage}_scale`（0.1..=10.0，默认 1.0；设置显示 10%–1000%）、`background_{normal,stage}_x` / `_y`（-100..=100，默认 0）。正常 / 舞台可各用不同图片、互不同步。
  - **外观滑条**（设置 › 外观，5% 单位步进；`h`/`l`、`←`/`→` 或鼠标点击/拖动）：正常/舞台变暗 0–100%、正常/舞台缩放 10%–1000%（步进 5%）、正常/舞台 X/Y -100–+100（步进 5%）；仅背景预览中 `[`/`]` 与 `h`/`l` 同样 5% 步进。
  - 优先级：**槽自定义图片（文件存在且名合法）> 主题 TOML 显式 `background_image` > 该槽预设 > `none`（纯 `bg.base`）**。自定义图缺失时安全回退并提示一次「背景图片缺失 · 已改用预设」。
  - 预设由程序按主题 token 确定性渲染（无浏览器 / JS / RNG），变暗直接烘焙进图片，按主题名 + token 指纹 + 预设 + dim + 像素尺寸缓存到 `backgrounds/.kitty/bgpreset-*.png`；自定义图按文件名 + 内容指纹 + fit / scale / x / y / dim + 画布缓存，参数、图片或重命名变化时实时重烘焙重传。
  - 正常背景用于底层页与右侧 sheet 左侧，舞台背景仅在舞台整窗页；`background_fit` 旧键仅作用于显式主题背景图，预设按画布自适应（始终 cover）。
  - 背景是 Kitty 负 z 全窗图像层（不打洞，实底单元格自然遮住它）；需要 Kitty 终端且 `kitty_z = "on"`。Blocks / 非 Kitty / `kitty_z=off` 不画背景并提示。任意背景设置写回（预设、槽图、库内选择、预览调参）都会自动把 `kitty_z = "on"` 保注释写回配置。
- **背景库与 mini yazi 上传**（设置 › 外观）：
  - 新行「正常背景图」「舞台背景图」显示当前自定义文件名或「未选择」；`Enter` 打开对应槽的背景库（设置页内居中面板，非整窗；互不同步列表）。背景库只列 `backgrounds/` 直属图片（排除隐藏、`.kitty`、目录、非图）：`j/k`、`g/G`、`PgUp/PgDn` 选择，`Enter/Space` 或单击/双击应用到该槽并写回，`u` 上传，`r` 重命名，`d/Delete` 删除（确认），`Esc` 返回。选中预设 chips 只清除该槽自定义图。
  - `u` 打开 **mini yazi 上传选择器**（`FilePicker` 能力但画在较小的居中面板：宽 `min(cols-4,72)`、高 `min(rows-4,18)`，不再占满全窗）；在 C 及以上（面板内部宽 ≥54）右侧带**预览栏**：Kitty 终端用独立 Kitty 图片层（z=0，自有 image id）显示选中图片真实预览——异步解码、最长边 clamp 1024px、最近 8 张缩略图缓存、换目录/关闭/进入命名模态即删除自有图；非 Kitty（Truecolor）回退半块像素预览，XS 46×12 不显示预览栏。选中图片后进入命名模态（默认源文件名主干，扩展名固定、可输入 / 粘贴，校验非空、≤64 字符、非法字符；重名需再按 `Enter` 覆盖；源即目标时跳过复制），确认后复制到 `backgrounds/<name>.<ext>` 并写回当前槽；`Esc` 逐级返回。
  - 重命名保留扩展名、冲突二次确认，并同步更新 normal / stage 中的旧引用；删除被引用图会清除对应槽引用；写回与操作只在 `backgrounds/` 内的合法普通文件上进行。
- **仅背景预览**：设置 › 外观「背景预览」选正常 / 舞台后按 `Enter/Space`（或鼠标在「背景预览」行/chip 上按住）进入全屏预览：只显示该槽真实背景，隐藏所有界面 chrome（Kitty 负 z 透出背景图像；非 Kitty 显示纯 `bg.base` + 底部极简提示）。`Esc`/`s`/`Enter` 退出回设置并保留位置，`Tab` 切槽；自定义图用 `←/→` 调 x ±5、`↑/↓` 调 y ±5、`[`/`]` 调 scale ±5%（0.05，10%–1000%）、`f` 循环 fit、`h/l`（或 `-`/`_`、`+`/`=`）调该槽 dim ±5%（0–100 clamp），每次调节即时写回并重烘焙 / 重传；预设 / 未选自定义图时位置 / 缩放 / 适应提示「预设不可调整位置 · 先选自定义背景」（dim 仍生效）。
- **进度条样式实时预览**：设置 › 外观底部固定显示当前进度条样式（`scale` / `bar` / `minimal`）的示例条与已播 / 总时长示例（随主题、时间格式与切换即时重绘；L/M/S/C 完整显示，XS 精简为一行）。
- **主题导入背景图**（0.0.2 起保留）：主题 TOML 顶层 `background_image / background_fit / background_scale / background_position / background_x / background_y / background_dim`，源图放 `~/.config/ym/ymp/backgrounds/`，转码缓存同目录 `.kitty/`；槽自定义图片优先于它。
- **频谱**：8 种样式 `caps`（默认）/ `bars` / `mirror` / `dots` / `blocks` / `wave` / `vector` / `rings`（旧值 `peaks` 兼容映射为 `caps`）；`spectrum_bands` 16–64（默认 32）、`spectrum_rows` 4–8（默认 7）、`spectrum_smoothing` 0.2/0.5/0.8（默认 0.5）、`spectrum_fps` 15/30/60（默认 30）、`spectrum_peaks` 默认开、`spectrum_mirror` 默认关、`spectrum` 总开关。舞台里频谱位于封面正下方并与封面同宽；设置 › 频谱分区带实时预览；`b` 循环样式。
- **动效三档**：`[ui] animations = "full"`（默认，完整）/ `"lite"`（精简）/ `"off"`（关闭；`reduce_motion = true` 等价别名）；`full` / `lite` 的持续动效按 `spectrum_fps` 与 `lyric_frame_divisor` 运行，`off` 时层切换瞬时、频谱静止、空闲不重绘。

### 播放列表、命令面板与帮助

- 播放列表右侧 sheet（`Ctrl+P`）：查看、播放、删除；缺失曲目计数提示。保存队列（`Ctrl+S`）为居中模态输入名称，同名再叠覆盖确认；也可从曲库保存。
- 命令面板（`Ctrl+K`）：居中模态（底层界面保留可见并压暗，仅面板实底），分类标签（全部 / 动作 / 曲目 / 歌单 / 主题）可点击，条目带右对齐快捷键，支持过滤、滚轮与单击/双击。
- 帮助整页（`?` / `h`）：两栏 6 组（播放、舞台与右栏、呼出层、层内与列表、会话、鼠标与焦点），由 `effective_keymap()` 动态生成，中英双语。
- `≡` 菜单（`m`）：右侧 sheet 的可点击入口清单（舞台、搜索、队列、设置、帮助、命令面板、播放列表、保存、选择器、下载缓存、歌词/频谱选项、来源切换、引导、脱离、结束会话），补齐所有快捷键的鼠标路径。

### TUI「云幕 II」

- **三层世界与三形态**：底层页（首页封面馆 + 全宽走带）；整窗页（舞台、设置、帮助、搜索、详情、文件选择器、终端引导；舞台可叠加在详情/搜索/帮助/设置等整窗页之上，`Esc` 返回原页）；居中模态（登录四法、报错、确认、保存队列、下载全部、清理、命令面板）——与右侧 sheet、设置页子视图（背景库/上传/命名/删除确认）一样只压暗而不清空底层：普通主题用 `BgScrim + DIM`，**Kitty 背景图激活时仅加 `DIM`（不涂不透明背景色，背景图始终可见）**；仅面板自身实底，模态并清理外围 1 格宽字符保护边框；右侧 sheet（队列、播放列表、下载与缓存、≡ 菜单、歌词选项、频谱选项）。`Esc` 逐级关闭；同层热键直接互切；模态只能由按钮 / `Esc` / 确认键关闭。
- **首页封面馆**：顶栏 1 行（`♪ ymp · 会话 · 状态`、来源胶囊 `本地 / 网易云`、账号、`/ 搜索`、`≡ 菜单`）；按系统时间 7 档问候（如「清晨好，夜航船。」「夜深了，夜航船。」）；3 张推荐卡（在线为每日推荐 / 私人漫游 / 我的歌单，卡片文案随登录态显示真实提示而非占位）；馆藏 tabs；封面墙（L 6×2、M 6×1、S 5×1、C 3 列、XS 4 枚）；本地「歌单」与在线「我的歌单 / 推荐歌单」为方形封面块 + 下方歌单名/首数（在线含创建者）文案网格（L 6 列 16×8 封面、M 6 列 12×6、S 5 列、C 3 列、XS 紧凑条 + 选中项标题）；本地专辑、文件夹与艺术家 tile、无封面/无缩略图占位使用 alto-clef 谱号图标；Kitty 终端下首页可见 tile 由 `HomeArtEngine` z=0 高清图层覆盖（谱号直接上传内嵌 512×512 PNG；在线歌单有封面路径且未失败时显示异步加载的 ≤512px 封面 PNG；非 Kitty 仍有半块谱号与 Truecolor 24×24 缩略图回退；全页/模态隐藏，右侧 sheet 仅保留左侧不重叠 tile；跳过每日/漫游门禁、本地歌单网格与曲目行）；歌单条；空曲库 / 扫描加载 / 在线未登录/过期/错误 / Blocks 降级等状态页。
- **全宽走带**：贴满终端全宽（无左右留白），≥68 列为 4 行（顶线 + 3 行内容），更窄为 3 行；含迷你封面（Kitty 终端用 z=0 独立图层显示真实封面并按 CoverCache 缓存，未就绪/失败/非 Kitty 显示谱号图标占位）、曲名、时间、迷你频谱、传输键、模式标签（点击按 1→2→3→4→5→1 顺序循环顺序/倒序/洗牌/单曲/列表，乐观更新状态，`r` 仍单独切 repeat）、**可见音量滑条**（`70% ━━━●──`，L/M 宽 11 列时 4 列读数 + 6 列轨道，S 宽 7 列时 4 列读数 + 2 列轨道；按住左右拖动、5% 吸附、松开提交，`0` 静音仍保留）、进度条、状态 / 音质 chip 与 1 行上下文键提示；右侧 sheet 打开时走带保持可见。
- **舞台整窗页**（`Ctrl+F`）：**左侧封面/信息栏 + 右侧仅歌词**。非 XS 左右分栏居中：左栏宽约 `cols*40/100`（至少 `cw+2*pad`，右栏至少约 20 列），封面 → 与封面同宽频谱 → 信息块（标题、艺人·专辑、来源/格式/在线缓存、进度+时间、控制+模式、**音量滑条**、**收藏 + 音质芯片**、下一首）在左栏水平居中、整块在内容区垂直居中（L/M/S 8 行；C 15–19 行用紧凑 6 行：标题、艺人·专辑、进度+时间、控制+模式、音量、收藏+音质，C ≥20 行用 8 行；C 窄高时封面高度/频谱自适应收缩，C 52×15 无频谱）；XS 46×12 右栏上方为 5 行信息（标题+收藏在右端、艺人·专辑、meta+音质在右端、进度+时间、控制+模式+右侧 10 列音量控件），歌词占行 6..=10。**左栏控件**：可见音量滑条（`音量 70% ━━━●──`，复用走带 `footer::draw_volume_widget`/`volume_bar_rect`，按住拖动 5% 吸附、松开提交 Volume RPC，与走带共用 `model.volume_drag_rect`）；收藏芯片（`♥ 已收藏` / `♡ 收藏` / EN `♥ Liked` / `♡ Like`，pending 加 `…`；仅网易云远程曲且已登录可切换，本地曲或未登录点击仅提示）；音质芯片（`音质 高解析` / `Quality Hi-Res`，点击在 `online.quality_options(cfg.providers.netease.quality)` 中轮换并调用 `online_set_quality` 写回配置值、入队 `OnlineSetQuality`，真实写回由 daemon 完成）。**右侧只显示歌词**：移除「歌词 / 可视化 / 封面氛围」标签栏与可视化/氛围视图，`t` 不再切换右栏（`stage_cycle` 保留在 64 个可配置动作中但默认不绑定，文案「右栏切换（已移除）」且 unbound 不出现在帮助）；右栏歌词水平 padding L/M 2 列、S/C 1 列并水平居中，当前行及翻译整体垂直居中。`c` 隐藏封面（频谱留在原列）、`y` 循环歌词四态、`z` 频谱选项 sheet、`l` 歌词选项 sheet（7 行，含字号 small/medium/large 轮换并写回 `lyrics.font_size`）、`b` 循环频谱样式、`R` 重试/刷新当前在线媒体（同时重置 liked 状态以允许重新拉取）。在歌单详情（在线「我的歌单」曲目页等）、搜索、帮助、设置等整窗页按 `Ctrl+F` 会把舞台叠加在该页之上，`Esc` 关闭舞台后回到原页；文件选择器/文本输入/模态下不劫持。
- **设置整窗页**（`s`）：7 分区——外观（21 行：主题、语言、正常 / 舞台背景预设、正常 / 舞台背景图与背景库、适应方式、**8 条 5% 步进滑条**（正常/舞台变暗 0–100%、缩放 10%–1000%、X/Y -100–+100，支持点击/拖动与 `h`/`l` 步进）、背景预览、动效、进度条样式 + 实时示例条、时间格式、鼠标、键位提示）、歌词（7 行：逐字歌词、翻译、**字号** small/medium/large、歌词偏移、跟随歌词、帧率分频、显示歌词）、频谱（含实时预览）、在线（账号、启用、音质、下载转码、下载入库、隐私/免责声明）、播放（21 行：默认模式、**音量 0–100 5% 步进滑条（写回配置并实时发送 Volume RPC）**、无缝、预载、预取、ReplayGain、混排队列、恢复会话、**均衡器（唯一入口）：开关、9 项预设（平直/流行/摇滚/爵士/古典/低音/高音/人声/自定义）、前级增益滑条（-12..+12 dB，步进 1 dB）、10 段频段滑条（31 Hz–16 kHz，-12..+12 dB，步进 1 dB）**）、缓存（缓存上限 / 保留天数 / 启动清理 / 清理在线缓存 / 下载队列与重试 / 清理下载确认）、键位（只读键位表）。改动即时生效并以保注释方式写回 `config.toml`（在线启用/音质由守护进程写回）；**均衡器调整先写回 13 个 `[audio] equalizer_*` 键（失败仅 warning、不发送 RPC），再经 `set_equalizer` RPC 即时应用到音频引擎（不重建输出流），无新增快捷键/菜单/CLI 入口**。
- **响应式**：`L ≥104×36`、`M ≥88×26`、`S ≥68×20`、`C ≥52×15`、`XS ≥46×12`；低于 46×12 显示「终端窗口过小」提示页（如 40×10）。小窗仍可播放/暂停、切歌、看进度、开队列/命令面板/设置/舞台。
- **鼠标**：所有 chip / 行 / 走带 / 封面 / tab / 按钮都有热区；走带迷你封面进舞台、播放键切换、模式标签点击循环 5 预设、音量按住左右拖动、进度条点击/拖动 seek；设置页滑条点击轨道任意位置设定值并支持按住拖动（松开提交写回）；mini yazi 预览栏空白区不误触列表行；右侧 sheet 点左侧关闭，居中模态点外部不关闭；滚轮只滚栈顶；无 hover 悬停（终端不上报无按键移动）。
- **文件选择器**（`Ctrl+O`）：yazi 风格整窗页（曲库目录等），路径面包屑、目录优先、`/` 过滤、`.` 隐藏文件、`Ctrl+L` 路径跳转（支持粘贴）、右侧预览/元数据、鼠标滚轮/单击/双击与按钮。上传自定义背景图改用设置 › 外观背景库里的 **mini yazi 上传面板**（较小居中，不占满整窗；L/M/S/C 右侧预览栏在 Kitty 下为真实图片预览、非 Kitty 半块回退，XS 无预览栏）。
- **终端引导**（`Ctrl+T` / `--terminal-guide`）：整窗页提供 Kitty / Ghostty / WezTerm 的 Homebrew 命令、链接与 tmux/SSH 提示；不支持工具时首次自动显示，`--no-guide` 跳过。

## 环境要求

- **macOS 13 或更高版本**（Apple Silicon 上开发与验证）。
- **Rust 1.95 或更高版本**（`rust-version = "1.95"`，CRIA / compio 栈所需；本地用 rustc 1.100.1 开发验证）。
- 支持 **Kitty 图形协议** 的终端（kitty、Ghostty、WezTerm 等）可获得最佳封面 / 双背景 / 负 z 分层效果；iTerm2 内联图与半块字符（Blocks）作为回退，任何终端都可使用（`-g auto|kitty|iterm|blocks|off`）。tmux / SSH 下负 z 保守关闭，建议手工确认。
- **无需 ffmpeg 或其他外部播放器**；在线功能需网络，但默认关闭且不主动联网。
- `ymp --probe` 可查看终端与音频后端能力。

## 安装

需要 Rust 工具链（`rustup` 或 Homebrew 的 `rust`，`rust-version = "1.95"`）。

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

- 界面内 `Space` 播放/暂停，`?` 查看帮助，`Tab` 在本地与网易云之间切换来源，`Ctrl+F` 打开舞台，`q` 脱离后台继续播放，`Ctrl+Q` 停止并结束会话。
- 不带路径启动时使用当前目录（或配置 `[library] default_dir`）；目录/文件/`.m3u8` 均可作为启动参数。
- 在线操作（登录、搜索、下载、清理）都在 TUI 内完成；CLI 保持精简，没有新增在线子命令。

## 命令行（精简版）

`ymp` 的 CLI 已刻意精简，日常操作集中在 TUI；未列出的旧命令/选项（如 `queue`、`playlist`、`mode`、`repeat`、`mute`、`stop` 子命令及 `--config-dir`、`--replace-queue`、`--no-recursive`、`--device`、`--cell-aspect`、`--list-devices` 等旧参数）已移除，输入时会给出提示（退出码 2），对应能力仍在 TUI 内完整提供。

### 启动参数

| 参数 | 取值 | 默认 | 作用 |
| --- | --- | --- | --- |
| `[PATH]...` | 目录 / 音频文件 / `.m3u8` | 当前目录/配置 | 曲库与队列输入，可多个；合并去重 |
| `--session <NAME>` | `[A-Za-z0-9._-]{1,64}` | `default` | 会话名；不存在则启动 |
| `-m, --mode <MODE>` | `seq` `rev` `shuffle` `one` `all` | `seq` | 播放模式预设 |
| `--volume <0-100>` | 0–100 | 配置 `[playback] volume`（默认 70） | 传入时覆盖本次启动音量；运行时调整写入会话快照，不回写配置 |
| `--play` | 开关 | 关 | 建立曲库后立即播放 |
| `-g, --graphics <BACKEND>` | `auto` `kitty` `iterm` `blocks` `off` | `auto` | 封面后端 |
| `--no-guide` / `--terminal-guide` | 开关 | — | 跳过/显示终端安装引导 |
| `--probe [--json]` | 开关 | — | 打印终端/音频/配置路径探测后退出 |
| `--lang <cn|en>` | `cn` / `en` | 读取配置 | 界面语言；单独使用只写配置并退出 |
| `-h` / `--help` / `-v` / `-V` / `--version` | — | — | 简洁/完整帮助、版本信息 |

隐藏调试入口保留：`--config <FILE>`、`--no-restore`、`--quit`（旧别名）、`--daemon-internal`、`--selftest`、`--print-default-config`。（`--render` 渲染新版 TUI 离屏文本，仍保留。）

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

说明：`status --json` 目前只包含会话/播放字段（含 `buffering`），暂无在线 provider / 来源 / 音质字段；在线状态由 TUI 通过 `online_status` 等协议命令获取。

## 配置

主配置：`~/.config/ym/ymp/config.toml`（优先级：`YM_CONFIG_DIR` > `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`；可用隐藏 `--config <FILE>` 指定单次文件）。

- 旧 `~/.config/ymp/config` 中的 `lang` 会自动迁移到新文件，旧文件保留；可手动清理。
- `ymp --lang cn|en` 与设置页改动都以保注释方式写回 `config.toml`；未知键给出警告，类型/范围错误退出码 2 并指出 `file:line: key`。
- 主题：`~/.config/ym/ymp/themes/<name>.toml`；自定义背景图与背景库目录：`~/.config/ym/ymp/backgrounds/`（上传的图片也复制到这里）；背景缓存：`~/.config/ym/ymp/backgrounds/.kitty/`；播放列表：`~/.config/ym/ymp/playlists/*.m3u8`。
- 会话状态/快照：`~/.local/state/ym/ymp/`；索引/封面缓存：`~/.cache/ym/ymp/`。
- 在线凭据：`~/.config/ym/ymp/providers/netease/auth.json`（0600，文件所在目录 0700；独立于 `config.toml`，不进快照/日志/status/probe）。
- 在线缓存：`~/Music/ymp/cache`（默认）；在线下载：`~/Music/ymp/downloads`（默认）。
- 完整默认配置可用 `ymp --print-default-config` 打印（包含 `[playback] [audio] [library] [graphics] [lyrics] [session] [integration] [ui] [providers.netease] [providers.netease.cache] [providers.netease.download]` 与 `[keys]` 示例）。

主要默认值与示例：

```toml
# ~/.config/ym/ymp/config.toml
lang = "cn"                 # cn | en
theme = "paper"             # paper（默认暖纸）| midnight | glass | amber | auto | themes/ 下名称
theme_auto_dark = "midnight"
theme_auto_light = "paper"

[playback]
default_mode = "seq"        # seq | rev | shuffle | one | all
volume = 70                 # 0..100（设置滑条 5% 步进；写回并实时发送 Volume）
volume_curve = "perceptual" # linear | perceptual
gapless = true
preload = true
prefetch_next = true        # 在线播放时预取下一首
mix_queue = true            # 本地 + 在线混排；改动在重启会话后生效
replaygain = "off"          # off | track | album

[audio]
device = "default"          # 设备名或 UID
sample_rate = "auto"        # auto | 44100 | 48000 | 96000
output_buffer_ms = 150
equalizer_enabled = false   # 均衡器开关（设置页 s 内调整；默认关闭）
equalizer_preset = "flat"   # flat | pop | rock | jazz | classical | bass | treble | vocal | custom
equalizer_preamp_db = 0.0   # -12.0..=12.0 dB
equalizer_band_31 = 0.0     # 以下 10 段：31/62/125/250/500/1k/2k/4k/8k/16k Hz，-12.0..=12.0 dB
equalizer_band_62 = 0.0
equalizer_band_125 = 0.0
equalizer_band_250 = 0.0
equalizer_band_500 = 0.0
equalizer_band_1000 = 0.0
equalizer_band_2000 = 0.0
equalizer_band_4000 = 0.0
equalizer_band_8000 = 0.0
equalizer_band_16000 = 0.0

[graphics]
backend = "auto"            # auto | kitty | iterm | blocks | off
kitty_z = "auto"            # auto | on | off；双背景/负 z 需 on（选背景预设会自动写 on）
spectrum = true
spectrum_style = "caps"     # caps | bars | mirror | dots | blocks | wave | vector | rings
spectrum_bands = 32         # 16..64
spectrum_rows = 7           # 4..8
spectrum_smoothing = 0.5    # 0.0..0.95
spectrum_fps = 30           # 5..60
spectrum_peaks = true
spectrum_mirror = false
background_normal = "yun"   # yun | shan | xing | none
background_stage = "spot"   # spot | aurora | star | none
background_dim_normal = 35  # 0..=100；设置滑条 5% 步进（预设与自定义图共用）
background_dim_stage = 50   # 0..=100；设置滑条 5% 步进（预设与自定义图共用）
background_fit = "cover"    # cover | contain | stretch | center（仅显式主题背景图）
background_normal_image = "" # backgrounds/ 内文件名；空 = 使用正常背景预设
background_stage_image = ""  # backgrounds/ 内文件名；空 = 使用舞台背景预设
background_normal_fit = "cover"   # cover | contain | stretch | center（正常自定义图）
background_stage_fit = "cover"    # cover | contain | stretch | center（舞台自定义图）
background_normal_scale = 1.0     # 0.1..=10.0（设置滑条 10%–1000%，5% 步进）
background_stage_scale = 1.0      # 0.1..=10.0
background_normal_x = 0.0         # -100.0..=100.0（设置滑条 -100–+100，5% 步进）
background_normal_y = 0.0
background_stage_x = 0.0
background_stage_y = 0.0

[lyrics]
enabled = true
word_lyrics = true          # 逐字歌词
translation = true          # 翻译
font_size = "medium"        # small | medium | large；字号档位（终端用歌词条目行距/留白体现）
offset_ms = 0
lyric_frame_divisor = 2     # 1..8

[ui]
mouse = true
animations = "full"         # full | lite | off
icons = "auto"              # auto | unicode | nerd | ascii
max_fps = 30

[providers.netease]
enabled = false             # 默认不加载、不联网
quality = "hires"           # standard | higher | exhigh | lossless | hires + 5 个特殊档位

[providers.netease.cache]
directory = "~/Music/ymp/cache"
max_size_mb = 2048
max_age_days = 30
clean_on_startup = true

[providers.netease.download]
directory = "~/Music/ymp/downloads"
transcode = "original"      # original | aac（AAC 256k 为 P1 占位）
add_to_library = false

# [keys] 覆盖默认键位，例如：
# play_pause = ["space"]
```

### 主题与背景图示例

```toml
# ~/.config/ym/ymp/themes/midnight.toml（顶部 background_* 写在 [meta] 之前，显式图片优先于双背景预设）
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

槽自定义图片（`background_*_image`）优先于主题 TOML 的 `background_image`，再优先于该槽预设；正常与舞台槽各自独立。在设置页选择背景预设、槽图、背景库应用、上传或重命名、预览调参时，`ymp` 会自动把 `[graphics] kitty_z = "on"` 写入 `config.toml` 并立即生效；若手动修改主题 TOML 的背景字段，需自行开启 `kitty_z`（或通过设置页选择一次）。上传的图片位于 `~/.config/ym/ymp/backgrounds/<名称>.<扩展名>`，重命名 / 删除也在背景库内完成。

## 快捷键

默认键位可在 `~/.config/ym/ymp/config.toml` 的 `[keys]` 中按动作名覆盖（64 个可配置动作；一个动作可绑多个键，`[]` 解绑，冲突会在加载时报错）；帮助整页与提示由 `effective_keymap()` 动态生成。`cycle_mode` 默认不绑定独立按键；`stage_cycle` 保留为可配置动作但默认不绑定（`t` 默认空闲；右栏仅显示歌词，动作文案「右栏切换（已移除）」，未绑定不出现在帮助）；`downloads` 默认 `d`（首页/舞台打开下载与缓存，列表层内 `d`/`u` 仍翻页）；`page_down` 默认 `pgdn`；搜索范围切换 `search_scope_next` 默认 `ctrl+b`。

| 键 / 操作 | 作用 |
| --- | --- |
| `q` / `Ctrl+C` | 脱离 UI，后台继续播放 |
| `Ctrl+Q` | 停止播放并结束当前会话 |
| `Esc` | 逐级：关闭栈顶层 → 返回上一级下钻 → 清过滤/退出搜索 → 脱离 |
| `?` / `h` | 帮助整窗页（两栏 6 组） |
| `Space` | 播放 / 暂停（空闲时播放当前选中项） |
| `Enter` | 播放选中项 / 进入专辑或艺术家（封面墙）/ 打开在线歌单；在首页在线卡片上进入歌单或提示 |
| `n` / `p` | 下一首 / 上一首 |
| `←`/`→`、`,`/`.` | 后退 / 前进 5 秒 |
| `Shift+←/→` | 后退 / 前进 30 秒 |
| `+`/`-`（含 `=`/`_`）、`0` | 音量 ±5、静音切换 |
| `j`/`k` 或 `↓`/`↑`、`d`/`u`、`g`/`G` | 列表移动、翻页、首尾；**首页/舞台按 `d` 打开「下载与缓存」sheet**（列表层内 `d`/`u` 仍翻页，`PgUp`/`PgDn` 通用） |
| `1`–`5`、`r` | 五种模式预设（顺序/倒序/洗牌/单曲/列表）、切换 repeat |
| `o` | 切换排序（仅本次界面） |
| `Tab` | 切换来源：本地 ↔ 网易云（首次切换会按需读取在线状态，不主动联网） |
| `Ctrl+B` | 搜索页切换范围（本地：全部/曲目/专辑/艺术家；在线：歌曲/专辑/艺术家/歌单）；`←`/`→` 同样可用 |
| `Ctrl+F` | 打开 / 收起舞台整窗页；在歌单详情 / 搜索 / 帮助 / 设置等整窗页上可叠加打开舞台，`Esc` 返回原页（文件选择器/文本输入/模态不劫持） |
| `/` | 搜索整窗页（本地过滤 / 在线搜索） |
| `s` | 打开设置整窗页；设置页内按 `s` 关闭 |
| `v` | 展开 / 收起右侧队列 sheet |
| `m` | 打开 `≡` 菜单右侧 sheet |
| `l` | 歌词选项 sheet（舞台/底页；7 行含字号、小屏可滚动、点击按滚动窗口映射）；其他页面跳到设置 › 歌词 |
| `z` | 频谱选项 sheet；在设置页 `z` 循环下一频谱样式、`b` 上一个 |
| `b` | 直接循环 8 种频谱样式（底页/舞台） |
| `c` | 舞台封面显隐（频谱留在原列） |
| `y` | 歌词四态：逐字 + 翻译 → 逐字 → 整行 → 关闭 |
| `t` / `stage_cycle` | 默认空闲（舞台右栏仅显示歌词，不再切换右栏；`stage_cycle` 保留为可配置动作但默认未绑定，文案「右栏切换（已移除）」，未绑定不出现在帮助） |
| `f` | 底页：切换列表跟随播放；舞台：暂停/恢复歌词跟随滚动 |
| `e` / `a` / `x` / `Delete` / `K` / `J` / `Ctrl+U` | 下一首播放 / 加入队尾 / 移除 / 队列上移 / 下移 / 清空（确认） |
| `Ctrl+G` | 选中当前播放曲 |
| `Ctrl+P` / `Ctrl+S` | 打开播放列表 sheet / 保存队列模态 |
| `Ctrl+K` | 命令面板（居中模态，分类标签可点击） |
| `Ctrl+O` | 打开文件/文件夹选择器（整窗页） |
| `F5` / `Ctrl+R` / `Ctrl+T` | 重新扫描曲库 / 刷新封面缓存 / 终端安装引导 |
| `w` / `Ctrl+←` | 焦点循环 / 反向焦点 |
| `Alt+1`–`Alt+4` | 本地视图：全部 / 专辑 / 艺术家 / 文件夹 |
| `R`（舞台内） | 重试 / 刷新当前在线媒体（同时重置当前曲 liked 状态以允许重新拉取） |
| `r` / `R`（在线首页）、`r`（登录/报错） | 重试加载 / 刷新二维码 / 重试当前操作 |
| 设置页 | `1`–`7` 跳分区、`j`/`k`（`↑`/`↓`）换行/换分区、`h`/`l`（`←`/`→`、`Tab`）换选项对滑条为 ±5% 步进、`Enter`/`Space` 激活、`z`/`b` 循环频谱样式、`Esc` 关闭；滑条可点击轨道或按住拖动（松开提交） |
| 背景库（设置 › 外观） | `j`/`k`、`g`/`G`、`PgUp`/`PgDn` 选择、`Enter`/`Space` 或单击/双击应用、`u` 上传（mini yazi）、`r` 重命名、`d`/`Delete` 删除（确认）、`Esc` 返回 |
| mini yazi 上传 / 命名模态 | `Enter` 选图或确认、`Esc` 逐级返回；命名模态支持字符输入、`Backspace`/`Delete`、`←/→`/`Home`/`End`、`Ctrl+U/A/E` 与 bracketed paste；重名需再按 `Enter` 覆盖 |
| 仅背景预览 | `Esc`/`s`/`Enter` 退出（保留位置）、`Tab` 切槽；自定义图：`←`/`→` x ±5、`↑`/`↓` y ±5、`[`/`]` scale ±5%（0.05，10%–1000%）、`f` 循环 fit、`h`/`l`（`-`/`_`、`+`/`=`）dim ±5%（0–100 clamp）；鼠标按住「背景预览」进入、松开退出 |
| 登录模态 | `1`–`4` 选方式、`m`/`M` 或 `Tab`/`Shift+Tab` 切换、`r` 刷新二维码 / 重新开始、`Esc` 取消、`Enter` 提交 |
| 确认模态 / 报错模态 | `Enter`/`y` 确认、`n` 取消；报错：`r` 重试、`n` 下一首、`Esc` 关闭 |
| 下载与缓存 sheet | `j`/`k` 选择、`r` 重试失败项、`Enter` 重试/查看已下载路径、`c` 清理在线缓存（确认）、`C` 清理下载（确认）、`o`/`O` 显示缓存/下载目录 |
| 鼠标 | 顶栏/走带/tab/chip/按钮点击、走带模式标签点击循环 1–5、音量按住左右拖动（松开提交；舞台音量滑条与走带共用拖动状态）、舞台收藏/音质芯片点击、列表/封面墙/歌单网格单击选中/双击播放、滚轮、进度条点击/拖动、设置滑条点击/拖动、右侧 sheet 点左侧关闭、文件选择器与 mini yazi 滚轮/单击/双击 |

在文本输入状态（搜索、命令面板、路径/保存名/过滤、登录字段）中字符键归输入框；支持 bracketed paste。

## 界面布局与交互（云幕 II）

- **底层页**：顶栏 1 行 + 首页封面馆 + 全宽走带；没有常驻侧栏或常驻队列。
- **首页封面馆**：问候区（按系统时间 7 档，L/M 显示问候 + 问句，C/XS 只显示问候）；3 张推荐卡（L/M/S 显示，C 通栏「继续听」，XS 单卡）；馆藏 tabs；封面墙；歌单条；空态/加载/在线错误/Blocks 降级提示。
- **走带**：迷你封面（点击进舞台；真实封面未就绪/非 Kitty 时显示谱号图标）、曲名与缓存/待播状态、时间与迷你频谱、传输键与模式/音量（可见迷你滑条 `70% ━━●──`，可按住左右拖动）、进度条、状态或音质 chip（如 `本地 · FLAC 24/96`、`在线 · 云端缓存 68%`、`缓冲中`）、1 行上下文键提示；宽度 ≥68 列 4 行，否则 3 行。
- **舞台**：左栏居中（封面 → 同宽频谱 → 信息块：标题、艺人·专辑、来源/格式、进度+时间、控制+模式、音量滑条、收藏+音质、下一首）+ 右栏仅歌词（水平居中、当前行及翻译垂直居中、按右栏高度动态铺满、`font_size` 调行距）；XS 为左封面/频谱 + 右上方 5 行信息、歌词占行 6..=10；顶部有「正在播放」条与面包屑；在线缓存中、降级、VIP / 版权错误等状态在舞台呈现（错误叠居中模态）。
- **弹层**：整窗页不透明整窗一块面、只用细线分隔；居中模态采用 sheet 式处理——底层界面与背景保留可见并压暗（正常主题 `BgScrim + DIM`；使用 Kitty 背景图时仅 `DIM` 以透出背景），只有面板本身是连续实底面，并在面板外围保留 1 格宽字符保护带以免破坏边框；右侧 sheet 贴右缘（宽 L 44 / M 33 / S·C·XS 28 列），左侧压暗，采用与模态相同的规则（Kitty 背景图激活时只 `DIM` 不涂 `BgScrim`，`v` 队列等不会把背景盖灰）；设置页子视图（背景库/上传/命名/删除确认）的全窗遮罩同样在背景图激活时仅 `DIM` 并保留底层字形；栈顶接收输入（焦点陷阱）。命令面板、登录/报错/确认等所有模态都有可点击按钮。
- **响应式**：L ≥104×36、M ≥88×26、S ≥68×20、C ≥52×15、XS ≥46×12（最小可用 46×12）；过小（如 40×10）只显示放大窗口提示。窄窗下设置页标签可能截断，可滚动操作。

## 在线隐私、合规与免责声明

- **账号与范围**：在线功能仅使用**用户本人账号**，在接口权限内访问普通未加密音频流；不做共享账号、第三方 Cookie 池或代理接口。
- **不做解密 / 不绕过限制**：不实现 `.ncm` 或任何 DRM（Widevine / FairPlay 等）解密，不绕过付费墙、地区限制或版权保护；VIP / 加密内容仅在会员权限内在线播放 / 应用内缓存（缓存受 TTL 与容量限制，登录过期或登出后应清理），**不开放下载导出**。
- **主动下载**：仅针对未加密、可保存的内容；默认 `transcode = "original"` 原样保存，不内置 FFmpeg；转码不是解密步骤。
- **凭据安全**：Cookie、密码、验证码、二维码 key 只存在内存或 `~/.config/ym/ymp/providers/netease/auth.json`（文件 0600、目录 0700、原子写入）；`Debug` 与日志、`status`、`probe`、会话快照均不包含凭据（协议层使用 `SecretString` 脱敏）；协议错误与远程消息会清洗 URL/控制字符。登出会删除凭据文件、清空内存并将 `enabled` 写回 `false`。
- **Cookie 导入**：仅接受 `https` 网易域名；校验成功才保存；解析错误不回显内容。
- **文件清理**：缓存/下载清理不跟随符号链接；清理缓存不碰 `downloads/` 与本地曲库；清理下载需二次确认且不碰本地曲库。
- **风险提示**：网易云接口为非官方接口，可能随时变更、限流或触发风控而失效；第三方网络层使用 CRIA（`cria-api` 0.1.2，MIT 许可）。本项目仅供个人学习与自用，请遵守所在地区法律法规及平台服务条款；因使用在线功能产生的账号、网络或法律风险由使用者自行承担。

## 已知限制

- 仅支持 macOS 13+，无 Linux/Windows 版本。
- **未手测的在线路径**：真实网易云账号的登录、搜索、播放、下载、缓存清理、在线收藏/喜欢（`likelist` / `song_like`）尚未在真实网络/账号下手工验证；自动化测试全部使用本地 fake / 无真实网络。真实使用前请自行小范围确认，并预计非官方接口可能失效。
- **终端手工矩阵待验证**：真实终端下的 Kitty 负 z 与双背景像素、自定义图实时缩放 / 位置 / 明暗重传、mini yazi 预览图位置与底部迷你封面 z=0 覆盖/切歌删除、首页 Kitty 高清 tile 图层（512 谱号 PNG / 歌单封面）、舞台新单栏歌词布局与收藏/音质/音量控件、歌词字号/行距真机手感、Blocks 半块封面、iTerm2 内联图、tmux / SSH 行为需要手工验收；真实手机扫描登录二维码（尤其 46×12 / 60×20 等小窗与 `NO_COLOR` 终端）需要真机确认；旧版 macOS 的 Opus 支持取决于系统 AudioToolbox。
- **在线推荐、每日推荐与私人漫游（已接入，真实网络待联调）**：`推荐歌单` 用 CRIA `personalized`（`/api/personalized/playlist`），游客可浏览，网格显示真实封面缩略图；`每日推荐` 用 `recommend_songs_v1`（`/api/v3/discovery/recommend/songs`，xeapi；协议/解码类失败降级 `recommend_songs` 一次），`私人漫游` 用 `personal_fm`（`/api/v1/radio/get`），两者均需登录，点击 tab/卡片打开全窗详情页（播放全部/加入队列/下载全部/`R` 重新加载）。**以上接口与响应包装形状均未在真实账号/网络下联调**，真实服务返回字段/风控/加密变化可能导致失败；请以实际账号小范围验证。歌单封面在 Kitty 终端由首页高清 tile 图层显示 ≤512px 封面 PNG，非 Truecolor 回退 24×24 半块缩略图、其余终端/失败回退谱号图标；专辑 / 艺术家 tab 导向在线搜索；当前播放远程曲封面仍经 `online_cover`；远程曲歌词为空时显示「在线歌词暂不可用 · R 重新获取」空态。
- **在线收藏/喜欢（已接入，真实网络待联调）**：舞台收藏芯片经 CRIA `likelist`（`POST /api/song/like/get`，需 uid）与 `song_like`（`POST /api/song/like`）及新 RPC `online_liked_songs` / `online_set_song_like` 异步接入；liked 列表登录后按需一次拉取（失败静默并置 loaded 防每帧重拉，舞台 `R` 可重试），本地曲/未登录不可收藏（点击仅提示），已登录采用乐观 pending、失败回滚并 toast；登录/登出/过期/账号切换/清缓存会清理 liked 状态。**以上接口与响应形状、风控/加密未在真实账号/网络下联调**，可能失败；收藏状态目前仅在舞台展示，列表页暂无喜欢标记。
- **首页高清 tile 图层**：仅在 Kitty 终端生效（非 Kitty / 无图形协议仍用半块谱号与 24×24 RGB 缩略图回退）；Clef 以 512×512 PNG 在 Kitty 以 z=0 层显示；全页/模态隐藏，右侧 sheet 仅保留左侧不重叠 tile；歌单封面 URL 改为 `param=512y512` 会增加少量下载体积。
- **舞台**：`[lyrics] font_size` 字号档位以条目行距/留白与可见行数体现（终端无法缩放字形像素），默认 medium 行距比旧版更宽；XS 信息/歌词区紧凑；`stage_cycle` 默认空闲但保留动作兼容；C 窄高时封面高度/频谱自适应收缩（C 15–19 行紧凑 6 行、C 52×15 无频谱）；收藏芯片仅对当前网易云远程曲生效。
- **下载与转码**：AAC 256k 为 P1 占位（设置可选，请求返回暂未支持）；不内置 FFmpeg；单曲下载暂无独立入口（详情页「下载全部」）；下载默认不自动加入本地曲库（`add_to_library = false`；开启后下载成功会把下载目录并入曲库 roots 并触发重扫）。
- **混排队列**：`[playback] mix_queue` 写回配置后提示「重启会话后生效」（守护进程在会话启动时读取）。
- **系统集成**：系统 Now Playing / 媒体键未实现（`[integration]` 预留）；`notifications` 仅预留。
- **音频**：`crossfade_ms > 0` 未实现，启动/更新时告警并回退无缝（gapless）；无损 / Hi-Res 仅表示解码质量，不是独占 bit-perfect 输出；输出采样率 `auto` 时可能按设备重采样。
- **均衡器**：仅在 `s` 设置页（播放分区）调整，无快捷键/菜单/CLI 入口；默认关闭，关闭或全 0 dB 且前级 0 时位级旁路，开启后不再是 bit-perfect；10 段 RBJ 双二阶（Q≈1.4）+ 前级线性增益，超 Nyquist 频段自动跳过；DSP 只处理立体声 L/R，仍保留 ReplayGain→EQ→音量/暂停淡出→硬限幅顺序；实时回调无锁/无分配，参数切换按版本立即重算系数并重置滤波状态，**未做系数平滑/软限幅，快速大幅调参可能有轻微瞬态，防削波请降低前级增益**；内置预设曲线含 0.5 dB 中间值，滑条以 1 dB 步进显示与调整（首次步进会吸附到整数 dB）；窄屏（80×24/46×12）预设 chips 会截断，靠后的预设（如 Custom）用 `h`/`l` 仍可切换但鼠标不可点；真实 CoreAudio 听感与性能未手测。
- **图形与背景**：`kitty_z = "auto"` 的终端白名单目前为空（按 `off` 处理），负 z 封面零重传与双背景需显式 `kitty_z = "on"`（设置里选背景预设 / 槽图 / 背景库 / 上传 / 预览调参会自动开启）；非 Kitty / Blocks / iTerm2 下不画背景并提示（仅背景预览在非 Kitty 下只显示纯 `bg.base` + 底部提示）；自定义图缺失时回退到主题显式图 / 该槽预设并提示一次；首次生成预设或尺寸 / 主题 / 参数变化时同步转码，超大图可能有短暂停顿。
- **交互**：终端不上报无按键移动，因此没有 hover 悬停高亮；最小可用 46×12，窄窗可能截断部分标签（可滚动操作）；mini yazi 上传面板在 XS 档仅显示少量列表行且无预览栏（键盘仍可完整操作）；mini yazi 预览失败按文件版本记忆一次（修复但 size/mtime 不变时不会自动重试）；`picker_preview` 依赖运行期单元格像素尺寸不变（尺寸重探时需重建）；背景预设不可调整位置 / 缩放 / 适应（仅自定义图可调，预设可调 dim/明暗）。
- **在线遗留项**：`timeout_secs` 配置化 / Cargo feature 裁剪尚未完成；`status --json` 暂无 provider / 来源 / 音质字段（仅 `buffering` 等）；推荐歌单/每日推荐/私人漫游/歌单封面缩略图/在线收藏（`likelist`、`song_like`）真实接口未联调，歌单封面缓存清理与在途请求存在极小竞态（清缓存后旧回调解码失败会记 failed，刷新列表/`R` 可重试）。
- **平台范围**：Spotify / Apple Music / YouTube Music 等商业海外平台不做；后续只计划非 DRM 自有源（Subsonic/Navidrome、Jellyfin/Emby、WebDAV、网络电台）。
- `--selftest` 及旧版兼容代码仍保留；`--render` 渲染新版 TUI 离屏文本。

## 反馈与贡献

欢迎通过 GitHub 的 [Issues](https://github.com/masakiyuizzz/ymp/issues) 报告问题，或通过 [Pull Requests](https://github.com/masakiyuizzz/ymp/pulls) 提交改进。涉及终端/图形问题时附上 `ymp --probe --json` 输出与终端类型会更有帮助；涉及在线问题时请**不要**附带 Cookie、密码、验证码或二维码内容。

## 文档与许可

- [技术文档](docs/zh-CN/technical.md)：协议 v2、在线服务、缓存与下载、音频管线、歌词解析、图形与双背景、TUI 架构、测试与未验证项
- [版权与许可声明](docs/zh-CN/license.md)：MIT + NO CLAUDE License（MITNC-1.0）
- [English README](README_en-US.md)
