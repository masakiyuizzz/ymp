# ymp 技术文档

[返回中文 README](../../README.md) · [English Technical Documentation](../en-US/technical.md) · [版权与许可声明](license.md)

> 适用版本：ymp 0.0.3（macOS 13+，Rust 1.95+）

## 1. 概览

ymp 使用 Rust 编写（`edition = "2021"`，`rust-version = "1.95"`），界面基于 ratatui 0.29 与 crossterm 0.28，运行形态是「后台会话守护进程 + 可脱离/重连的 TUI 客户端」。主要依赖：Symphonia（解码）、cpal/CoreAudio（输出）、lofty（标签/歌词/ReplayGain 标签）、rustfft（频谱分析）、image（封面/背景/预设渲染与 PNG 编码）、qrcode 0.14（二维码矩阵）、serde/serde_json、toml_edit（保注释配置写回）；在线网络层使用 CRIA（`cria-api` 0.1.2，MIT）与 compio 0.19（独立 worker 线程）。不依赖 FFmpeg 或外部播放器。

设计目标：本地优先，v0.0.3 起提供可选网易云在线源（默认关闭、按需加载，失败不影响本地）；后台持续播放；音频回调无锁无分配；Kitty 图形优先并做好回退；配置集中到 `~/.config/ym/ymp/`；TUI「云幕 II」以首页封面馆 + 全宽走带 + 三形态弹层为骨架；鼠标与键盘都能完整操作；仅适配 macOS。

## 2. 模块结构

```text
src/main.rs            入口路由：--daemon-internal / 信息类 / CLI 控制 / 裸 UI / --render / --selftest
src/cli.rs             CLI 解析、精简子命令、彩色帮助/版本/错误、探针输出
src/config.rs          Config 模型/默认值/校验、路径规则、旧配置迁移、保注释写回 helper（write_setting_to_paths 等）
src/i18n.rs            界面语言 Lang 与基础文案选择
src/theme.rs           35 token 主题、4 套内置配色（默认 paper）、主题 TOML 解析、背景图配置/写回
src/term.rs            非阻塞终端探测（kitty/iTerm2/背景/单元格/tmux/ssh）
src/guide.rs           终端安装引导数据与一次性状态
src/graphics.rs        CoverTarget/sync 状态机、Kitty/iTerm2/blocks 后端、封面缓存/请求代次、负 z 支持
src/backend.rs         RealSessionBackend：串起 AudioEngine、曲库扫描/索引、事件桥与频谱泵
src/core/              纯逻辑：track / track_source / mode / history / queue / rng / view / library / index / cover_probe / playlist / lyrics
src/audio/             ring / shared / render / worker / decoder / resampler / dsp / eq / replaygain / alac / output / engine / compat
src/online/            网易云在线服务（独立线程内 compio + cria::ApiClient）
  mod.rs               OnlineService 线程、Command/Response/Event、generation/取消、登录/目录/音频/歌词/封面/缓存/收藏与喜欢命令（LikedSongs/SetSongLike）
  client.rs            CRIA 适配：登录、搜索、歌单、专辑、艺术家、推荐歌单（personalized）、每日推荐（recommend_songs_v1→recommend_songs 降级）、私人漫游（personal_fm）、音频 URL、歌词、曲目封面与歌单封面（covers/playlists/）、收藏列表与歌曲喜欢（likelist / song_like）
  parse.rs             响应解析：登录形态、目录、推荐歌单/每日推荐/私人漫游兼容 JSON 形状、liked 列表兼容解析（parse_liked_ids，兼容 ids/data.ids/data 数组/裸数组、数字或数字字符串、过滤 <=0 并去重升序）、账号/VIP 提示、远程消息清洗、URL 脱敏
  quality.rs           音频响应解析：实际 level/type/br/size、降级判定、格式白名单与加密格式拒绝
  cache.rs             缓存/下载布局、原子 .part→rename、孤儿清理、容量/天数驱逐与保护、歌词/封面存储
  auth.rs              auth.json（0600/目录 0700、原子写、Debug 脱敏、严格解析不回声）
  types.rs             Quality（5 基础 + 5 特殊）、OnlineTrack、OnlineSettings/OnlinePaths、ProviderError 等
  tests.rs             在线单元测试（本地 fake / 无真实网络；含推荐/每日/漫游解析、歌单封面缓存与清理）
src/daemon/
  protocol.rs          PROTOCOL_VERSION = 2、握手、RPC 命令/结果/事件、StatusSnapshot/LibraryView/Spectrum、在线 DTO/SecretString（含 OnlineLikedSongsDto/OnlineSongLikeDto）、online_liked_songs/online_set_song_like、EqualizerDto/set_equalizer
  backend.rs           SessionBackend trait 与 BackendCommand/BackendEvent
  actor.rs             会话 actor：队列、播放状态、快照去抖、错误跳曲保护、在线解析/缓存/预取/保护集合、在线 RPC 超时、均衡器命令校验并转发 BackendCommand::SetEqualizer（不写配置）
  online.rs            OnlineHost：配置映射、懒启动 worker、异步 RPC 桥接（含 liked 列表 / 歌曲喜欢）、回退策略、本地缓存清理与保护
  server.rs            会话 Unix socket 服务、单实例 flock、权限、广播、会话列表
  client.rs            SessionClient（hello/request/status/library/事件/频谱；ONLINE_TRANSFER_TIMEOUT = 300s；online_recommend_playlists/online_daily_songs/online_personal_fm/online_playlist_cover/online_liked_songs/online_set_song_like（超时归 60s）；set_equalizer）
  runtime.rs           --daemon-internal、拉起/重连守护进程、setsid 与信号
  snapshot.rs          会话快照原子读写/损坏容错
  spectrum.rs          守护进程侧频谱分析器（FFT→对数频段）
  playlist.rs          会话侧播放列表操作
  tests.rs             49 个守护进程/协议/在线宿主测试
src/tui/
  mod.rs / app.rs      TUI 入口、事件循环、daemon 客户端、键鼠路由、层栈动作、设置写回、背景集成、在线 worker 调度
  layout.rs            云幕 II 响应式断点（L/M/S/C/XS/过小）与几何
  model.rs             客户端状态：来源、馆藏、下钻、过滤、队列、歌词模式、舞台、浮层/层栈、设置状态
  actions.rs           动作分发与 RPC 调用
  input.rs             键名候选解析（space/修饰键/大小写）
  overlay.rs / help.rs / palette.rs   浮层栈（整窗页/模态/sheet）、帮助整页、命令面板
  file_picker.rs       yazi 风格文件/文件夹树选择器（状态/读取/过滤/预览/命中）；上传背景图时复用为设置内 mini yazi 面板（`mini_geometry` / `hit_mini` / `preview_image_rect` 提供独立于完整选择器的预览栏几何与命中）
  settings.rs          设置 7 分区行模型、选项与 SettingsCommand 持久化；歌词分区 7 行（逐字歌词、翻译、字号、歌词偏移、跟随歌词、帧率分频、显示歌词；字号 small/medium/large 写回 lyrics.font_size，歌词选项 sheet 与设置页共用 7 行顺序）；`RowKind::Slider` / `SliderDef` 8 条外观滑条（变暗/缩放/X/Y 正常+舞台）、播放音量滑条与均衡器（播放分区 21 行：开关/9 预设/前级/10 段频段，±1 dB 步进，`SettingsCommand::Equalizer`）；背景库 / mini 上传 / 命名 / 重命名 / 删除确认 / 仅背景预览状态机；外观进度条实时预览
  picker_preview.rs    mini yazi 图片预览引擎：Kitty z=0 独立图层、异步解码/PNG、8 张缩略图 LRU、自有 image id（base+0x9000）、非 Kitty 零输出
  mini_cover.rs        底部走带迷你封面 Kitty 图层：复用 CoverCache/load_cover_result、异步代次、零重传、自有 image id（base+0xA000）
  home_art.rs          首页高清 tile 图层（Kitty z=0）：HomeArtEngine 固定 image id = session_id_base()+0xB000+slot、最多 16 tile；Clef 直接上传内嵌 512×512 PNG，Cover 由独立线程异步读取本地 covers/playlists/ 封面、按 tile 像素尺寸最长边 ≤512 缩放并 PNG 编码、缓存 16 张、过期结果丢弃、失败删旧图并按版本只报一次、绝不发 d=A、退出 clear_own；仅 Kitty 生效，非 Kitty/非首页零输出
  background.rs        背景图转码缓存、fit/scale/position/dim、Kitty 独立图层、预设背景 spec
  backdrop.rs          双背景规划：正常/舞台槽、自定义槽图优先、预设+dim+主题指纹/自定义指纹缓存键、预览槽
  bg_presets.rs        程序化双背景预设（yun/shan/xing/spot/aurora/star）确定性渲染、PNG 缓存、None 回退
  cover.rs             封面前端引擎：异步加载、代次、缓存、按目标同步与遮挡策略
  clef_icon.rs         内嵌 alto-clef 图标：用户 SVG 经 rsvg-convert 生成的 512×512 PNG 以 include_bytes! 内嵌并暴露 clef_png_512()（供 Kitty 首页高清 tile 直接上传）；保留原 32×32 RGBA 面积平均采样半块绘制 draw_clef_icon（Truecolor/ANSI256/ANSI16/NO_COLOR 回退，用于本地专辑/文件夹/艺术家 tile、舞台无封面、底部迷你封面占位与在线歌单封面缺省）
  online.rs            在线界面状态：outbox/pending、QR 精确 1:1 高对比编码与 1.4s 轮询、短信 60s 冷却、推荐歌单/每日推荐/私人漫游/我的歌单/搜索/详情、歌单封面路径与 24×24 RGB 缩略图、liked 集合与乐观 pending（liked_ids/liked_loading/liked_loaded/song_like_pending）、下载队列、错误模态
  worker.rs            UI 在线后台 worker 线程（双通道 Interactive/Transfer、独立 ctl 连接、逐请求超时、只读/幂等请求可重放一次；新推荐/每日/漫游/歌单封面读命令及只读 OnlineLikedSongs 加入 replay_safe，SetSongLike 不自动重放）
  spectrum.rs          8 种频谱样式绘制、峰值/镜像/相位、客户端平滑衰减
  draw/*               header/list/stage/queue/footer/overlays/settings/file_picker/pages/online 绘制；list.rs 本地/在线歌单方形封面网格（`PlaylistGrid` / `playlist_grid`）、推荐歌单网格与真实缩略图、每日/漫游门禁面板、在线卡片新文案、`home_art_tiles(model, layout)` 首页可见 tile 几何（folder/album/artist Clef；在线歌单封面路径未失败 Cover 否则 Clef；跳过每日/漫游/本地歌单网格/曲目行）；queue.rs 右侧 sheet 遮罩（`sheet_scrim`）、7 行歌词选项 sheet 滚动与 `lyrics_option_row_at` 点击映射；footer.rs 可见音量滑条（`volume_bar_rect`/`pub(crate) fn draw_volume_widget`，被舞台复用）与谱号占位；settings.rs 滑条绘制、播放分区行预留与均衡器行渲染、歌词字号 chips；stage.rs 无封面用谱号占位、单栏歌词 + 信息块控件（`StageHit`/`hits`）
  style.rs / strings.rs / text.rs / anim.rs  主题调色板、字形档、双语文案（含 7 档问候）、宽度工具、动效
  tests.rs             72 个 TUI 状态/渲染/交互测试
src/app.rs, ui.rs, model.rs, scan.rs, spectrum.rs, selftest.rs   旧版 0.0.1 UI 与 --selftest 兼容代码
```

## 3. 会话守护进程与协议 v2

- 每个会话名（`[A-Za-z0-9._-]{1,64}`，默认 `default`）对应一个守护进程、一个 Unix socket（`~/.local/state/ym/ymp/run/<name>.sock`，路径过长时回退 `/tmp/ym-<uid>/ymp/`）、一个单实例 `flock` 与一个快照文件 `sessions/<name>.json`；运行目录 0700、socket 0600。
- 守护进程不持有终端 fd；`SIGTERM` 优雅保存后退出，`SIGINT`/`SIGHUP` 忽略；UI 关闭不会停止播放。`session.background=true` 时无 UI 且非 playing 持续超过 `idle_exit_secs`（0 表示永不）自动退出并保存。
- 协议基于 Unix socket 的 JSON Lines，每条消息带协议版本。v0.0.3 将 `PROTOCOL_VERSION` 升为 **2**：
  - 客户端：`{"type":"hello","v":2,"protocol":2,"app_version":"0.0.3","role":"ui"|"ctl"}`
  - 服务端：`hello_ok` 或 `hello_error`；`v`/`protocol` 不是 2（包括旧 v1）会被明确拒绝，不杀旧会话。
- 请求：`{"type":"request","v":2,"id":N,"cmd":"...",...}`。
- 基础 RPC：`status`、`play`、`pause`、`toggle`、`stop`、`next`、`prev`、`seek`、`volume`、`mute`、`mode`、`repeat`、`queue`（list/add/next/remove/move/clear/play）、`playlist`（list/show/save/play/remove）、`library`、`set_library_roots`、`sessions`、`quit` 等（CLI 仅暴露常用子集，TUI 使用完整能力）。
- **均衡器 RPC**（本地快命令，不走异步在线路径）：`set_equalizer { equalizer: EqualizerDto { enabled, preset, preamp_db, bands_db: [f32;10] } }` → `RpcResult::Equalizer(EqualizerDto)`（回显规范化快照）；daemon 校验 preset 枚举、preamp/每段必须有限且在 -12.0..=12.0，否则 `invalid_argument` 且不发送 BackendCommand；成功则发送 `BackendCommand::SetEqualizer(EqualizerSettings)` → `RealSessionBackend` 调 `AudioEngine::set_equalizer`（即时无锁发布，不写 `config.toml`、不广播 status）；`SessionClient::set_equalizer(&EqualizerDto)` 封装调用（10s 默认超时）。
- 新增在线 RPC（`serde` snake_case）：`online_status`、`online_auth_state`、`online_set_enabled`、`online_set_quality`、`online_set_prefs`（缓存上限/保留天数/启动清孤儿/下一首预取/下载入库的运行时更新，`Option` 字段只更新给定项，返回 `OnlineStatus`）、`online_refresh_account`、`online_logout`、`online_login_qr_start`、`online_login_qr_poll`、`online_login_qr_cancel`、`online_login_email`、`online_login_phone_send_code`、`online_login_phone_submit`、`online_login_cookie`、`online_search`、`online_user_playlists`、`online_playlist_detail`、`online_playlist_tracks`、`online_album`、`online_artist`、`online_artist_songs`、`online_artist_albums`、**`online_recommend_playlists { limit }`、`online_daily_songs { refresh }`、`online_personal_fm`、`online_playlist_cover { playlist_id, url, refresh }`**、`online_play`、`online_resolve_audio`、`online_cache_audio`、`online_download_audio`、`online_lyrics`、`online_cover`、`online_cleanup_cache`、`online_clear_cache`、`online_clear_downloads`（需要 `confirm=true`）。
- **在线收藏/喜欢 RPC**：`online_liked_songs` → `OnlineLikedSongsDto { ids }`（当前登录用户喜欢的歌曲 id 列表）；`online_set_song_like { track_id, like }` → `OnlineSongLikeDto { track_id, liked }`（snake_case）；actor/OnlineHost 异步接线，非法 `track_id`（<=0）在本地返回 `invalid_argument`；`SessionClient::online_liked_songs()` / `online_set_song_like(track_id, like)` 超时归 60s。
- 事件广播：基础 `status`（含 `buffering`）、`queue`、`library_updated`（仅 UI 角色，轻量摘要，UI 再拉完整 `library()`）、`notice`（kind/message）、`shutdown`、`spectrum`（`bands: [f32; spectrum_bands]`，0..1，低频在前）；在线新增：
  - `online_progress`：解析地址 → 下载 → 收尾 → 完成（节流）的缓存/下载进度；
  - `online_auth_changed`：登录/登出/过期/启用变化后的认证快照；
  - `online_notice`：结构化在线错误/提示（含配置写回失败的 `config_write_failed`）。
- 敏感信息：登录命令中的密码、验证码、Cookie、QR key 使用 `SecretString`（`Debug` 输出脱敏；不写日志、不进快照/status/probe）；已签名 CDN URL 不经 `online_resolve_audio` 的 RPC 结果外传；远程错误消息清洗 URL 与控制字符。
- `StatusSnapshot` / `status --json` 保持既有字段兼容（含 `buffering`），**暂未新增** provider / 来源 / 音质字段；在线信息通过 `online_status`、`online_auth_state` 单独获取。
- 会话 actor 负责播放状态、队列、快照保存与后端事件：自然播完推进、`repeat` 语义、本地曲目错误自动跳下一首、连续失败达到队列长度时停止并保留错误（输出设备错误不跳歌）；状态快照原子写（去抖 150ms + 定时 `autosave_secs` + 退出必写）。v0.0.3 新增：
  - **在线播放链路**：`online_play` 把远程 DTO 转成 `Track`（`path = online://netease/song/<id>`）入队（replace / next / append）；播放远程曲时 actor 负责解析地址 → 完整缓存 → 通知音频引擎加载并同步音质；下一首预取；缓存命中不再请求；离线/解析失败时按需回退基础档并广播 `downgraded` 通知；**远程错误不自动跳歌**，队列项保留并广播结构化错误，等待重试或手动下一首。
  - **异步在线 RPC**：actor 注册 pending 并把在线 `Command` 交给 `OnlineHost` worker，收到 `Event::Response` 后再回复原客户端，不阻塞 actor 循环、音频与其他客户端；短请求 deadline 20s（`ONLINE_RPC_TIMEOUT`，测试下 300ms），缓存/下载/清理等长请求 300s（`ONLINE_RPC_LONG_TIMEOUT`，进度事件会续期）；超时返回结构化错误。客户端侧在线传输超时 `ONLINE_TRANSFER_TIMEOUT = 300s`。
  - **清理保护**：`online_cleanup_cache` / `online_clear_cache` / `online_clear_downloads` 会传入保护集合——当前曲、下一首、待解析当前项、预取项（`online_protected_track_ids`），以及进行中下载的专辑目录（`online_pending_download_dirs`）。
  - **远程播放列表**：`playlist` 的保存/加载保留 `online://` 路径（M3U8 兼容）；离线恢复时未缓存的远程项不丢项、不阻塞本地播放与播放。
- OnlineHost（`src/daemon/online.rs`）生命周期与配置映射：
  - 每个会话持有廉价 `OnlineHost`（无线程、无网络）。默认 `providers.netease.enabled = false` 时永不创建 worker，`online_status.worker_started = false`、`requests_sent = 0`，无任何在线请求。
  - 非强制在线操作（目录/音频/歌词/封面/刷新/解析/预取）仅在 `enabled == true` 时创建 worker；未登录的公开匿名浏览无需凭据文件，受限操作由 worker 返回 `NotAuthenticated` / `EmptyUrl{LoginRequired}` 等；显式登录命令（`online_login_*`）即使 `enabled=false` 也可为用户点击登录而启动 worker，但不会自动发请求。
  - `online_status`、`online_auth_state`、配置写回、缓存命中的 `online_cache_audio` / `online_lyrics` / `online_cover`，以及 worker 未运行时的本地缓存清理都不启动 worker；daemon 关闭或登出会停止 worker。
  - 配置映射：`providers.netease.enabled` → `OnlineSettings.enabled`（登录/登出写回）；`quality` → `OnlineSettings.quality`（10 档 1:1）；`cache.directory / max_size_mb / max_age_days / clean_on_startup`；`download.directory / transcode`（`aac` 仍为占位）；`OnlineSettings.timeout_secs = 15` 固定（暂无配置键）；`<config_root>/providers/netease/auth.json` → `OnlinePaths.auth_path`。目录去空白，空串回退默认（`~/Music/ymp/cache` / `~/Music/ymp/downloads`），`~/` 展开、相对路径按 daemon cwd 解析并转绝对。
  - 配置写回失败不回滚内存状态：保留新值并广播 `online_notice`（`config_write_failed`）与普通 notice。
  - 兼容回退：在线 worker/provider 失败不影响本地曲库、播放、歌词与设置。
- 真实后端 `RealSessionBackend`：本地侧保持不变（`AudioEngine` + 曲库扫描/索引 + 事件桥 + 频谱泵；仅至少一个 UI 连接且正在播放时计算频谱）。

## 4. 音频引擎

### 数据流

```text
解码 worker（按需加载/预载下一曲/seek 复用 decoder）
  Symphonia 解码 / 原生 AudioToolbox 解码 ALAC（在线无损/Hi-Res 通常为 FLAC）
  → 立体声 f32（多声道下混、单声道复制）
  → 必要时窗口 sinc 重采样
  → ReplayGain（每曲增益/限幅）
  → SPSC PCM ring（约 decode_ahead_ms 预读）
输出回调（cpal/CoreAudio，无锁、无分配、无 I/O）
  → ReplayGain 增益 → 10 段均衡器（RBJ peaking Q≈1.4 + 前级线性增益；bypass 位级透传）
  → 音量曲线/25ms 平滑/暂停淡出/硬限幅/采样格式转换
  → 写输出 + 写 lock-free tap ring
  → 更新可听时间线、位置、结束/欠载事件
```

- 旧版线性重采样与回调内互斥锁全部移除；ring/tap 为自实现无锁结构（无新增外部依赖）。
- **无缝播放**：当前曲剩余不足预载窗口时 worker 预解码下一首并接在 ring 后；同采样率样本连续（0 静音帧）。gapless 关闭时每曲按新采样率重建输出流并自动续播。
- **结束判定**：可听位置按设备时间线 `min(consumed, rendered_since_origin - latency)` 计算；暂停冻结；欠载静音推进设备时间但不计入已播帧；曲线结束事件在真实播放完毕后发出，避免提前切歌；`repeat=one` 由会话层处理。
- **Seek**：worker 复用已打开 decoder 做精确 seek 并 flush ring/重采样器，快速连续 seek 由 generation 丢弃旧请求，确认最后一次目标；暂停中 seek 保持暂停；worker 完成前不阻塞引擎/UI。
- **重采样**：固定相位窗函数 sinc（high/medium 两档，Blackman-Harris 窗、相位表线性插值），补偿群延迟并在曲末 flush 精确帧数；仅在源采样率与输出不一致时使用。
- **音量与 ReplayGain**：`volume_curve = perceptual`（默认 `(v/100)^3`）或 `linear`，一阶平滑时间常数约 25ms 并按输出采样率归一；`replaygain = off|track|album` + preamp + clipping 保护，换曲用约 20ms 斜坡。
- **均衡器（`src/audio/eq.rs`）**：`[audio]` 配置键 `equalizer_enabled`（默认 false）、`equalizer_preset`（flat|pop|rock|jazz|classical|bass|treble|vocal|custom，默认 flat）、`equalizer_preamp_db`（-12.0..=12.0，默认 0.0）与 10 个 `equalizer_band_{31,62,125,250,500,1000,2000,4000,8000,16000}`（dB，-12.0..=12.0，默认 0.0）；`EQ_BANDS_HZ`/`EQ_BAND_KEYS`/`EQ_GAIN_MIN_DB`/`EQ_GAIN_MAX_DB`、`EqualizerPreset`、`preset_bands()`（8 组内置曲线，custom=None）、`detect_preset()`（±1e-3 匹配）、`EqualizerSettings { enabled, preset, preamp_db, bands_db }`（`from_config`/`is_bypass`/`detected_preset`）。DSP 为 10 段级联双二阶（RBJ peaking，每声道 10 个滤波器状态；`BiquadCoeffs`/`biquad_coeffs`/`response_db`/`BiquadState`/`Equalizer::configure/process_stereo/reset_state`），非有限值保留 0 dB、越界 clamp、`enabled=false` 或全 0 dB 且 preamp=0 时真正 bypass（位级一致、不触碰状态）、0 dB 频段跳过、频点 ≥ Nyquist 跳过；无锁实时更新：`Shared` 新增 `eq_version: AtomicU64`、`eq_enabled: AtomicBool`、`eq_preamp_bits: AtomicU32`、`eq_band_bits: [AtomicU32;10]` 与 `publish_equalizer/load_equalizer`，`RenderCore::new` 签名不变、`fill` 每缓冲读一次版本，变化才读取原子参数并 `eq.configure(settings, rate)`，`reset_epoch` 重置滤波器状态；`EngineSettings` 新增 `equalizer: EqualizerSettings`，启动前发布初始值，`AudioEngine::set_equalizer(&EqualizerSettings)` / `apply_config(&Config)` / `update_settings` 即时发布不重建输出流；`AudioCommand::SetEqualizer` 内部命令；默认配置关闭时音频路径与旧版逐样本一致。
- **下混**：单声道复制；Symphonia 按声道布局，原生路径按位置矩阵（FL/FR 1.0、FC/环绕 -3dB、LFE 丢弃）下混到立体声。
- **设备与采样率**：列出/选择输出设备（名或 UID），缺失回退默认并提示；每秒检测默认设备变化并重建流续播；`sample_rate = auto` 优先用设备支持的源采样率，否则选默认/最近率并重采样，固定率则强制重采样。`output_buffer_ms` 超出设备支持范围时静默 clamp 到合法范围（异常范围回退默认缓冲），仅 `YMP_DEBUG=1` 写调试日志。
- **格式**：Symphonia 处理 mp3/flac/m4a(AAC)/wav/aiff/ogg/opus 等；ALAC 通过 macOS AudioToolbox ExtAudioFile 解码（并保留 Symphonia ALAC 兜底）；本机 macOS 26 的 Opus 由 AudioToolbox 解码，旧版系统可能不支持。解码失败发 Error 事件，本地会话层提示并自动跳下一首。
- **在线无损 / Hi-Res**：`lossless` / `hires` 通常返回 FLAC（16/44.1、24/96 等），由 Symphonia 解码并走同一管线，支持 seek、gapless 与预取；`sample_rate = auto` 可能按设备重采样（**无损解码不等于独占 bit-perfect 输出**）。其他返回格式按实际类型交给引擎；特殊档位（jyeffect/vivid/sky/dolby/jymaster）不支持解码时提示并回退。
- **限制**：`crossfade_ms > 0` 未实现，启动/更新时告警回退 gapless；真实听感、设备热插拔与延迟精度仍建议真机验证。

## 5. 在线音乐 · 网易云（`src/online` + `src/daemon/online.rs`）

### 曲目身份与队列

- `src/core/track_source.rs`：`Track` 结构保持单 `path` 字段不变；远程曲目以保留 URI `online://<provider>/<kind>/<id>`（如 `online://netease/song/12345`）存入 `path`。本地扫描永不生成该前缀；队列、历史、快照、播放列表把 URI 当普通路径字符串对待，daemon 通过 OnlineHost/缓存解析。`TrackSource::Local/Remote`、`source_of_path`、`netease_song_id` 为纯函数。好处：不改 `Track` 与既有 DTO 字段，旧本地快照/协议兼容。
- 队列混排由 `[playback] mix_queue` 控制（默认 true：本地 + 在线混排；false：仅本地）；修改写回后提示「重启会话后生效」（daemon 在会话启动时读取）。

### 线程模型与取消

- `OnlineService::start` 启动单独线程 `ymp-online`，在线程内构建线程局部 `compio` runtime 与 `cria::ApiClient`（`!Send`，不离开该线程），运行异步命令循环。
- 请求带调用方可见的 `request_id` 与 `generation`；多数网络命令作为独立 compio task 并发执行，慢请求不阻塞认证或其他命令；结果/进度/认证变化通过 `Event` 返回。
- `bump_generation` / `set_generation` 取消指定范围内的在途任务并丢弃迟到响应（如预取目标或视图变化）；`cancel_request` 取消单个请求并返回 `Cancelled`；认证/生命周期命令不受 generation 限制但仍可显式取消。退出/登出调用 `Shutdown`。

### 认证与凭据

- **二维码**：`qrcode` 0.14 生成矩阵，UI 用 ANSI 半块逐模块 1:1 绘制：`QrGrid` → `qr_exact_size` / `qr_render_rows_exact`（每字符上下两模块，`▀`/`▄`/`█` 与前景/背景严格对应，绝不缩放、重采样或裁剪），上下各加静区（优先 4 模块，80×24 紧凑布局用 2 模块折中）。颜色固定高对比 `QR_DARK_RGB = (16,16,16)` / `QR_LIGHT_RGB = (246,246,246)`，按终端色深映射到 Truecolor / ANSI256 / ANSI16（不随主题变暗或反色；`NO_COLOR` 不注入颜色）；`draw/online.rs` 根据可用空间选择 `LoginChrome::{Full,Dense,Compact,Tight}`（收窄标题/标签/留白），空间不足时不画残缺 QR，改为中英双语提示（放大窗口或改用邮箱 / 短信 / Cookie）；二维码只在 WaitingScan / WaitingConfirm / Expired / Done 绘制（Idle/Loading/Error 不画过期矩阵）。UI 约 1.4s 轮询一次（800/801/802/803 → 等待/已扫/已确认/过期），支持 `r` 刷新、`Esc` 取消与 `online_login_qr_cancel` 清理挂起 key；QR key/URL 不写日志。
- **邮箱 + 密码**：`online_login_email`；掩码输入；错误码映射为「账号或密码错误」等提示。
- **手机号 + 短信验证码**：`online_login_phone_send_code`（60s 冷却）+ `online_login_phone_submit`；验证码不写日志。
- **Cookie 导入**：`online_login_cookie`；仅接受 `https` 网易域名，先校验 `login_status` 成功才保存，错误不回显内容。
- **凭据文件** `~/.config/ym/ymp/providers/netease/auth.json`（`<config_root>/providers/netease/auth.json`）：`version / cookie / device_id / account / updated_at_ms`；原子写（私有临时文件 → fsync → rename）；文件 0600、所在目录 0700；`AuthFile` 的 `Debug` 脱敏 cookie/device_id；解析错误不回显内容；外部修改按 mtime 重载；登出删除凭据、清空内存、写回 `providers.netease.enabled = false` 并停止 worker。
- **账号摘要 / 会员提示**：来自登录响应与 `online_refresh_account`；登录过期通过 `online_auth_changed` 与在线页面就地提示，不自动弹登录、不阻塞本地。

### 目录与浏览

- `online_search`（歌曲/专辑/艺术家/歌单，分页，默认 limit 30，回车提交、generation 取消、滚动到底加载更多）；`online_user_playlists`（分页）；`online_playlist_detail` + `online_playlist_tracks`；`online_album`；`online_artist` + `online_artist_songs` + `online_artist_albums`。
- 首页在线 tab 全部接入：`推荐歌单` 用 CRIA `personalized`（`/api/personalized/playlist`，weapi，limit 默认 30/上限 100）→ `Command::RecommendedPlaylists { limit }`，游客可浏览，网格显示真实封面缩略图，`Enter` 打开歌单详情；`每日推荐` 用 `recommend_songs_v1`（`/api/v3/discovery/recommend/songs`，xeapi；`ProtocolError{code:None}` 时降级 `recommend_songs` weapi 一次）→ `Command::DailySongs` → `Page<OnlineTrack>`，需登录（未登录直接 `NotAuthenticated` → RPC `online_auth`，不联网），解析兼容 `data.dailySongs`/`dailySongs`/`data.songs`/`data.recommend`/`recommend`/`songs`/`data` 数组；`私人漫游` 用 `personal_fm`（`/api/v1/radio/get`，weapi）→ `Command::PersonalFm` → `Page<OnlineTrack>`，需登录，解析优先 `data` 数组并兼容 `data.songs`/`songs`/`recommend`/`result`，空数组返回空页；`我的歌单` 保持 `online_user_playlists`；`专辑` / `艺术家` 打开对应范围在线搜索。新 RPC：`online_recommend_playlists { limit }`、`online_daily_songs { refresh }`（refresh 暂被忽略）、`online_personal_fm`、`online_playlist_cover { playlist_id, url, refresh }` → `OnlinePlaylistCoverDto { playlist_id, path, file_type, size, cache_hit }`；daemon 客户端读超时归 60s；未登录/禁用错误沿用 `online_auth`/`online_disabled`。
- **歌单封面抓取与缓存**：`Command::FetchPlaylistCover { playlist_id, url, refresh }` → `Response::PlaylistCover(PlaylistCover)`；daemon `online_playlist_cover` 命中本地缓存时同步返回（不启动 worker），否则校验 URL（`validate_stream_url`/`media_cookie_for_url`）→ `fetch_small_bytes`（≤16 MiB，带 Content-Type）→ `infer_image_ext`（魔数 → Content-Type → URL 路径后缀，忽略 `?param=`）→ 原子写 `cache/netease/covers/playlists/<id>.<ext>`（替换旧扩展名变体）；`cache.rs` 新增 `playlist_covers_dir/playlist_cover_path/find_playlist_cover/store_playlist_cover`；缓存统计/容量与天数淘汰/清理/孤儿清理均纳入 `covers/playlists/`（数字文件名 stem 与普通封面共用 `protected_tracks` 保守保护），读/写失败不留半文件；`Command::FetchPlaylistCover { refresh:false }` 去重键 `playlist_cover:<id>`，`Debug` URL 用 `redact_url` 脱敏。真实接口 JSON 形状与网络未验证；TUI 请求 URL 由 `thumbnail_cover_url` 设为 `param=512y512`（缓存路径仍为 `cache/netease/covers/playlists/<id>.<ext>`）。
- **在线收藏/喜欢（CRIA `likelist` / `song_like`）**：使用 CRIA 0.1.2 `likelist`（POST `/api/song/like/get`，参数 uid）与 `song_like`（POST `/api/song/like`，参数 id/uid/like="true"/"false"）。online 层新增 `Command::LikedSongs` → `Response::LikedSongs(Vec<i64>)`（`parse::parse_liked_ids` 兼容 `ids`/`data.ids`/`data` 数组/裸数组，数字或数字字符串，过滤 <=0 并去重升序）与 `Command::SetSongLike { track_id, like }` → `Response::SongLike { track_id, liked }`；两者在本地先检查 enabled/logged_in（未登录直接返回 `NotAuthenticated`，不联网；需先 resolve uid），Set 校验 `track_id > 0`，支持 token 取消检查，错误按现有 `ProviderError` 映射。真实接口响应形状/风控/加密未联调。

### 音质、格式与降级

- 10 档：`standard / higher / exhigh / lossless / hires` 基础五档常显；`jyeffect / vivid / sky / dolby / jymaster` 为特殊档位（实验性，仅在 API 获取/返回确认可用时动态展示）。**默认请求 `hires`**（与 `--print-default-config` 及 `OnlineSettings` 默认一致）。
- 请求档位按原样发送；解析响应 `data[0].level / type / br / size` 作为实际档位、格式、码率与大小（`data[0].url` 为空时映射为结构化原因：需登录 / VIP / 版权 / 地区等）。低于请求档位判定 `downgraded` 并提示，不静默改写偏好；旧响应缺 `level` 时仅按码率粗略推断基础档（>320k 保持未知）；不硬编码会员等级映射。额外检查免费试听片段（`freeTrialInfo`）并作为受限信号。
- 格式白名单 `SUPPORTED_FORMATS = [mp3, flac, m4a, aac, wav, ogg, opus]`；保留实际类型（不把未知类型强转 mp3）；`.ncm / kgm / qmc / mflac / enc / drm` 等加密/DRM 名称直接 `UnsupportedFormat`；音频魔数嗅探拒绝非音频负载。
- 缓存按请求档位分键（`audio/<id>/<quality>.<ext>`），`meta.json` 只存恢复元数据（不含 cookie / 签名 URL）；大小以 Content-Length 为准而非 API 的 size。

### 缓存与下载布局

```text
<providers.netease.cache.directory>（默认 ~/Music/ymp/cache）
  netease/
    audio/<track_id>/<quality>.<ext>   缓存音频（按请求档位分键）
    audio/<track_id>/meta.json         恢复元数据（不含 cookie / 签名 URL）
    covers/<track_id>.<ext>            封面缓存
    lyrics/<track_id>.json             原始歌词载荷 + 基本元数据
    tmp/.part.<pid>.<unique>           原子写入临时文件

<providers.netease.download.directory>（默认 ~/Music/ymp/downloads）
  netease/<artist>/<album>/<disc>-<track> <title>.<ext>
  netease/<artist>/<album>/cover.<ext>         可选封面 sidecar
  netease/<artist>/<album>/<same stem>.lrc     可选歌词 sidecar
  netease/.tmp/.part.<pid>.<unique>            原子下载临时文件
```

- 写入采用 `tmp/.part.<pid>.<unique>` → 原子 `rename`；启动清理孤儿 `.part`（按 pid 存活判断）；按 `max_age_days`（默认 30）与 `max_size_mb`（默认 2048 MiB）驱逐最旧缓存但跳过保护集合（当前曲、下一首、待解析、预取、进行中下载目录）；共享 `meta.json` 在最后一个档位被移除时才删除。
- 清理缓存不碰 `downloads/` 与本地曲库；清理下载需显式 `confirm=true` 且不碰本地曲库；清理/清空**不跟随 symlink**（`symlink_metadata` 判定）。空歌词不缓存也不从缓存返回。
- 下载仅针对未加密、可保存内容；`transcode = "original"`（默认）原样保留，`aac`（AAC 256k）为 P1 占位（请求返回 `NotImplemented`，不内置 FFmpeg）；`add_to_library = false` 默认不加入本地曲库，设为 `true` 时下载成功会把下载目录并入曲库 roots（保留原有 roots、去重/只加一次）、触发后端重扫且不打断播放队列；重名自动加编号后缀；VIP / 加密 / 不支持项跳过并说明原因；失败项可在 UI 重试。

### 错误模型与远程播放

- `ProviderError` 映射到协议错误码：`online_disabled`、`online_auth`、`online_offline`、`online_rate_limited`、`online_restricted`、`online_unsupported`、`online_storage`、`online_internal` 等，并带结构化字段（code/kind/message 等）；远程消息经清洗（去 URL/控制字符）后展示；UI 提供中英结构化提示与报错模态。
- 远程播放错误（版权 / VIP / 需登录 / 地区 / 无可用 URL / 解码不支持等）**不自动跳歌**：队列项保留，报错模态提供 `r` 重试 / `n` 下一首 / `Esc` 关闭；离线未缓存的远程项保留但标记不可用，不阻塞本地曲目。
- 遥测与日志：`online_status` 返回 `worker_started`、`requests_sent`、认证快照与缓存统计；`Command` 的 `Debug` 脱敏；日志不打印凭据、验证码、QR key 与签名 URL。

## 6. 歌词

- **本地歌词**：同目录同名 `.lrc`（不区分大小写）优先，其次内嵌歌词（Vorbis LYRICS / ID3 USLT / MP4 歌词）；解析多时间戳、`[offset:]`、增强 LRC（`<mm:ss.xx>` 词标签）、`lyrics.offset_ms` 叠加、CRLF/BOM、纯文本行与非 UTF-8 lossy；正值 offset 按常见 LRC 语义提前显示。本地歌词不发起网络请求。
- **在线歌词合并**（`core::lyrics::parse_online_lyrics`）：`lyric_new` 载荷含 `yrc / ytlrc / tlyric / lrc`；主歌词优先 YRC，否则 LRC。
  - YRC 支持两种编码：LRC 风格 `[start,dur](wordStart,wordDur,0)word...` 与逐行 JSON（行 `t` + 词项 `c`）；解析失败回退 LRC。
  - 翻译优先 `ytlrc`，否则 `tlyric`，按时间戳 ±120ms（`TRANSLATION_ALIGN_TOLERANCE_MS`）对齐主行；翻译行剥离合法的增强 LRC 词标签；普通括号内容保留（不当作词标签剥离）。
  - 缺词时间不伪造（回退整行显示 / 行进度）；offset 标签可来自主源或 LRC；增强 LRC 末尾开放词以行尾/下一行推导。
- **缓存**：`~/Music/ymp/cache/netease/lyrics/<id>.json`（原始载荷 + 基本元数据）；空歌词不缓存也不从缓存返回；离线可读；随缓存清理；下载写同名 `.lrc` sidecar。
- **渲染与配置**：`[lyrics] enabled / word_lyrics / translation / font_size / offset_ms / lyrics_follow / lyric_frame_divisor`（默认 on/on/medium/0/on/2）；`LyricFontSize` 枚举 small/medium/large 解析校验（`font_size` 仅接受 small|medium|large；默认 Medium），对应歌词条目间空行 0/1/2 行，终端无法改变字形像素大小，字号档位以行距/留白与可见行数呈现；保注释写回 helper `write_lyrics_font_size_to_paths`，默认配置模板含 `[lyrics] font_size = "medium"` 与中文注释。舞台逐字着色（已唱 AccentPrimary、当前词加粗并额外下划线、未唱 LyricsFuture）、当前行约 220ms 渐入、仅当前播放行加粗（逐字模式整行 bold；整行模式 LyricsCurrent bold；当前行译文 TextSecondary 不加粗）；按右栏高度动态计算可见上下行（不再使用固定 `SizeClass::lyric_window` 小窗口），铺满可用高度、当前行及翻译整体垂直居中；未选中行按距离淡出（距离 1 行 LyricsPast/LyricsFuture、距离 2 行 TextSecondary、距离 ≥3 或最外缘可见行 TextMuted + DIM）；长行按进度水平滚动、普通 LRC 整行扫光、`word_lyrics=false` 整行高亮；`y` 循环 逐字+翻译/逐字/整行/关闭 四态；暂停/seek 立即重算；空闲/暂停/无歌词不重绘。歌词选项 sheet 7 行（逐字歌词、翻译、字号、歌词偏移、跟随歌词、帧率分频、显示歌词），设置 › 歌词同步 7 行（含「字号 / Font size」chips）。

## 7. 图形、双背景、频谱与主题

### 封面状态机与 Kitty 负 z

- 每帧显式调用 `Graphics::sync(out, &CoverTarget, image)`（或 `sync_encoded`），包括 `CoverTarget::None`（无封面/隐藏/加载中/解码失败/窗口过小），不得只在封面可见时调用。
- `CoverKey` 包含内容标识 `CoverId`（内容哈希/来源标识）、目标列行/像素尺寸、位置、后端、`z` 与布局版本；key 不变零流量，变化时先精确删除自己的旧 placement/image 再上传/放置。
- 只使用本会话自有 image/placement id 范围；退出调用 `clear_own` 仅清理自己的图，**任何路径都不发送 `d=A` 广播删除**。
- 异步封面请求带 generation/cover_id：`CoverRequestTracker` 丢弃迟到/乱序结果；`CoverCache` 两级 LRU（解码原图 + 编码结果），受 `cover_cache_items`/`cover_cache_mb` 限制。
- 硬约束：封面负 z 图层位于文字与非默认背景色单元格之下，封面矩形内单元格必须保持默认背景且不写文字/边框；渲染测试对此有断言。
- `[graphics] kitty_z = auto|on|off`、`kitty_z_index`（默认 `-1100000000`）；`on` 时上传命令附带 `z=...`；`auto` 依据终端白名单判断（**当前白名单为空，等价按 off 处理**）；tmux/SSH 下保守为 off。`on` 时面板/整窗页用不透明单元格背景直接盖住封面；居中模态、右侧 sheet（`draw/queue.rs::sheet_scrim`）与设置页子视图（`draw/settings.rs::draw_scrim`：背景库/上传/命名/删除确认）的外部遮罩规则一致：未显示 Kitty 背景图时用 `BgScrim + DIM`（模态用 `fill` 保留底层字形；非默认背景单元格同样盖住负 z 封面），`background_image_active`（Kitty 负 z 背景图正在显示）时只加 `DIM`、不设置不透明背景色，背景图透出；`v` 队列等右侧 sheet 与设置子视图不再把背景盖灰。开关零图形命令/零重传；`off` 时采用相交判定隐藏封面（`CoverTarget::None` 精确删除），关闭后按缓存恢复重放。iTerm2 用整矩形不透明覆盖；Blocks/Off 走纯文字重绘。
- 在线封面：当前播放远程曲封面经 `online_cover` 异步拉取并缓存到 `cache/netease/covers/<id>.<ext>`，失败占位/回退不阻塞播放；首页推荐/我的歌单封面经 `online_playlist_cover` 从 `coverImgUrl` 抓取（TUI 请求 URL 由 `thumbnail_cover_url` 设 `param=512y512`；缓存 `cache/netease/covers/playlists/<id>.<ext>` 不变），TUI 解码为 24×24 RGB 缩略图用于非 Kitty/非 Truecolor 半块回退（仅 Truecolor 且 `palette.paints()` 时绘制，否则回退谱号）；Kitty 终端下首页可见 tile 由下方 `HomeArtEngine` 以高清 PNG 覆盖显示。请求最多 6 并发（`PLAYLIST_COVER_MAX_INFLIGHT=6`），失败按歌单 id 记入 `playlist_cover_failed` 不自动重试（刷新列表/`R` 清除）；`ClearCache` 成功清空封面路径/缩略图并重请求可见封面。
- **首页高清 tile 图层（`src/tui/home_art.rs`）**：`HomeArtEngine` 仅在 Kitty 协议下驱动（非 Kitty 返回 Unsupported 且零输出；非首页/TooSmall/背景预览/全页/模态时 want 为空并删除自有图），每 tile 占据固定 image id `session_id_base()+0xB000+slot`（`HOME_ART_ID_OFFSET=0xB000`，`HOME_ART_MAX_TILES=16`），z=0 置于单元格之上（与 `mini_cover` 同为 0，位于背景 0x8000+1 与 `picker_preview` 0x9000、`mini_cover` 0xA000 之上），每个上传独立 placement id，**绝不发 `d=A`**、只删除自有 id，退出 `clear_own`（幂等）。`list.rs::home_art_tiles(model, layout)` 计算首页可见 tile：本地 wall 中 `folder:`/`album:`/`artist:` group → `Clef`；在线推荐歌单与我的歌单网格中有 `playlist_cover_paths` 且未失败 → `Cover`，否则 `Clef`；跳过每日/漫游门禁、本地歌单网格与曲目行。`Clef` 直接上传 `clef_icon::clef_png_512()` 内嵌的 512×512 PNG（无解码、无 worker，按 source+rect 缓存）；`Cover` 查 LRU 缓存（16 张，键 = 路径 + 文件指纹 + tile 像素尺寸），未命中由独立线程读取本地 `covers/playlists/` 封面、按 tile 像素尺寸等比缩放至最长边 ≤512px（`clamp_home_art_px`）并 PNG 编码，UI 线程不阻塞；过期代次/槽位不再需要的键结果丢弃；内容/矩形变化先删旧 image id 再上传，want 为空删除全部自有 id，未变帧零字节；读取/解码失败删除该槽旧图、不 panic、按来源（歌单 id + 路径）与文件版本只报一次，下层半块谱号仍为回退。App 中 `home_art_want(model, layout)`：仅当无 full page/modal、非背景预览、非 TooSmall 时输出；无 overlay 用全部 tile；仅有右侧 sheet 时过滤掉与 `sheet_rect` 相交的 tile（左侧保留）；每帧在 `mini_cover.sync` 后调用 `home_art.sync`，退出时 `clear_own`。
- **底部走带迷你封面（`src/tui/mini_cover.rs`）**：Kitty 终端下在 `layout.transport_cover`（4×2 格）用 z=0 独立图层显示当前曲真实封面；`MiniCoverWant { source: model.cover_ref(), rect }` 仅在 `!bg_preview.active && model.transport_visible()` 且 rect 非零时给出 rect（整窗页/模态/预览隐藏，sheet 打开时保留），否则传 None 删除自有图。引擎专用 worker 复用 `CoverRequestTracker` + `CoverCache`（`load_cover_result`，backend=Kitty，px = rect×cell）与 last-key 零重传，切歌/改尺寸先删后传，绝无 `d=A`；image_id = `session_id_base()+0xA000`，z=0 覆盖在占位几何图之上，加载中/失败/非 Kitty 时保留占位图。失败按 `(cover_id, px, rect, proto)` 去重；`Event::Resize` 调 `on_resize`。
- **mini yazi 图片预览（`src/tui/picker_preview.rs` + `file_picker.rs` / `draw/file_picker.rs`）**：`mini_geometry` 为设置内上传面板增加无 sidebar 的布局，body 宽 ≥54 且高 ≥4 时右侧留 preview 栏（宽 `(body.width*30/100).clamp(14,22)`，左侧列表至少 24 列），`preview_image_rect` 给出一致图片区；`draw_titled_with_preview(..., kitty_preview)` 在 Kitty 时把图片区留空并绘制预览栏标题/文件名/尺寸信息，非 Kitty（Truecolor）回退半块像素；XS 42×8 面板无 preview 栏且输出与旧版一致。`PickerPreviewEngine` 仅在栈顶为 Settings、`bg_upload` 打开且无命名/删除模态、选中项为图片、协议 Kitty 时由 `picker_preview_want` 激活；image_id = `session_id_base()+0x9000`，z=0，专用 worker 异步解码并 clamp 最长边 ≤1024px 编码 PNG，缓存最近 8 张缩略图（路径+size/mtime 指纹+像素尺寸），同 key 零重传，换图/关闭删除 own id，坏文件按版本只报一次；鼠标命中用 `hit_mini`（预览栏返回 Body 不误触列表行）；退出 `clear_own`。

### 双背景（正常背景 + 舞台背景；预设或自定义槽图）

- 两个独立槽，每槽可选预设或背景库中的自定义图片（`~/.config/ym/ymp/backgrounds/` 内纯文件名，禁止路径分隔符、`..`、隐藏名，长度 ≤120，扩展名仅 png / jpg / jpeg / webp；空串表示用预设）：
  - 正常 `[graphics] background_normal`：`yun` 云纹（默认）/ `shan` 远山 / `xing` 星图 / `none`；`background_dim_normal` 默认 35（配置校验 0..=100，设置滑条 5% 步进）。
  - 舞台 `background_stage`：`spot` 追光（默认）/ `aurora` 极光 / `star` 星海 / `none`；`background_dim_stage` 默认 50（0..=100）。dim 对预设与自定义图都生效（自定义 `BackgroundSpec.dim = pct/100`）；旧档位值 25/35/45 与 35/50/62 仍合法。
  - 自定义槽参数（每槽独立）：`background_{normal,stage}_image`（默认 `""`）、`background_{normal,stage}_fit`（`cover` 默认 / `contain` / `stretch` / `center`）、`background_{normal,stage}_scale`（0.1..=10.0，默认 1.0；设置显示 10%–1000%）、`background_{normal,stage}_x` / `_y`（-100..=100，默认 0）。旧 `background_fit` 只作用于主题显式 `background_image`；预设按画布像素生成、始终 cover 自适应。设置 › 外观提供 8 条滑条（正常/舞台的变暗、缩放、X、Y），全部 5% 单位步进，支持 `h`/`l`、`←`/`→` 与鼠标点击/拖动（松开提交）；配置 `GraphicsConfig::BACKGROUND_DIM_MIN/MAX = 0/100` 替代旧固定集合。
- 优先级：**槽自定义图片（配置名合法且文件存在）> 主题显式 `background_image`（导入图片）> 当前槽预设 > `none`（纯 `bg.base`）**。自定义图缺失时回退到显式图 / 预设（`missing_custom` 记录并由 `BackdropCache` 对每个失败 key 只提示一次「背景图片缺失 · 已改用预设」）。
- 生成（`src/tui/bg_presets.rs`）：按主题 tokens、主题名、预设、dim 与终端像素尺寸**确定性**渲染 RGBA（无时钟、无 RNG、无 JS），变暗直接烘焙进像素（深色主题混向 `#04050A`，amber 混向暖近黑，paper 混向暖墨）；编码 PNG 并原子缓存到 `~/.config/ym/ymp/backgrounds/.kitty/bgpreset-*.png`（键含主题名 + token 指纹 + 预设 + dim + 尺寸；命中复用，尺寸不符重建；目录有数量上限管理，预设缓存不会被旧导入图缓存清理误删）。
- 规划与切换（`src/tui/backdrop.rs`）：`plan_for_in(model, cols, rows, cell_w, cell_h, backgrounds_dir)`（`plan_for` 保留兼容）按当前槽计算预设、dim、像素尺寸、主题指纹与 key；`BackdropPlan` 含 `custom: Option<BackgroundSpec>`（文件存在时带槽 fit / scale / x / y / dim）、`missing_custom`、`preview`。`key` 除槽、预设、dim、画布、主题指纹/名、显式图 fit 外，还纳入自定义图文件名 + 内容指纹（mtime/size）+ fit / scale / x / y / dim，任一变化触发重烘焙重传；重命名后引用更新同样刷新 key。底层页与右侧 sheet 左侧用正常槽，舞台整窗页用舞台槽；仅背景预览（`bg_preview.active`）按 `bg_preview.slot` 取槽且 `plan.preview = true`；`none` 回退纯 `bg.base`。
- 渲染（`src/tui/background.rs`）：独立 Kitty 负 z 全窗图层（`BACKGROUND_Z_OFFSET = 900_000_000`，z 低于封面；全窗矩形不打洞，实底单元格自然遮住它），要求协议 Kitty 且 `kitty_z` 生效；自定义图复用 `BackgroundEngine` 在 `backgrounds/` 内解析并按 fit/scale/x/y/dim 转码缓存；退出只删自有 image id。
- 降级与写回：Blocks / 非 Kitty / iTerm2 / `kitty_z=off` 跳过背景并提示；设置 › 外观选择背景预设、槽图、背景库应用、上传 / 重命名、预览调参自动把 `kitty_z = "on"` 与相关背景键保注释写回（`config::write_setting_to_paths` / `write_background_{normal,stage}_image_to_paths`；`Write` 命中 `graphics.background_*` 时统一开启 `kitty_z`）。

### 频谱

- 8 种样式（`SpectrumKind::ALL`）：`caps`（默认，旧值 `peaks` 兼容映射）/ `bars` / `mirror` / `dots` / `blocks` / `wave` / `vector` / `rings`。
- 参数：`spectrum_bands` 16–64（默认 32）、`spectrum_rows` 4–8（默认 7）、`spectrum_smoothing` 0.0–0.95（默认 0.5）、`spectrum_fps` 5–60（默认 30）、`spectrum_peaks` 默认开（峰值帽 + 衰减）、`spectrum_mirror` 默认关（bars/caps/dots/blocks 可镜像）、`spectrum` 总开关（关闭时画基线）。
- 守护进程侧 1024 点 FFT → 对数频带（仅 UI 连接且播放时推送）；客户端 `src/tui/spectrum.rs` 负责平滑、峰值衰减、相位与字符格绘制；舞台频谱与封面严格同宽，走带内置迷你频谱，设置 › 频谱分区内置实时预览；暂停衰减后静止，`animations=off` 时相位为 0，空闲不重绘。

### 主题

- 35 个语义 token：`[bg] (base/surface/elevated/scrim/selection) [text] (primary/secondary/muted/inverse) [accent] (primary/secondary/tertiary) [state] (playing/selected/focus/danger/warning/success/info) [border] (subtle/strong/focus) [spectrum] (low/mid/high/peak) [lyrics] (current/past/future) [progress] (played/track/head/tick) [hint] (key/label)`；每个 token 含 24-bit HEX、ANSI256 与 ANSI16 回退。
- 内置：`midnight`、`paper`（**默认**，`bg.base = #FBF1C7`）、`glass`（`bg.base = none`）、`amber`；`theme = "auto"` 按 OSC 11 终端亮度选 `theme_auto_dark` / `theme_auto_light`（默认 midnight / paper，探测失败按深色）。
- 自定义主题 `~/.config/ym/ymp/themes/<name>.toml`：`[meta] base = "dark"|"light"` 继承内置基础，再覆盖任意 token 与 `background_*`；未知 token 警告、缺失回退基础、坏值报错并安全回退。
- 降级：`NO_COLOR`、`ui.icons = auto|unicode|nerd|ascii`、256 色终端用 ANSI256 回退。

## 8. TUI「云幕 II」架构

- **三层世界与形态**：`OverlayKind = FullPage | Modal | Sheet`；`OverlayStack` 统一栈与几何命中。整窗页（舞台、设置、帮助、搜索、详情、文件选择器、终端引导）不透明整窗 `bg.base`、仅细线分隔；居中模态（登录四法、报错、确认、保存队列、下载全部、清理、命令面板）采用与 sheet 一致的保留式遮罩：`prepare_modal` 用 `fill(layout.full, scrim)` 只改样式而不清底层字形——正常主题为 `BgScrim + DIM`，`background_image_active`（Kitty 负 z 背景图正在显示）时仅 `DIM` 使背景透明可见；只有面板本身 `clear_fill` 为实底 `BgBase`，并由 `protect_modal_halo` 清理面板外围 1 格宽字符头部（保留样式）防止宽字符吞掉边框；点外部不关闭。右侧 sheet（队列、播放列表、下载与缓存、≡ 菜单、歌词选项、频谱选项）贴右缘（顶栏下到走带上方），左侧保留并压暗：`draw/queue.rs::sheet_scrim` 在 `background_image_active` 时仅加 `DIM`（不涂 `BgScrim`，Kitty 负 z 背景图透出），否则 `BgScrim + DIM`，点左侧或再按热键关闭；设置页子视图（背景库/上传/命名/删除确认）的 `draw_scrim` 同规则（背景激活时 `fill(DIM)` 保留底层字形，否则原 `clear_fill(BgScrim + DIM)`）。层可叠：`open_layer` 在栈顶为 FullPage 且新层为 `Overlay::Stage` 时**保留旧整窗页并 push Stage**（[OnlineDetail/Settings/Search/Help, Stage]），`draw::draw` 以**最顶层 FullPage**（`rposition`）作为底层页面渲染，`stage_is_base` 同口径；Esc pop Stage 回到原整窗页，再 Esc 才关闭原页；`on_key` 在 `OnlineDetail`/`Search`/`Help`/`Settings`（无子视图、非文本输入）时优先响应键位解析出的 `stage` 动作；FilePicker/Guide/模态/文本输入不劫持。模态栈存在时 `draw_toast` 不绘制（toast 锚在 rows-2，会盖住 80×24 Tight 登录二维码末行或面板底边框）。焦点陷阱仅作用于栈顶，过渡动画期间禁点击；`Esc` 逐级 pop；同层热键直接替换。z 序：正常背景 < 舞台背景 < 封面 < 底层页 0 < 右侧 sheet 10 < 全宽走带 15 < 整窗页 20 < 居中模态 30 < toast/HUD 40 < 光标 50（Kitty 图片层用负 z 置于文字之下，UI 层靠实底遮挡；新预览/迷你封面/首页高清 tile 层用 z=0 置于单元格之上）。
- **响应式**：`SizeClass::of`：L ≥104×36、M ≥88×26、S ≥68×20、C ≥52×15、XS ≥46×12、否则 `TooSmall`；`MIN_COLS = 46`、`MIN_ROWS = 12`；整窗页内边距 L/M=3、S/C=2、XS=1；sheet 宽 L 44 / M 33 / S·C·XS 28 列；迷你频谱 16/14/10/10/6 列；TooSmall 只渲染放大窗口提示页。首页封面墙 L 6×2、M 6×1、S 5×1、C 3 列、XS 4 枚；本地「歌单」tab 与在线「推荐歌单 / 我的歌单」网格（`draw/list.rs::PlaylistGrid` / `playlist_grid(wall, size)`）：L 6 列（16×8 封面+2 行文案，2 行/页）、M 6 列（12×6，6/页）、S 5 列（6×3，5/页；有 has_more 提示行时 4×2）、C 3 列（12×6，3/页；banner 时 10×5）、XS 紧凑条（5 个 2×1 小方块 + 选中项“▍名称 · N 首”）；封面按 `art_w = 2*art_h` 保持视觉正方形，高度随可用 wall 收缩（文案 2→1→0 行），文案宽 `pitch-1` 不侵入下一列；本地 `row_at(x,y)` 与在线 `online_hit_rects` 的 `OnlineHit::Row(index)` 复用同一网格几何（空白间隙/越界返回 None；`online_row_at` 保留签名、对网格返回 None）。走带 ≥68 列 4 行（顶线 + 3 行），否则 3 行；首页 7 档问候（`strings::greeting` 按本地小时取档，L/M 显示问候 + 问句，C/XS 只显示问候）；推荐卡 L 8 行 / M 7 行 / S 7 行，C 通栏，XS 单卡。
- **谱号图标（`src/tui/clef_icon.rs`）**：由用户附件 alto-clef SVG（64×64 viewBox）用 rsvg-convert 生成 512×512 PNG（`src/tui/assets/alto-clef-512.png`），`clef_icon.rs` 以 `include_bytes!` 内嵌并暴露 `clef_png_512()` 供 Kitty 首页高清 tile 直接上传；保留原 32×32 RGBA 栅格化半块回退 `draw_clef_icon(buf, rect, model, selected)`（`▀` 半块字符按 `rect.width × rect.height*2` 目标像素网格对 32×32 源做面积平均采样，任意尺寸/裁剪/0 尺寸安全，圆角透明像素混到 `BgSelection`/`BgSurface`），颜色策略不变：Truecolor + paints 用固定 RGB（深色底 #0B0B0C 系 + 米白谱号 #E9E4DA 系），Ansi256 映射 xterm 灰度 232..=255，Ansi16 用 Black/White，`NO_COLOR`/None 用 `█`/`▀`/`▄`/`░` 文本轮廓。调用点：`draw_wall` 中 group key 以 `folder:`/`album:`/`artist:` 开头的本地 tile（曲目行与本地歌单几何图保持不变）、`draw/stage.rs::placeholder_cover`（无封面/加载中）、`draw/footer.rs::draw_placeholder_art`（迷你封面占位 4×2）；`draw/list.rs::draw_online_playlist_art` 在无缩略图/非 Truecolor/加载失败时同样回退谱号；非 Kitty / 无渲染协议时首页仍用半块谱号。
- **首页与舞台**：首页 = 顶栏（会话状态、来源胶囊、账号、搜索、≡ 菜单）+ 问候与摘要 + 推荐卡 + 馆藏 tabs（本地：专辑/艺术家/歌单/文件夹；在线：推荐歌单/每日推荐/私人漫游/我的歌单/专辑/艺术家）+ 封面墙（本地歌单 tab / 在线推荐歌单与我的歌单为方形封面网格）+ 歌单条 + 空态/加载/错误/Blocks 降级；在线卡片/门禁面板已替换旧占位文案：card 0/1 未登录显示「登录后解锁」+ 更新/推荐说明，已登录显示「今日推荐 / 为你定制 · Enter 打开今日推荐」「开始漫游 · 持续推荐 · Enter 开始漫游」；tab 1/2 home 区在未登录时显示登录解锁面板、已登录显示标题+「Enter 打开今日推荐 / Enter 开始漫游」+ 曲目在打开页面中查看与播放（`draw_online` 中 `enabled=false` 未启用视图优先且不暴露可点击网格命中）；首页 Kitty 高清 tile 图层见 §7（非 Kitty 仍半块谱号/24×24 缩略图）；舞台 = **左侧居中封面/信息栏 + 右侧仅歌词**：`StageGeom` 新增 `left: Rect` 与 `info: Rect`（保留 `left_x/cover_w/cover/spectrum/info_y/right/right_y/hints_y`）；非 XS 左右分栏居中，左栏宽约 `cols*40/100`（至少 `cw+2*pad`，右栏至少约 20 列 `MIN_RIGHT_PANE`），cover/spectrum/信息块在左栏水平居中、整块在内容区垂直居中；L/M/S 信息块 8 行（标题、艺人·专辑、来源/格式/在线缓存、进度+时间、控制+模式、音量、收藏+音质、下一首），C 15–19 行用紧凑 6 行（标题、艺人·专辑、进度+时间、控制+模式、音量、收藏+音质），C ≥20 行用 8 行，XS 46×12 右栏信息 5 行（标题+收藏在右端、艺人·专辑、meta+音质在右端、进度+时间、控制+模式+右侧 10 列音量控件），歌词占行 6..=10；右栏歌词区水平 padding L/M 2 列、S/C 1 列并水平居中，当前行及翻译整体垂直居中，按右栏高度动态计算可见上下行（`SizeClass::lyric_window` 已移除）。**左侧控件**：可见音量滑条（`音量 70% ━━━●──`，复用 `footer::draw_volume_widget`/`volume_bar_rect`，按住拖动 5% 吸附、松开提交 Volume RPC，与走带共用 `model.volume_drag_rect`）；收藏芯片（`♥ 已收藏` / `♡ 收藏` / EN `♥ Liked` / `♡ Like`，pending 加 `…`；仅网易云远程曲且已登录可切换，本地曲或未登录点击仅提示）；音质芯片（`音质 高解析` / `Quality Hi-Res`，点击在 `model.online.quality_options(cfg.providers.netease.quality)` 中轮换并调用 `online_set_quality` 更新配置值并入队 `OnlineSetQuality`，真实写回由 daemon 做）。`draw/stage.rs` 暴露 `StageHit { Volume, Favorite, Quality }` 与 `hits(model, layout)`（与绘制共用纯辅助几何），App 在 `Overlay::Stage` 点击时命中处理；XS 也提供紧凑收藏/音质/音量点击与拖动。**右侧只显示歌词**（移除「歌词 / 可视化 / 封面氛围」标签栏与可视化/氛围视图，`t`/`stage_cycle` 不再切换右栏；`stage_cycle` 保留在 64 个可配置动作中但默认不绑定，`t` 默认空闲，文案「右栏切换（已移除）」且 unbound 不出现在帮助）；`R` 重试当前媒体时同时重置 liked 状态以允许重新拉取；舞台可叠加在歌单详情/搜索/帮助/设置整窗页之上（Esc 返回）。
- **设置页 7 分区**：`SettingsState` + `SettingsCommand`（`Write(key, value)`、`Background`、`Volume(u8)`、**`Equalizer`**、`Theme`、`Lang`、`OnlineSetEnabled`、`OnlineSetQuality`、`OnlineLogout`、`Confirm`、`OpenLogin`、`Privacy`、`OnlineRetryDownloads`、`OpenDownloads`、`OpenBgLibrary(slot)` 等）。`RowKind = Chips | Action | Info | Slider`，`RowDef.slider: Option<SliderDef { value, min, max, step, text, value_cols }>`；`SettingsGeom.slider_tracks: Vec<(usize, Rect)>`；helper `slider_snap` / `slider_set_ratio` / `slider_commit`。分区：外观 / 歌词 / 频谱（实时预览）/ 在线 / 播放 / 缓存 / 键位（只读键表）。本地选项经 `config::write_setting_to_paths` 用 `toml_edit` 保注释写回；`Background` 写入预设/槽图/滑条键并确保 `kitty_z="on"`；任何命中 `graphics.background_*` 的写回也会开启 `kitty_z`；`Volume(u8)` 写回 `playback.volume`（失败仅 warning toast）并发送 `RpcCommand::Volume { value: VolumeSpec::set(v) }`、乐观更新 `model.status.volume/muted`；`Equalizer` 先取 `cfg.audio.equalizer()` 快照，依次调用 `write_equalizer_enabled_to_paths` / `write_equalizer_preset_to_paths` / `write_equalizer_preamp_db_to_paths` / `write_equalizer_bands_to_paths`（遇首个错误即中止，warning toast「无法写入均衡器配置: …」，保留内存值、**不发 RPC、不弹成功提示**）；全部写回成功后构建 `EqualizerDto::from_settings(&eq)` 发 `RpcCommand::SetEqualizer { equalizer }`，Err 或非 `RpcResult::Equalizer` 回显时 warning「均衡器已保存，但当前会话应用失败：…」；成功不弹 toast（避免频繁拖动刷屏）；不触发 `Background/kitty_z`。在线启用/音质/登出经 RPC 由 daemon 写回；缓存上限/保留天数/启动清孤儿/下一首预取/下载入库写回后经 `online_set_prefs` 下发 daemon 运行时生效（TUI 写回 config，daemon 更新内存/worker 不重复写配置，旧 status 不会覆盖未确认偏好）；`mix_queue` 写回后提示「重启会话后生效」；写回失败 toast 并保留内存值。歌词分区 7 行（逐字歌词、翻译、字号、歌词偏移、跟随歌词、帧率分频、显示歌词；字号 chips 循环 small/medium/large 并写回 `lyrics.font_size`，映射行号随插入顺延）。
- **外观（分区 0，21 行）与背景子流程**：行序为 0 主题、1 语言、2 正常背景（预设 chips）、3 正常背景图（Action：显示文件名 / 未选择，`Enter` → `OpenBgLibrary(0)`）、4 舞台背景（预设 chips）、5 舞台背景图（`Enter` → `OpenBgLibrary(1)`）、6 适应方式（写入 `background_fit` + 两槽 fit；active 取有自定义图的槽）、7 正常背景变暗（Slider 0..=100% 步 5）、8 舞台背景变暗（Slider）、9 正常背景缩放（Slider 10%..=1000% 步 5%，写 f32 0.10..=10.0）、10 舞台背景缩放、11 正常背景 X（Slider -100..=+100 步 5）、12 舞台背景 X、13 正常背景 Y、14 舞台背景 Y、15 背景预览（chips 正常 / 舞台；`Enter/Space` 进入，鼠标在该行/chip 按下进入、松开退出）、16 动效、17 进度条、18 时间格式、19 鼠标交互、20 键位提示。选中预设只清除该槽 `background_*_image` 并写回+开启 `kitty_z`。滑条绘制（`draw/settings.rs::draw_slider`）为填充轨道 `━` + 滑块 `●` + 未填充 `─` + 数值标签；content width ≥52 时内联（label 14 + 轨道 + 数值），否则两行（label 单独一行，轨道/数值下一行）；键盘 `h`/`←` 减一步、`l`/`→`/`Tab` 加一步（`settings::adjust` → `step_slider`），鼠标点击轨道任意位置按比例设值并开始拖动（`Model.dragging_slider: Option<(section,row)>`、`drag_slider_changed`），Drag 时仅更新内存配置/mark_dirty 实时重绘与背景重烘焙，Up/切层/下一次按下时释放并提交一次写回（`slider_commit`）。播放分区（section 4）共 21 行：0 默认模式、1 音量 Slider（0..=100 步 5）、2 无缝、3 预载、4 下一首预取、5 ReplayGain、6 混排队列、7 恢复会话、**8 均衡器开关（chips 开/关）、9 预设（chips 9 项，标签 CN 平直/流行/摇滚/爵士/古典/低音/高音/人声/自定义，EN Flat/Pop/Rock/Jazz/Classic/Bass/Treble/Vocal/Custom；active 始终取 `detect_preset(&cfg.audio.equalizer_bands_db)` 在 `EqualizerPreset::ALL` 的索引，选择内置预设同时写入 `preset_bands` 的 10 段并对齐 `cfg.audio.equalizer_preset`，选 Custom 仅置 preset=Custom 保持 bands）、10 前级增益 Slider（-12..=+12 dB 步 1，显示 `+0 dB`/`-3 dB`，`value_cols=7`）、11..=20 十段频段 Slider（31 Hz…16 kHz，映射 `EQ_BAND_KEYS[row-11]`，-12..=+12 dB 步 1）**；`slider_spec/slider_current/slider_store` 支持前级与 10 段，band 改动后 `equalizer_preset = detect_preset(bands)`；`slider_command` 对 EQ 行返回 `Equalizer`；`apply_index (4,8)/(4,9)` 返回 `Equalizer`；滑条拖动中 `slider_set_ratio` 仅更新内存配置（含 preset 检测）并在鼠标松开/键盘步进时经 `slider_commit`/`step_slider` 提交一次；`draw/settings.rs::rows_geom` 为非 XS 播放分区预留 1 行（避免最后一行被页脚分隔线覆盖），内容区 hint 仅 inline 布局显示（XS 统一由底部 `draw_xs_hints` 显示）。均衡器只在 `s` 设置页可调，无快捷键/菜单/帮助/CLI 入口，64 动作数不变。外观底部固定显示进度条实时预览：L/M/S/C 为说明行 `实时预览 · {style} · {已播}/{总时长}` + 复用 `footer::draw_progress` 的示例条（随 `progress_style`、主题 tokens、时间格式即时重绘，切换时说明行 accent 脉冲）+ 选中行提示；XS 压缩为 1 行 `{style} ━━━●───`（提示行优先显示选中行 hint）。行区滚动窗口扣除预览保留行。
  - **背景库**（`BgLibraryState { slot, sel, scroll, entries, error }`）：设置页内居中面板（≤64×16，深浅色 scrim + 复用 `overlays::panel`），只列 `backgrounds/` 直属 png/jpg/jpeg/webp（排除隐藏、`.kitty`、目录、非图），显示数量与当前槽文件名、行内 `当前`/另一槽 badge；`j/k/↑↓`、`PgUp/PgDn`、`g/G` 选择；`Enter/Space` 或单击/双击应用（写 `background_*_image` + kitty_z + 返回外观定位到对应行）；`u` 上传；`r` 重命名；`d/Delete` 删除（内含居中确认：`Enter/y/d` 确认、`Esc/n` 取消）；`Esc` 返回。被引用图删除时清除对应槽引用并写回。
  - **mini yazi 上传**（`SettingsState.bg_upload: Option<FilePicker>`，`PickerMode::Image`）：复用 `FilePicker` 的导航 / `.` 隐藏 / `Ctrl+L` 路径跳转 / 快速位置 / 预览能力，画在设置内居中面板 `upload_panel_rect`（宽 `min(cols-4,72)`、高 `min(rows-4,18)`，L/M/S=72×18、C=56×16、XS=42×8，非全窗）；面板使用 `file_picker::mini_geometry`（无 sidebar；body 宽 ≥54 且高 ≥4 时右侧 preview 栏，宽 `(body*30/100).clamp(14,22)`、左侧列表至少 24 列）与 `draw_titled_with_preview(..., kitty_preview)`：C 及以上显示「预览/Preview」栏，Kitty 时图片区留空由 `PickerPreviewEngine` 以 z=0 图层覆盖（真实图片预览，缓存 8 张缩略图、最长边 1024px、异步解码；`picker_preview_want` 仅当栈顶 Settings、无命名/删除模态、选中图片且 Kitty 时激活，否则传 None 删除自有图），非 Kitty（Truecolor）在同一区域画半块像素回退；XS 42×8 无预览栏且输出与旧版一致；鼠标命中用 `hit_mini`（预览栏/分隔列返回 Body，不误触行），`bg_upload_visible_rows` 取 mini_geometry 的 list 高度。`Enter` 选图后进入命名模态（`BgNameState { kind: BgNameKind::Upload { source, ext } | Rename { old_name, ext }, text: LineEdit, error, overwrite }`，≤60×10）：默认名为源 stem 清洗/截断（去路径分隔符/控制字符、去首尾点、≤64、空回退 `background`），扩展名保留源大小写；支持字符输入 / Backspace / Delete / ←→ / Home / End / Ctrl+U/A/E 与 bracketed paste；校验 `Empty` / `TooLong(>64)` / `InvalidChars` 就地报错；目标已存在时提示 `已存在 xxx · 再按 Enter 覆盖`，第二次 Enter 覆盖（源==目标跳过复制）；确认后 `fs::copy` 到 `backgrounds/<name>.<ext>`、写回当前槽、开启 kitty_z、返回外观；`Esc` 逐级：命名 → picker → 背景库 → 外观。
  - **重命名 / 删除安全**：只处理 `validate_background_image_name` 通过且确实位于 `backgrounds/` 的普通文件；重命名保留扩展名、同名需二次 Enter、同步替换 normal/stage 旧引用并写回；删除需确认；旧 `import_background_file` 残留已移除，全局 `FilePicker` Image 模式确认改为提示改走设置 › 外观（`Ctrl+O` Folder 全页行为不变）。
- **仅背景预览**（`BgPreviewState { active, slot, held, hint, hint_until }`）：外观「背景预览」`Enter/Space` 或鼠标按住行/chip 进入（`held=true`），松开退出；未收到 Up 时 `Esc/s/Enter` 也可退出；`Tab` 切槽；`Ctrl+Q` 仍全局退出会话。`draw::draw` 命中预览直接走 `draw_bg_preview`：`reset_cells` 全窗透明（Kitty 只透负 z 背景），非 Kitty 为纯 `bg.base`；不画顶栏/走带/设置/文字/toast；瞬时底部 1 行提示（进入说明 / 调节值 / 预设锁定说明），2.6s 过期（`tick` + `poll_timeout` 驱动重绘），过期后 Kitty 全空、非 Kitty 留极简 `背景预览 · 无背景图 · Esc 退出`。键位：自定义图 `←/→` x ±5、`↑/↓` y ±5（clamp -100..=100，snap 到 5）、`[`/`]` scale ±0.05（5%，clamp 0.10..=10.0）、`f` 循环 fit、`h/-/_` 与 `l/+/=` 调该槽 dim ±5（snap 到 5，clamp 0..=100）；预设/未选自定义图时位置/缩放/适应提示 `预设不可调整位置 · 先选自定义背景`（dim 仍生效）；每次调节写入对应 `graphics.background_*` 键、mark dirty、实时重烘焙/重传。`App::frame` 仍按真实 plan 同步 `BackgroundEngine`，`cover_want` 在预览时强制隐藏封面；退出保留原行与预览槽。
- **输入与键位**：`DEFAULT_KEYS` / `effective_keymap()` 共 64 个动作（`cycle_mode` 默认未绑定；`downloads = ["d"]`，`page_down = ["pgdn"]`，`search_scope_next = ["ctrl+b"]`）；键名归一（`space`、`ctrl+alt+shift+<key>`、`backtab`≡`shift+tab`、字符区分大小写），冲突在加载时报错；文本输入优先，支持 bracketed paste；全局热键在舞台与 sheet 放行，整窗页（设置/帮助/搜索/引导）与模态由各页消费，但键位解析为 `stage` 的 Ctrl+F 在 `OnlineDetail`/`Search`/`Help`/`Settings`（无子视图、无文本输入）页面分发前被拦截并 `run_action("stage")`（把舞台 push 到该整窗页之上）；`back`（Esc）按 浮层 → 下钻 → 过滤 → 脱离 逐级处理。底部走带鼠标：`TransportHit::Mode` 调用 `cycle_mode`（`actions.rs` 的 `preset_parts` / `apply_mode_optimistic` 在发送 `RpcCommand::Mode` 前乐观更新 `model.status` 与队列缓存，使连续点击模式标签按 1→2→3→4→5→1 顺序切换 seq/rev/shuffle/one/all，不依赖异步状态回包；`r`/`cycle_repeat` 保持原逻辑；`mode_seq..mode_all` 同样乐观更新）；`TransportHit::Volume` 按下开始拖动（`Model.dragging_volume` / `drag_volume`），`draw/footer.rs` 以 `volume_parts` 显示 4 列读数（`70%`/`100%`/`静音`/`MUTE`）+ 可见迷你滑条（`ProgressPlayed` `━`、`ProgressHead` `●`、`ProgressTrack` `─`；L/M 宽 11 时轨道 6 列，S 宽 7 时轨道 2 列；`pub fn volume_bar_rect(rect) -> Option<Rect>` 为绘制与指针映射共用几何），`app.rs::volume_at_x` 按滑条轨道比例映射 0..=100（x 在轨道左侧 clamp 0、右侧 clamp 100）并 snap 5%；Drag 实时预览、Up 提交 `RpcCommand::Volume { value: VolumeSpec::set(v) }` 并清理拖动状态；舞台音量控件同样使用 `Model.dragging_volume` / `drag_volume` 并以 `model.volume_drag_rect` 记住当前控件矩形，Drag/Up 共用同一提交路径；`draw/stage.rs::hits` 返回 `StageHit::{Volume,Favorite,Quality}`，App 在 `Overlay::Stage` 点击/拖动时处理（收藏调用 `online_toggle_current_like`、音质轮换并写回配置 + `OnlineSetQuality`）；`0` 静音与 `+/-` 音量键不变。设置页滑条点击/拖动见外观说明（`click_settings` + `drag_settings_slider`）。v0.0.3 键位要点：`Tab` 切换来源、`m` ≡ 菜单、`s` 设置、`Ctrl+F` 舞台、`v` 队列、`l` 歌词选项（7 行 sheet，小屏可滚动且选中行可见，鼠标点击经 `lyrics_option_row_at` 按滚动窗口映射；字号循环 small/medium/large 并写回 `lyrics.font_size`）、`z` 频谱选项、`b` 循环频谱样式、`c` 封面显隐、`y` 歌词四态、`t` 默认空闲（`stage_cycle` 保留但默认不绑定，未绑定不出现在帮助）、`d` 在首页/舞台打开下载与缓存（列表层内 `d`/`u` 仍翻页）、`Ctrl+B` 或 `←`/`→` 在搜索页切换范围、`f` 跟随播放/歌词跟随、`o` 切换排序、`1`–`5` 模式预设、`r` repeat。在线/模态专属：舞台 `R` 重试当前媒体并重置 liked 状态；在线底页 `r`/`R` 刷新状态；登录模态 `1`–`4` / `m` / `Tab` 切换方式、`r`/`Enter` 刷新二维码；报错模态 `r` 重试、`n` 下一首；确认模态 `Enter`/`y`、`n`；设置页 `1`–`7` 跳分区、`j/k` 换行/换分区、`h/l` 换选项、`Enter/Space` 激活、`z/b` 循环频谱样式。背景库 / 预览 / 命名等页内专属键不属于 64 个可配置动作：背景库 `j/k/g/G/PgUp/PgDn` 选择、`Enter/Space` 应用、`u` 上传、`r` 重命名、`d/Delete` 删除（确认）、`Esc` 返回；命名模态文字编辑键 + 重名二次 `Enter`；仅背景预览 `Esc/s/Enter` 退出、`Tab` 切槽、方向键 / `[` `]` / `f` / `h l`（`- _ + =`）调参。
- **在线 UI 线程模型**：`src/tui/online.rs` 维护在线状态、登录模态（QR 1.4s 轮询、短信 60s 冷却、登录字段与错误）、推荐/每日/漫游/我的歌单/搜索/歌单/专辑/艺术家页面、下载队列与错误模态；所有在线请求带稳定 op id 进入 outbox，由 `App` 交给 `src/tui/worker.rs` 的**双通道后台线程**——`Interactive`（状态/搜索/详情/歌词/封面/解析/登录等）与 `Transfer`（下载/缓存/清理等长耗时/批处理）各持独立 ctl 连接，避免「下载全部」阻塞搜索/歌词/二维码/取消；逐请求超时 30s / 60s / 300s 对齐 daemon 预算（新增推荐/每日/漫游/歌单封面读 op 及 `OnlineOp::LikedSongs`/`SetSongLike` 用 60s），结果回到 `Model::apply_online_result`；`replay_safe` 包含 `OnlineRecommendPlaylists`、`OnlineDailySongs`、`OnlinePersonalFm`、`OnlinePlaylistCover` 与只读 `OnlineLikedSongs`（`SetSongLike` 不自动重放）；断线时仅只读/幂等请求重放一次，下载/缓存/登录/清理等非幂等请求不重放；daemon 广播事件 `online_progress` / `online_auth_changed` / `online_notice` 由主连接接收并应用；凭据、验证码、二维码 key 仅在登录模态打开期间驻留内存，不写日志也不进渲染测试期望文本。
- **在线推荐/每日/漫游/封面 UI 状态机**：`HomeState` 新增 `recommended: Vec<OnlinePlaylistDto>`、`rec_loading/rec_loaded/rec_error/rec_generation`；`OnlineState` 新增 `playlist_cover_paths: HashMap<i64,String>`、`playlist_thumbs: HashMap<i64,PlaylistThumb { width, height, pixels: Vec<[u8;3]> }>`、`playlist_cover_loading/failed: HashSet<i64>` 与 `clear_playlist_covers()`；`DetailKind` 新增 `Daily`/`Radio`（`online_open_detail` 未登录时 App 打开登录模态、不入队请求；已登录设置本地化标题/副标题并入队 `DailySongs{refresh:false,generation}`/`PersonalFm{generation}`；结果仅在 `detail.generation` 与 kind 匹配时填充 `tracks/track_ids/total/meta/has_more=false` 并写 `known_tracks`；`load_more` no-op；`reload` 新 generation 重发；`draw/online.rs::kind_label` 增补 `每日推荐 DAILY`/`私人漫游 RADIO`）。Model helper：`online_home_show_recommended`（游客可浏览，`!enabled` 不发请求）、`online_refresh_recommended`（新 generation 清 `rec_error`/failed 保留旧列表）、`online_home_show_mine`（保持 MINE 分页）、`online_request_home_covers`/`online_request_playlist_covers(ids)`（查当前列表 cover_url，跳过已有路径/缩略图/loading/failed/同 id 在途，`PLAYLIST_COVER_MAX_INFLIGHT=6` 并发上限；`thumbnail_cover_url(url)` 追加/替换 `param=512y512` 保留其它 query/fragment）、`decode_playlist_thumb(path)`（同步读本地文件 `image::load_from_memory` + `resize_exact(24,24, Triangle)` → RGB，失败静默记 failed）；`OnlineOp::{RecommendedPlaylists,DailySongs,PersonalFm,PlaylistCover}` 映射到新 RPC。App：`online_select_tab`（0→推荐加载；1/2→切 tab，未登录留锁提示、已登录直接 `open_online_detail(Daily/Radio)`；3→MINE；4/5→搜索）、`online_card_click`（0/1→设置 tab 并在未登录时打开登录模态、已登录打开对应详情；2→MINE）、`online_home_activate`（tab 0 打开选中推荐歌单详情或错误重试；1/2 未登录打开登录模态、已登录打开 Daily/Radio；3 现有 MINE；）、`online_after_home_move`（MINE 保留 load-more，tab 0/3 补选中窗口封面请求）、`online_base_key` 的 `R` 按当前 tab 刷新（0 推荐重载、1/2 已登录重开详情、3 刷新我的歌单），`r` 错误重试含 `rec_error`；点击 Row 后补封面请求；`open_online_detail` 对未登录 Daily/Radio 走 `online_open_login_section` 打开登录模态。清理：`ClearCache` 成功 `apply_cache_report` 清空封面路径/缩略图并重请求可见封面；登出清推荐状态与全部封面缓存；过期清 loading 保留缩略图；首次登录清 Daily/Radio 详情；`enabled=false` 时 draw 未启用视图优先且不暴露网格命中。绘制：`draw_online_playlist_wall` 共用 tab 0/3 网格与 note 预留；`draw_online_playlist_art` 有缩略图且 `palette.paints()` 且 `ColorDepth::Truecolor` 时按最近邻采样以 `▀` 画真实封面半块图（fg 上像素/bg 下像素），否则 `clef_icon::draw_clef_icon` 回退；`draw_online_recommended`（loading/空/错误+r 重试、过期顶部预警条仍可浏览）、`draw_online_gate_panel`（每日/漫游未登录/已登录面板，按墙高 1~4 行）；旧随机几何 `draw_online_mini_art` 已删除。**收藏/喜欢状态**：`OnlineOp::LikedSongs`、`OnlineOp::SetSongLike { track_id, like }`（60s 超时，`SetSongLike` 不自动重放）；`OnlineState` 新增 `liked_ids: HashSet<i64>`、`liked_loading`、`liked_loaded`、`like_pending`（含 `liked_pending_overrides`），方法 `song_liked(id)`（pending 乐观值优先于已加载集合）、`song_like_pending(id)`、`clear_liked_state()`；Model 方法 `online_ensure_liked_state`（登录且当前为网易云远程曲时按需拉一次 liked 列表，受 loading/loaded 去重）、`online_retry_liked_state`、`online_toggle_current_like(now)`（无远程曲/未登录仅提示；已登录记录乐观 pending 并入队 `SetSongLike`）。结果处理：`SetSongLike` 成功更新 `liked_ids` 并 Info toast（已收藏/已取消收藏），失败回滚 pending 并 Warning toast；`LikedSongs` 成功填充集合，失败静默并置 `liked_loaded` 防每帧重拉（舞台 `R` 重试）；登录/登出/过期/账号切换/`ClearCache` 成功时清理 liked 状态；切歌/写回时对乐观 pending 与在途 liked 快照做防覆盖处理（快照不覆盖 pending 目标值）。仅在舞台点击收藏芯片时触发，目前未在列表页展示喜欢标记；`online_toggle_current_like` 仅作用于当前远程曲。
- **动效与性能**：`[ui] animations = full | lite | off`（旧 `auto`/`on` 归一为 `full`；`reduce_motion = true` 等价 `off`），`max_fps` 5–60（默认 30）；`full`/`lite` 的持续动效按 `spectrum_fps` 与 `lyric_frame_divisor` 运行；`off` 瞬时切换、频谱静止、toast 静态；空闲不重绘；Kitty 封面/背景/迷你封面/图片预览/首页高清 tile 只在目标变化时同步。`App` 每帧在 `terminal.draw` 之后、`out.flush` 之前依次 `cover.sync → background.sync → picker_preview.sync（仅 Kitty 协议）→ mini_cover.sync → home_art.sync`（`home_art_want` 按无 full page/modal、非背景预览、非 TooSmall 且右侧 sheet 过滤相交 tile 给出 want），错误各按引擎去重后 toast；退出时五个引擎（含 `home_art`）都调用 `clear_own` 只删除自有 image id；`mini_cover_want` 仅在 `!bg_preview.active && model.transport_visible()` 且 `layout.transport_cover` 非零时给 rect（当前曲封面源 `model.cover_ref()`），整窗页/模态/预览隐藏，sheet 打开时走带可见故保留；`picker_preview_want` 的 rect 取 `preview_image_rect(&mini_geometry(...))`，与 `draw_bg_upload` 中 `kitty_preview=true` 的空白区域同源。
- **命令行帮助渲染**：沿用既有实现（分组彩色、`▌` 组标题、宽度自适应、CJK 折行、`NO_COLOR`/`CLICOLOR_FORCE`/非 TTY 去色）。

## 9. 测试、诊断与开发

```bash
ymp --probe [--json]              # 终端/图形/背景/单元格/音频后端/路径/kitty_z 判定
ymp --terminal-guide              # 打印终端安装引导（brew 命令/链接/tmux 提示）
ymp --print-default-config        # 打印完整默认 config.toml
ymp --render                      # 新版 TUI 离屏文本渲染；YMP_RENDER_W/H 指定尺寸
ymp <dir> --selftest              # 旧版兼容自检路径
YMP_DEBUG=1 ymp ...               # 调试日志（守护进程日志/调试 info）
```

- **当前验证状态**（macOS arm64，rustc 1.100.1，2026-12-29）：
  - `cargo test --all-targets -- --test-threads=1`：**762 个单元测试 + 8 个 `tests/background_ui_render.rs` + 2 个 `tests/cli_daemon.rs` + 3 个 `tests/playlist_tiles_render.rs` + 4 个 `tests/tui_mouse_pty.rs` + 21 个 `tests/tui_render.rs`，共 800 个全部通过、0 失败**（在线测试全部使用本地 fake / 无真实网络，含假 worker 离线测试、凭据不泄漏、缓存清理保护、解析 YRC/翻译、协议 v2 序列化、liked 列表解析与 like RPC 转发等）。
  - `cargo check --all-targets`：通过，**0 warning**（已移除未使用的 `clap` 依赖与频谱 API 死代码告警，公开 API 保留；`picker_preview`/`mini_cover` 模块保留 `#![allow(dead_code)]` 的测试用查询接口）。
- 测试目标：单元测试覆盖 CLI/配置/主题/图形/音频/守护进程/在线/歌词/TUI 状态（含背景新键解析/校验/写回、`BackdropPlan` 自定义优先级与指纹、背景库/上传/命名/重命名/删除、仅背景预览键位与鼠标长按、外观进度条预览、登录 QR 精确编码/尺寸/模态与 toast 防护、8 条外观滑条与音量滑条的键盘/鼠标点击拖动/写回与 5% 步进、dim 0..=100 校验边界、模式连续点击 1–5 乐观更新、音量拖动提交、谱号图标绘制/颜色深度与底部音量滑条/指针映射、舞台叠加在 OnlineDetail/Settings/Help/Search 上并可 Esc 返回、右侧 sheet 与设置子视图背景激活时仅 DIM、picker_preview/mini_cover 引擎缓存/零重传/自有 id 清理及 App want helper、歌单网格几何/命中/渲染、推荐歌单游客流程/generation/错误重试/封面请求、每日推荐/私人漫游详情与登录门禁/错误重载/English 文案、歌单缩略图解码/静默失败/清理/并发上限、`thumbnail_cover_url`、在线新 RPC/回放分类、均衡器 17 个 DSP/引擎/配置测试（位级旁路、±6 dB 频响、preamp、采样率、实时版本切换、虚拟输出路径）、均衡器 RPC 校验/转发/不写配置、设置播放分区 21 行与预设/滑条步进/鼠标拖动/写回+RPC/写回失败/RPC 失败测试、`home_art` 引擎 9 个测试（非 Kitty 零输出、clef 上传复用与清空、cover 异步缓存/失败/槽位切换、绝不出现 `d=A`）、`draw/list.rs` 14 个测试（本地 wall 几何/artist clef、在线网格/封面回退）、舞台布局/关键字幕（加粗与距离渐隐）/控制器/hits 一致性单测、在线 like RPC/协议解析/假 worker 测试、TUI 交互测试（舞台音量按下拖动松开提交、音质轮换入队、收藏守卫/乐观/成功/失败回滚/`R` 刷新、歌词字号间距变化、7 行 sheet 字号调整与 XS 滚动、`home_art_want` 遮挡规则））；`src/online/tests.rs` 含推荐/每日/漫游兼容解析、歌单封面缓存/清理/脱敏与 liked 解析/like 命令；`tests/cli_daemon.rs` 用虚拟音频输出（`YMP_AUDIO_VIRTUAL=1`）验证 daemon 进程级命令与 CLI 信息输出；`tests/tui_mouse_pty.rs` 通过真实 PTY 验证 SGR 鼠标驱动 TUI、在线来源与登录模态保持 UI 响应、bracketed paste 开关、Kitty 背景只上传一次并清理自有 id；`tests/tui_render.rs` 用离屏缓冲验证各断点首页、过小页、舞台（无旧「歌词 / 可视化 / 封面氛围」标签栏、信息块控件存在、封面/频谱/歌词及空歌词/封面关闭）、设置 7 分区与实时预览（含播放分区均衡器 5 断点：132×44/110×30/80×24/60×20/46×12）、弹层/模态背景保留与边框完整、登录二维码精确编解码与过小提示、右侧 sheet 保持走带可见（含 7 行歌词选项 sheet 的字号/显示歌词与 XS 滚动）、XS 舞台歌词区占行 6..=10、文件选择器、在线场景（含 `online_recommended`/`online_daily`/`online_radio`）与登录不泄漏敏感文本；`tests/background_ui_render.rs` 以离屏 `--render` 场景验证外观自定义背景行与进度条预览、背景库面板、mini yazi 上传面板有界居中与预览栏（含纯图片目录的半块回退与 XS 无预览）、命名 / 重命名 / 删除确认面板、仅背景预览无 chrome（132×44 至 46×12）以及 Ctrl+O 全页选择器未被 mini 化；`tests/playlist_tiles_render.rs` 在 5 个断点验证在线「我的歌单」方形网格、文案、选中标记、加载提示与无溢出，以及推荐/每日/漫游场景；`draw/list.rs` 另有本地歌单网格、推荐墙/门禁面板/缩略图回退单测。音频模块在可用声卡环境下运行静音 CoreAudio smoke，无设备时跳过。
- 排查思路：
  - 无封面/封面被遮挡：先 `ymp --probe --json` 看 `kitty`/`kitty_z`；负 z 终端需设 `kitty_z = "on"`；仅支持 iTerm2/blocks 时走回退。
  - 背景不显示：确认协议是否 Kitty、`kitty_z` 是否为 `on`、当前槽自定义图（`background_normal_image` / `background_stage_image`）是否存在于 `backgrounds/` 且扩展名合法、预设是否非 `none`、主题是否显式配置了 `background_image`（优先级：槽自定义图 > 主题显式图 > 预设 > none），以及 `~/.config/ym/ymp/backgrounds/.kitty/` 下的 `bgpreset-*.png` 缓存；在设置 › 外观选一次背景预设、槽图或应用背景库条目会自动开启 `kitty_z`；缺失自定义图会提示一次并回退；仅背景预览在非 Kitty 终端只显示纯 `bg.base` + 提示。
  - 在线不可用：在设置 › 在线确认已启用/已登录；`online_status` 的 `worker_started`/`requests_sent` 可判断是否懒加载；非官方接口可能失效或限流，报错模态会给出原因与重试入口；`YMP_DEBUG=1` 日志不含凭据。
  - 无声音/无声卡：检查 `[audio] device`、`ymp --probe --json` 的音频后端与 `YMP_DEBUG=1` 日志；输出缓冲请求会自动夹取到设备范围。
  - 找不到会话：`ymp sessions` 查看运行中的会话与 socket；`--session` 名称需匹配校验规则；旧 v1 客户端/守护进程会被协议 v2 拒绝，重启会话即可。
  - 配置错误：错误信息含 `file:line: key`；可用 `--config` 验证单文件配置。

## 10. 构建与分发

- Rust `edition = "2021"`，`rust-version = "1.95"`，macOS 13+；`cargo build --release` 生成单一二进制 `ymp`（包含守护进程与 TUI 客户端角色，无额外安装文件）。
- `./install.sh`：构建 release → 写入目标目录临时文件 → 自检可执行 → 原子 `rename` 替换 `~/.local/bin/ymp`（不原地覆盖运行中守护进程映射的旧 inode，避免 macOS 代码签名失效导致 `Killed: 9`）→ 校验安装后版本并提示仍在运行的旧会话；`YMP_INSTALL_DIR` 可更改目录。
- `./release.sh`：生成 `dist/ymp-<版本>-<架构>.tar.gz`（二进制、`README.md`、`LICENSE`、`INSTALL.txt`）及 SHA-256；只构建当前架构，Intel/交叉编译需在对应目标执行。
- 从浏览器下载的二进制需先 `xattr -c`；版本号来自 `Cargo.toml`（当前 `0.0.3`）。
- 第三方与许可：在线网络层使用 CRIA（`cria-api` 0.1.2，MIT，<https://github.com/alpaca-herd/cria>）；`qrcode` 0.14 生成二维码矩阵；未复制 CNMPlayer（AGPL-3.0）代码。MITNC-1.0 仅适用于本项目作者拥有版权的工作，依赖 crate 遵循各自许可。

## 11. 已知限制与验证状态

- 仅 macOS 13+；无跨平台适配。
- **真实在线路径未手测**：真实网易云账号/网络下的登录（二维码/邮箱/短信/Cookie）、搜索、播放、下载、缓存清理尚未手工验证；自动化测试全部为本地 fake / 无真实网络。非官方接口可能随时失效、限流或触发风控。
- **终端手工矩阵待验证**：真实 Kitty/Ghostty/WezTerm 的负 z、双背景与自定义图位置 / 缩放 / 明暗实时重传像素、mini yazi 预览图位置（c=/r= 与留空区域对齐）、底部迷你封面 z=0 覆盖谱号占位图与切歌/隐藏删除、谱号图标真实终端颜色/4×2 小尺寸辨识度、歌单真实封面半块缩略图（Truecolor）、首页 Kitty 高清 tile 图层（512 谱号 PNG / 歌单封面）、舞台单栏歌词新布局与收藏/音质/音量控件真机手感、底部音量滑条与均衡器滑条真机手感、Blocks 半块封面、iTerm2 内联图覆盖、tmux/SSH 下行为需手工验收；真实手机扫描登录二维码（含小窗 60×20 / 46×12 与 `NO_COLOR` 终端）需真机确认；仅背景预览的鼠标按住手感需真机确认；真实 CoreAudio 可听输出（含均衡器听感/瞬态）与设备热插拔仅做了静音 smoke/虚拟注入/离线数学验证；旧版 macOS 的 Opus 支持取决于系统 AudioToolbox。
- **在线推荐/每日/漫游/封面已接入但未真实联调**：推荐歌单（`personalized`）、每日推荐（`recommend_songs_v1`，协议/解码错误时降级 `recommend_songs` 一次）、私人漫游（`personal_fm`）与歌单封面缩略图已接入 Service/协议/RPC/UI，并带解析兼容路径、登录门禁、错误状态、封面失败回退与缓存清理；但这些真实接口的 JSON 包装形状/加密/风控未用真实账号验证，可能失败；每日/私人漫游需登录；在线歌单/推荐歌单（Kitty 下由首页高清 tile 图层显示 ≤512px 封面 PNG；非 Truecolor 回退 24×24 半块缩略图，其余回退谱号），当前播放远程曲封面仍经 `online_cover`；歌单封面缓存清理与在途请求存在极小竞态（清缓存后旧回调解码失败会记 failed，刷新列表/`R` 可重试）；AAC 256k 转码为 P1 占位（请求返回暂未支持），不内置 FFmpeg；单曲下载暂无独立入口（详情「下载全部」）；`status --json` 暂无 provider/来源/音质字段（仅 `buffering` 等）。
- **在线收藏/喜欢未真实联调**：舞台收藏芯片经 CRIA `likelist`（POST `/api/song/like/get`）与 `song_like`（POST `/api/song/like`）及 `online_liked_songs` / `online_set_song_like` RPC 接入；liked 列表登录且当前为网易云远程曲时按需拉一次，失败静默并停止重拉（舞台 `R` 重试）；本地曲/未登录不可收藏（仅提示）；收藏状态仅舞台展示，列表页无喜欢标记；真实接口响应形状/风控/加密未用真实账号验证，可能失败。
- **首页高清 tile 图层限制**：仅 Kitty 协议生效，非 Kitty / 无图形协议仍半块谱号与 24×24 RGB 缩略图回退；Clef 以 512×512 PNG 在 Kitty z=0 层显示；全页/模态隐藏，右侧 sheet 仅保留左侧不重叠 tile；歌单封面 URL 为 `param=512y512`，增加少量下载体积；封面失败按歌单 id+路径与文件版本只报一次。
- **舞台限制**：`[lyrics] font_size` 字号档位以条目行距/留白与可见行数体现而非真实字形像素缩放；默认 medium 行距比旧版更宽；XS 信息/歌词区紧凑；`stage_cycle` 默认空闲但保留动作兼容；C 窄高时封面高度/频谱自适应收缩（C 15–19 行紧凑 6 行、C 52×15 无频谱）；`online_toggle_current_like` 仅当前远程曲，收藏芯片点击在本地曲/未登录时仅提示。
- **在线遗留项（L7）：`timeout_secs` 配置化 / Cargo feature 裁剪尚未完成（强制登录取消后的 worker 回收已实现，但需 UI 在关闭/取消登录时发送 `online_login_qr_cancel`）。
- `crossfade_ms > 0` 未实现（P1），启动/更新设置时告警并回退 gapless；`mix_queue` 写回配置后需重启会话生效。
- **均衡器限制**：仅 `s` 设置页（播放分区）可调，无快捷键/菜单/CLI 入口；默认关闭，关闭或全 0 dB 且前级 0 时位级旁路；开启后不再 bit-perfect；10 段 RBJ peaking Q≈1.4 + 前级，频点 ≥ Nyquist 自动跳过，仅处理立体声 L/R；DSP 顺序 ReplayGain→EQ→音量/暂停淡出→硬限幅；`configure` 在版本变化时重置滤波状态，**未做系数平滑/交叉淡化与软限幅**，快速大幅调参可能有轻微瞬态，削波防护依赖降低前级；内置预设曲线含 0.5 dB 中间值，滑条以 1 dB 步进/显示（首次步进吸附整数 dB）；窄屏（80×24/46×12）预设 chips 截断，靠后预设（如 Custom）可用 `h`/`l` 切换但鼠标不可点；daemon `set_equalizer` 不持久化、不写配置、不广播 status（由 TUI 写回并发送）；真实 CoreAudio 听感与性能未手测。
- `kitty_z = "auto"` 白名单目前为空（实际按 off）；负 z 封面零重传与双背景需显式 `kitty_z = "on"`；背景在非 Kitty / `kitty_z=off` / iTerm2 / Blocks 下跳过并提示；自定义图缺失时回退显式图/预设并提示一次；首次生成预设或主题/尺寸/预设/自定义图参数变化时同步渲染，超大画布可能短暂停顿；预设不可调位置/缩放/适应（仅自定义图可调，预设可调 dim/明暗）；仅支持 dim 烘焙压暗，无透明遮罩；46×12 英文登录标题不再重叠（右侧「4 ways」提示省略），背景库在 XS 档行数有限但可滚动；`picker_preview` 无 `on_resize`（依赖运行期 cell 像素尺寸不变，若未来支持动态重探需重建引擎），迷你封面失败按 `(cover_id, px, rect, proto)` 记忆一次，预览失败按文件版本记忆一次；两个新引擎的真实 PNG 上传在 `frame()` 的 sync 阶段写入 `self.out`，依赖事件循环轮询（最长 100ms）落地，未按 Loading 状态加速 poll。
- 系统 Now Playing / 媒体键集成尚未实现（`[integration]` 预留）；`notifications` 仅预留。
- 终端不上报无按键移动，故无 hover 悬停态；46×12 为最小可用尺寸，窄屏下设置页标签可能截断（可滚动操作）；mini yazi 上传面板在 XS 档仅显示少量列表行且无预览栏（键盘仍可完整操作）；模态打开时 toast 不显示（避免覆盖二维码与面板边框）；滑条拖动中仅更新内存并在松开时写回（未收到 Up 时由下一次按下/切层清理）；设置页背景缩放/X/Y 滑条对预设槽也始终可调并写回（不阻止，仅预览模式提示不可调位置）；播放分区均衡器写完配置后若 RPC 失败，配置保留并仅 warning；无损解码不等于独占 bit-perfect 输出。
- 平台范围：不做 Spotify / Apple Music / YouTube Music 等商业海外平台；后续仅计划非 DRM 自有源（Subsonic/Navidrome、Jellyfin/Emby、WebDAV、网络电台）。
- 旧 `app.rs/ui.rs` 等与 `--selftest` 保留为兼容/历史路径；新版日常入口为新 TUI 与守护进程。`cargo check --all-targets` 为 0 warning。
