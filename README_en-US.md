# ymp

[中文](README.md) | English

**Docs:** [Technical Documentation](docs/en-US/technical.md) · [Copyright & License](docs/en-US/license.md)

ymp 0.0.3 is a music player for the macOS terminal: local-first, with a background daemon that keeps playing while the TUI is just a UI you can detach from and reattach to at any time. The interface is rebuilt as "Cloud II": a cover-gallery home, a full-width transport, a full-window stage and three disciplined overlay forms. v0.0.3 adds an optional NetEase Cloud Music online source (off by default, lazily loaded): four sign-in methods, online search and playlist/album/artist browsing, lossless / Hi-Res playback, word-by-word lyrics with translation, caching and downloads. The local library, playback and local lyrics remain intact.

> **Screenshot note**: The images below are real terminal screenshots of the v0.0.3 "Cloud II" UI (macOS terminal, midnight theme with custom backdrops, 1920×1206 originals compressed to 1600px WebP; the nickname, playlists and tracks come from the demo account). English docs reuse the Chinese screenshots. The remaining legacy files under `docs/en-US/images/` (`normal` / `s-full` / `setting` / `cli-help` / `tui-help`) are 0.0.2 screenshots kept for history only.

## Screenshots and promo video

![ymp 0.0.3 local home (Cloud II)](docs/en-US/images/home.webp)

*Local: top bar + three feature cards + artist cover wall (clef icon) + full-width transport; midnight theme with dual backdrops*

![ymp 0.0.3 NetEase online home (My playlists)](docs/en-US/images/online.webp)

*NetEase: signed-in online home with Daily picks / Personal radio / My playlists cards and a real cover grid*

| Stage (`Ctrl+F`) | Settings › Appearance |
| --- | --- |
| ![Stage](docs/en-US/images/stage.webp) | ![Settings › Appearance](docs/en-US/images/settings.webp) |
| *Left: cover, spectrum, metadata, volume / like / quality; right: centred lyrics with fade* | *Theme/language, dual slot backdrops and custom images, eight sliders and live preview* |

[![ymp 0.0.3 promo video](docs/media/poster.webp)](docs/media/ymp-code-video.mp4)

*Promo video (62.5 s, 1920×1080 source transcoded to 1280×720 H.264/AAC, about 2.8 MB, with code-synthesised soundtrack and SFX): [ymp-code-video.mp4](docs/media/ymp-code-video.mp4)*

## How it works

- Written in Rust (`rust-version = "1.95"`), UI drawn with ratatui 0.29 / crossterm 0.28; **macOS 13+ only** (developed and verified on Apple Silicon).
- **Background sessions**: each session has its own daemon (Unix socket + JSON Lines protocol, currently protocol v2, which rejects legacy v1 handshakes). Closing the UI (`q` / `Ctrl+C`) detaches while playback continues; running `ymp` again reattaches automatically; snapshots keep queue, position, volume and mode. Remote tracks enter the same queue and snapshots under the identity `online://netease/song/<id>`.
- **Audio engine**: Symphonia decoding plus macOS native AudioToolbox for ALAC; cpal / CoreAudio output; lock-free SPSC ring buffer and separate spectrum tap; decoder worker for preloading and gapless transitions, windowed-sinc resampling, ReplayGain, a 10-band graphic equalizer (off by default, tuned only inside Settings via `s`, with 8 presets/preamp and live runtime updates), perceptual volume curve, multichannel downmixing and device selection. Online lossless / Hi-Res is usually FLAC decoded by Symphonia (`sample_rate = auto` or resampling; lossless decoding is not exclusive bit-perfect output).
- **Library**: directories / single files / `.m3u8` input, persistent index cache reused incrementally by path+mtime+size, cover payloads never read during scanning; home cover gallery (Albums / Artists / Playlists / Folders shelf), live filtering, sorting, local playlists and local `.lrc` / embedded lyrics.
- **Online NetEase (first online source)**: the network layer is provided by CRIA (`cria-api` 0.1.2, MIT license) running on a dedicated compio worker thread. Nothing is loaded or sent by default; the worker starts lazily on sign-in or the first online action. Only the user's own account and ordinary unencrypted streams within API permissions are used (see the compliance boundary below).
- **Graphics and visuals**: Kitty graphics covers (negative-z layering so overlays cover them cleanly), iTerm2 inline images and half-block (Blocks) fallback; four built-in themes `midnight / paper (default warm paper) / glass / amber` plus `auto`; 8 spectrum styles with a live preview in Settings; a Kitty home high-resolution tile layer (z=0: embedded 512×512 clef PNG and asynchronously loaded, ≤512px-encoded playlist cover PNGs; zero output off Kitty / outside home); normal / stage dual backgrounds (procedural presets, or a custom image per slot with independent fit / scale / position / dim; in-Settings background library, mini yazi upload with naming, and backdrop-only preview).
- **TUI "Cloud II"**: base home + full-width transport, three overlay forms (full-window page / centered modal that dims but keeps the backdrop visible / right sheet), 7-section Settings (Appearance with eight 5%-step sliders, live progress-bar style preview and backdrop-only preview; Playback volume slider and 10-band equalizer), full-page help, command palette, Search and Detail pages, yazi-style file picker (the mini upload panel has a Kitty image preview), terminal guide, responsive L / M / S / C / XS breakpoints (minimum 46×12) and full / lite / off motion levels; mouse and keyboard are both first-class.

## Features

### Sessions and background playback

- Start or attach a daemon by session name (`--session NAME`, default `default`); sessions are isolated from each other.
- `q` / `Ctrl+C` closes the UI while playback continues in the background; `Ctrl+Q` or `ymp quit` stops playback and ends the session.
- Snapshots live in `~/.local/state/ym/ymp/` and restore queue / position / volume / mode (paused by default); with no UI and no playback for `session.idle_exit_secs`, the session exits automatically.
- The CLI can remotely control a running session (play/pause/next/prev/seek/volume/status/quit); online downloads and caching continue in the background session, and progress/state is visible again after reattaching.

### Library and browsing

- Recursive/single-level local scanning; single audio files and `.m3u8` playlists are accepted; hidden directories and common unrelated directories are skipped.
- Reads title, artist, album artist, album, disc number, track number, year and duration; missing tags fall back automatically (title = filename, album = folder name, artist = Unknown Artist).
- Home cover gallery: local shelf tabs (Albums / Artists / Playlists / Folders; `Alt+1`–`Alt+4` jump directly to All/Albums/Artists/Folders), cover wall (album drill-down), the Playlists tab as a grid of square cover tiles with name/track-count captions below, playlist strip and three feature cards (Continue / Recent / New); **folder, default album and artist tiles use an embedded alto-clef icon (from the supplied SVG: dark rounded square + cream clef), also used for the stage no-cover placeholder and the transport mini-cover placeholder**; online shelf tabs are described under "Online music".
- Search page (`/`): live local filtering with scope chips (All / Tracks / Albums / Artists); `Enter` plays, `e` queues next, `a` appends to the queue, `i` opens details.
- `o` cycles sorting for this UI session only (default album → artist → title → year → path → track).
- Playlists: open / play / delete / save the current queue or library as `~/.config/ym/ymp/playlists/*.m3u8` (with overwrite confirmation); playlists containing online tracks keep their `online://` identity across save/load (metadata and cache scope for online entries are P1; offline uncached entries are kept but not playable).

### Queue and playback modes

- The queue is separate from the browsing list: `Enter` replaces the queue with the currently visible list and plays; `e` plays next, `a` appends, `x`/`Delete` removes, `K`/`J` moves within the queue, `Ctrl+U` clears (confirmation modal).
- The queue is a right sheet (`v` or transport/top-bar entry) with two-line rows: line 1 = source tag (`L` / `C` for local/cloud) + title + duration; line 2 = state (resolving / caching progress / prefetching next / cache hit / failed & kept).
- Five presets: `seq`, `rev`, `shuffle` (no repeats per round, current track pinned first), `one`, `all` (`1`–`5`); `r` cycles repeat separately; `prev` prefers real playback history.
- Failed local tracks are skipped with a notice; once consecutive failures reach the queue length playback stops with the error preserved instead of looping forever; output device errors never skip tracks. **Remote (online) errors never auto-skip**: the queue entry is kept and a structured error with a retry entry is shown.
- Local + online tracks are mixed by default (`[playback] mix_queue = true`); when disabled only local tracks are queued. Writing this switch tells you "takes effect after a session restart".

### Audio

- Formats: `mp3 / flac / m4a(AAC/ALAC) / aac / wav / aiff / ogg / opus` etc. (depending on Symphonia and macOS system decoding; ALAC uses native AudioToolbox).
- Gapless playback and next-track preload, audible-position/device-latency-aware end detection, decoder-reusing precise seek, windowed-sinc resampling, ReplayGain (track/album, preamp, clipping protection), perceptual/linear volume curves with smooth mute, multichannel downmixing.
- Output device selection, fallback to the default device when missing and recovery when the default device changes; buffer requests outside device limits are clamped automatically.
- The spectrum is computed and pushed by the daemon only while a UI is connected and playback is active (1024-point FFT, log bands, configurable bands/rows/style/fps/smoothing/peaks/mirror); no CPU is spent when paused or without a UI.
- Online playback chain: resolve the requested tier → fully cache audio locally for that tier → hand it to the existing decode engine; next track is prefetched; cache hits skip audio URL requests; online FLAC (`lossless` / `hires`) plays, seeks and gapless directly.

### Lyrics

- **Local lyrics**: automatically loads a same-folder same-stem `.lrc` (case-insensitive) or embedded lyrics (Vorbis / ID3 USLT / MP4 lyrics); supports multiple timestamps, `[offset:]`, mixed CJK/Latin text and plain-text fallback.
- **Online lyrics**: `lyric_new` provides `yrc / ytlrc / tlyric / lrc`; YRC comes in two encodings (LRC style `[start,dur](start,dur,0)word...` and per-line JSON), plus enhanced LRC (`<mm:ss.xx>` word tags); translation prefers `ytlrc` then `tlyric`, aligned within ±120ms; ordinary parentheses are preserved; missing word timings are never fabricated (falls back to whole-line).
- **Stage lyrics**: word-by-word colouring, ~220ms fade-in for the current line, **only the active playing line is bold** (the current line's translation stays regular), horizontal scroll for long lines, whole-line sweep for plain LRC, empty state when no lyrics; the visible lines above/below are computed dynamically from the right column height to fill the available height, with the current line and its translation vertically centred; surrounding lines fade by distance (distance 1 LyricsPast/LyricsFuture, distance 2 TextSecondary, distance ≥3 or outermost visible rows TextMuted + DIM); the default line spacing is wider than before, `[lyrics] font_size = "small|medium|large"` (default medium; 0/1/2 blank rows between entries; terminals cannot change glyph pixel size, so the font-size step is expressed through line spacing/whitespace and the number of visible lines); pause/seek recompute immediately; configurable via `lyrics.word_lyrics` / `translation` / `font_size` / `offset_ms` / `lyrics_follow` / `lyric_frame_divisor`.
- `y` cycles four stage states: words + translation → words → whole line → off; `l` opens the lyrics options sheet (7 rows: word-by-word lyrics, translation, font size, lyric offset, follow lyrics, frame divisor, show lyrics; scrolls on small terminals; on other pages `l` jumps to Settings › Lyrics).
- Cache: `~/Music/ymp/cache/netease/lyrics/<id>.json` (empty lyrics are never cached); downloading an unencrypted track writes a same-stem `.lrc` sidecar.

### Online music · NetEase

- **Lazy loading and off by default**: `[providers.netease] enabled = false`. By default no online worker is created and no network request is made; the worker is lazily started when enabled in config or when the user signs in / performs an online action; `online_status`, auth state, config write-back, cache hits and local cleanup never start the worker. Public content can be browsed/searched anonymously when signed out (restricted operations return a sign-in hint from the API); signing out deletes credentials and writes `enabled = false`.
- **Four sign-in methods**:
  - QR code (ANSI half-block QR drawn exactly 1:1 per module — never resampled or cropped — with fixed high-contrast dark/light colours (Truecolor / 256-color / ANSI16 aware); the tab chrome and margins narrow with the terminal, and when space is insufficient a bilingual hint is shown instead of a broken QR; polled about every 1.4s; `r` refreshes, `Esc` cancels, expiry is reported; QR code and key are never logged);
  - Email/account + password (masked input; error codes map to messages such as "wrong account or password");
  - Phone number + SMS captcha (60s resend cooldown; captcha is never logged);
  - Cookie import (only `https` NetEase domains; validated via `login_status` before saving; errors never echo the content).
- **Account**: shows nickname, membership / VIP hints and state after sign-in; expiry is reported inline with a re-login entry. Settings › Online enables/disables the source, switches quality, signs out, and opens the privacy / disclaimer note.
- **Browsing**: online search (songs / albums / artists / playlists, paginated, 30 per page, submitted with Enter, cancellable, loads more at the end); **Recommended playlists** (`personalized`, browsable as a guest, square cover grid with real cover thumbnails, `Enter` opens playlist detail); **Daily picks** (sign-in required, `recommend_songs_v1`, falling back to `recommend_songs` once on protocol/decode errors; clicking the tab or the home Daily card opens today's picks detail page with Play all / Queue all / Download all and `R` reload); **Personal radio** (sign-in required, `personal_fm` → `/api/v1/radio/get`; clicking the tab or home card opens a Personal radio detail page; re-open/`R` fetches a new batch); My Playlists (paginated, shown as square cover tiles with name and creator · track-count captions below); playlist detail and tracks; album detail; artist detail (hot songs / songs / albums). Online home shelf: Recommended playlists / Daily picks / Personal radio / My playlists all work (signed out, Daily/Radio show "Sign in to unlock" and `Enter` opens sign-in; guests can still browse Recommended playlists and search); `Albums` / `Artists` tabs open online search with that scope.
- **Real playlist cover icons**: Recommended and My playlists tiles use the `coverImgUrl` returned by the API — the online worker fetches and caches covers (URL `param=512y512`; cache `~/Music/ymp/cache/netease/covers/playlists/<id>.<ext>` unchanged, included in cache usage/eviction/cleanup); on Kitty terminals the home high-resolution tile layer (`HomeArtEngine`, z=0) shows the asynchronously read, tile-pixel-scaled (longest edge ≤512px), PNG-encoded cover (16 cached), while non-Kitty / non-Truecolor still decodes a 24×24 RGB thumbnail drawn with half blocks; at most 6 cover requests run at once and covers are requested lazily for the visible window; missing cover / loading / failure / non-Truecolor falls back to the clef icon (no error toast; reloading the list or pressing `R` retries).
- **Quality**: five basic tiers `standard / higher / exhigh / lossless / hires` (default request `hires`); special tiers `jyeffect / vivid / sky / dolby / jymaster` are shown dynamically only when the API confirms/returns them, are experimental, and fall back with a hint when decoding is unsupported. The requested tier is sent as-is; actual tier/format/bitrate/size are read from the response; downgrades are flagged `downgraded` with a notice and never silently rewrite the preference.
- **Formats**: the actual response format is kept (`mp3 / flac / m4a / aac / wav / ogg / opus` are supported; encrypted/DRM names such as `.ncm` are rejected outright). `lossless` / `hires` usually return FLAC.
- **Error reporting**: structured hints for sign-in / VIP / copyright / region / empty URL / downgrade / rate limit / timeout / offline / storage (`online_notice` and the error modal); remote errors never auto-skip — the queue entry stays, `r` retries or `n` moves to the next track.
- **Cache**: under `~/Music/ymp/cache/netease/`: `audio/<id>/<quality>.<ext>` + `meta.json` (no cookie / signed URL), `covers/<id>.<ext>`, `lyrics/<id>.json`, `tmp/`; writes go through `tmp/.part.<pid>.<unique>` → atomic `rename`; orphan `.part` files are cleaned on startup; eviction by `max_size_mb` (default 2048) and `max_age_days` (default 30) while protecting the current track, next track, pending resolution, prefetch and in-flight download folders; clearing the online cache never touches `downloads/` or the local library.
- **Downloads**: `~/Music/ymp/downloads/netease/<artist>/<album>/<disc>-<track> <title>.<ext>`, with `cover.<ext>` and a same-stem `.lrc` (unencrypted, savable content only; VIP / encrypted / unsupported items are skipped with a reason); folder and file names are sanitized and duplicates get numbered suffixes; missing `disc`/`track` are zero-padded. Entry points are "Download all" in playlist/album details (with a confirmation modal); the download queue and failed-item retry live in the Downloads & Cache sheet (`d` on home or stage) and Settings › Cache. There is no separate single-track download entry yet.
- **Transcoding and library import**: default `transcode = "original"` keeps the original encoding; `aac` (AAC 256k) is a P1 placeholder (selectable, but requests return "not supported yet"; no FFmpeg is bundled). `add_to_library = false` means downloads are not added to the local library automatically; when set to `true`, a successful download adds the downloads directory to the library roots and triggers a rescan (existing roots are kept).

### Themes, colors, dual backgrounds and spectrum

- Four built-in themes: `midnight` (Tokyo Night), `paper` (Gruvbox Light warm paper, **default**, `bg.base = #FBF1C7`), `glass` (Rosé Pine, transparent-terminal friendly, `bg.base` not painted), `amber` (amber CRT monochrome).
- `theme = "auto"` picks `theme_auto_dark` / `theme_auto_light` (default midnight / paper) from the OSC 11 terminal background; an unanswered probe leans dark.
- Custom themes: `~/.config/ym/ymp/themes/<name>.toml` may override 35 semantic tokens (`[bg] [text] [accent] [state] [border] [spectrum] [lyrics] [progress] [hint]`), with 256-color/ANSI16 fallbacks, `NO_COLOR` and `icons = auto|unicode|nerd|ascii`.
- **Dual backgrounds: presets or custom images (independent per slot)**:
  - Normal background `[graphics] background_normal`: `yun` clouds (default) / `shan` mountains / `xing` star chart / `none`; stage background `background_stage`: `spot` spotlight (default) / `aurora` / `star` sea of stars / `none`. Dim `background_dim_normal` (default 35) / `background_dim_stage` (default 50): config accepts 0..=100 and Settings adjusts it with a 5%-step slider (applies to both presets and custom images; legacy level values remain valid).
  - **Custom slot images**: `background_normal_image` / `background_stage_image` hold a plain file name inside `~/.config/ym/ymp/backgrounds/` (png / jpg / jpeg / webp; path separators, `..` and hidden names are rejected); empty means the slot's preset. Each slot has its own `background_{normal,stage}_fit` (`cover` default / `contain` / `stretch` / `center`), `background_{normal,stage}_scale` (0.1..=10.0, default 1.0; shown as 10%–1000%) and `background_{normal,stage}_x` / `_y` (-100..=100, default 0). Normal and stage can use different images and are never synchronised.
  - **Appearance sliders** (Settings › Appearance, 5% steps; `h`/`l`, `←`/`→` or mouse click/drag): Home/Stage dim 0–100%, Home/Stage scale 10%–1000% (5% steps), Home/Stage X/Y -100–+100 (5 steps); backdrop-only preview also uses 5% steps for `[`/`]` and `h`/`l`.
  - Precedence: **custom slot image (existing file, valid name) > explicit theme TOML `background_image` > that slot's preset > `none` (plain `bg.base`)**. A missing custom image falls back safely and reports "background image missing · using preset" once.
  - Presets are rendered procedurally and deterministically from theme tokens (no browser/JS/RNG), with dim baked directly into the image, cached by theme name + token fingerprint + preset + dim + pixel size under `backgrounds/.kitty/bgpreset-*.png`. Custom images are keyed by file name + content fingerprint + fit / scale / x / y / dim + canvas and are re-baked and re-uploaded when parameters, the file or its name change.
  - The normal background is used by the base page and the left of right sheets; the stage background only by the stage full-window page; the legacy `background_fit` only applies to explicit theme images, while presets always adapt as cover.
  - Backgrounds are full-window Kitty negative-z image layers (not punched through; opaque cells naturally cover them); they require a Kitty terminal with `kitty_z = "on"`. Blocks / non-Kitty / `kitty_z=off` skip the background with a notice. Any background write-back (preset, slot image, library selection, preview adjustments) automatically writes `kitty_z = "on"` back with comments preserved.
- **Background library and mini yazi upload** (Settings › Appearance):
  - New rows "Normal background image" and "Stage background image" show the current file name or "not selected"; `Enter` opens that slot's background library (a centered panel inside Settings, not a full page; each slot has its own list). The library lists only direct images in `backgrounds/` (hidden entries, `.kitty`, directories and non-images excluded): `j/k`, `g/G`, `PgUp/PgDn` select; `Enter/Space` or single/double click applies to that slot and writes back; `u` uploads; `r` renames; `d/Delete` deletes (with confirmation); `Esc` returns. Choosing a preset chip only clears that slot's custom image.
  - `u` opens the **mini yazi upload picker** (reusing `FilePicker` capabilities inside a small centered panel: width `min(cols-4,72)`, height `min(rows-4,18)`, never a full page). From C upward (panel inner width ≥54) it has a **preview column** on the right: on Kitty terminals a dedicated Kitty image layer (z=0, own image id) shows a real preview of the selected image — async decode, longest edge clamped to 1024px, the last 8 thumbnails cached, own image deleted when changing folder, closing or opening the naming modal; non-Kitty Truecolor falls back to a half-block pixel preview, and XS 46×12 has no preview column. Choosing an image opens a naming modal (default source stem, fixed extension, typing / paste supported, validation for empty, >64 chars and illegal characters; an existing name asks for a second `Enter` to overwrite; source == target skips copying). Confirming copies to `backgrounds/<name>.<ext>` and writes the current slot; `Esc` steps back one level at a time.
  - Rename keeps the extension, asks twice on conflicts and updates old references in both normal and stage slots; deleting a referenced image clears the slot references; all operations only touch valid regular files inside `backgrounds/`.
- **Backdrop-only preview**: in Settings › Appearance pick Normal or Stage on the "Backdrop preview" row and press `Enter/Space` (or hold the row/chip with the mouse) to enter a full-screen preview that shows only that slot's real background and hides every piece of UI chrome (Kitty negative z reveals the image; non-Kitty shows plain `bg.base` + a minimal bottom hint). `Esc`/`s`/`Enter` exits back to Settings keeping the row and slot, `Tab` switches slot; for a custom image `←/→` adjusts x ±5, `↑/↓` adjusts y ±5, `[`/`]` adjusts scale ±5% (0.05, 10%–1000%), `f` cycles fit and `h/l` (or `-`/`_`, `+`/`=`) adjusts that slot's dim ±5% (clamped 0–100); every adjustment is written back and re-baked / re-uploaded immediately. With a preset or no custom image, position / scale / fit keys report "preset position is fixed · choose a custom background first" (dim still works).
- **Live progress-bar style preview**: the bottom of Settings › Appearance always shows a sample bar of the current style (`scale` / `bar` / `minimal`) with sample elapsed / total time, redrawn immediately with theme, time format and selection (full on L/M/S/C, a single compact line on XS).
- **Imported theme background images** (since 0.0.2): theme TOML top-level `background_image / background_fit / background_scale / background_position / background_x / background_y / background_dim`; sources live in `~/.config/ym/ymp/backgrounds/`, transcode cache in `.kitty/` next to it; a custom slot image takes precedence over it.
- **Spectrum**: 8 styles `caps` (default) / `bars` / `mirror` / `dots` / `blocks` / `wave` / `vector` / `rings` (legacy `peaks` maps to `caps`); `spectrum_bands` 16–64 (default 32), `spectrum_rows` 4–8 (default 7), `spectrum_smoothing` 0.2/0.5/0.8 (default 0.5), `spectrum_fps` 15/30/60 (default 30), `spectrum_peaks` on by default, `spectrum_mirror` off by default, `spectrum` master switch. On the stage the spectrum sits directly under the cover at exactly the cover's width; Settings › Spectrum includes a live preview; `b` cycles styles.
- **Motion levels**: `[ui] animations = "full"` (default) / `"lite"` / `"off"` (`reduce_motion = true` is an equivalent alias); `full` / `lite` run continuous motion at `spectrum_fps` and `lyric_frame_divisor`; `off` makes layer changes instant, freezes the spectrum and avoids idle redraws.

### Playlists, command palette and help

- Playlists right sheet (`Ctrl+P`): view, play, delete; missing-track counts are reported. Saving the queue (`Ctrl+S`) is a centered modal asking for a name, with a stacked overwrite confirmation when the name exists; the library can be saved as a playlist too.
- Command palette (`Ctrl+K`): centered modal (the base UI stays visible and dimmed; only the panel itself is solid) with clickable category chips (All / Actions / Tracks / Playlists / Themes), right-aligned shortcut labels, filtering, wheel and single/double click.
- Help full page (`?` / `h`): two columns and six groups (Playback, Stage & side column, Summoned layers, Layer & lists, Session, Mouse & focus), generated dynamically from `effective_keymap()`, bilingual.
- `≡` menu (`m`): a right-sheet list of clickable entries (stage, search, queue, settings, help, command palette, playlists, save, picker, downloads & cache, lyrics/spectrum options, source switch, guide, detach, quit), giving every shortcut a mouse path.

### TUI "Cloud II"

- **Three-layer world and three forms**: base page (home cover gallery + full-width transport); full-window pages (stage, settings, help, search, details, file picker, terminal guide; the stage can stack above details/search/help/settings and `Esc` returns to that page); centered modals (four sign-in methods, errors, confirmations, save queue, download all, cleanups, command palette) — like right sheets and Settings subviews (background library / upload / naming / delete confirmation) they only dim and never clear the base layer: normal themes use `BgScrim + DIM`, and **while a Kitty background image is active only `DIM` is applied (no opaque background colour), so the backdrop stays visible**; only the panel itself is solid, with a one-cell wide-character guard around modals so borders stay intact; right sheets (queue, playlists, downloads & cache, ≡ menu, lyrics options, spectrum options). `Esc` pops layers; same-level hotkeys replace the top layer; modals close only via buttons / `Esc` / confirm keys.
- **Home cover gallery**: one-row top bar (`♪ ymp · session · state`, source capsule `Local / NetEase`, account, `/ search`, `≡ menu`); seven time-based greetings ("Good morning, night voyager." / "Still awake?"); three feature cards (online: daily picks / radio / my playlists, with real signed-in/out wording instead of placeholders); shelf tabs; cover wall (L 6×2, M 6×1, S 5×1, C 3 columns, XS 4 tiles); the local Playlists tab and online My playlists / Recommended playlists tabs are grids of square cover tiles with playlist name / track-count captions below (L 6 columns of 16×8 covers, M 6 of 12×6, S 5, C 3, XS compact strip plus the selected title); local album, folder and artist tiles plus no-cover/no-thumbnail placeholders use the alto-clef icon; on Kitty terminals visible home tiles are overlaid by the `HomeArtEngine` z=0 high-resolution layer (clef tiles upload the embedded 512×512 PNG directly; online playlist tiles with a cover path that has not failed show the asynchronously loaded ≤512px cover PNG; non-Kitty keeps half-block clef and Truecolor 24×24 thumbnail fallbacks; hidden on full pages/modals, and with a right sheet only non-overlapping tiles left of it stay; daily/radio gates, the local playlist grid and track rows are skipped); playlist strip; empty library / scanning / online signed-out, expired, error / Blocks fallback states.
- **Full-width transport**: spans the full terminal width (no side margins); 4 rows at ≥68 columns (top rule + 3 content rows), 3 rows when narrower; mini cover (on Kitty terminals a z=0 dedicated layer renders the real cover cached through CoverCache; until ready/failed/non-Kitty the clef icon placeholder stays), title, time, mini spectrum, transport keys, mode label (clicking cycles presets 1→2→3→4→5→1 seq/reverse/shuffle/one/all with optimistic state; `r` still toggles repeat separately), **visible volume slider** (`70% ━━━●──`: at L/M width 11, a 4-column readout + 6-column track; at S width 7, a 4-column readout + 2-column track; press and drag horizontally, snaps to 5%, commits on release; `0` still mutes), progress bar, status/quality chip and one line of contextual hints; stays visible while a right sheet is open.
- **Stage full-window page** (`Ctrl+F`): **left cover/info column + lyrics-only right column**. On non-XS the two panes are centred side by side: the left pane is about `cols*40/100` wide (at least `cw+2*pad`, right pane at least ~20 columns); cover → same-width spectrum → info block (title, artist·album, source/format/online-cache, progress+time, controls+mode, **volume slider**, **favorite + quality chips**, next track) is horizontally centred in the left pane as a whole block vertically centred in the content area (L/M/S 8 rows; C 15–19 rows use the compact 6 rows: title, artist·album, progress+time, controls+mode, volume, favorite+quality; C ≥20 rows use 8 rows; in narrow-tall C the cover height/spectrum shrink adaptively and C 52×15 has no spectrum); on XS 46×12 the right column's top is a 5-row info block (title+favorite at right, artist·album, meta+quality at right, progress+time, controls+mode + 10-column volume widget at right) with lyrics on rows 6..=10. **Left-pane controls**: a visible volume slider (`音量 70% ━━━●──`, reusing the transport's `footer::draw_volume_widget`/`volume_bar_rect`; press-drag snaps to 5%, release commits a Volume RPC, sharing `model.volume_drag_rect` with the transport drag); the favorite chip (`♥ 已收藏` / `♡ 收藏`; EN `♥ Liked` / `♡ Like`, pending appends `…`; toggleable only for the current NetEase remote track while signed in; local tracks or signed-out clicks only show a hint); the quality chip (`音质 高解析` / `Quality Hi-Res`; clicking cycles through `online.quality_options(cfg.providers.netease.quality)`, calls `online_set_quality` to update the config value and queues `OnlineSetQuality`; the daemon performs the real write-back). **The right column shows lyrics only**: the Lyrics / Visualisation / Cover mood tab bar and the visualisation/mood views were removed; `t` no longer switches the right column (`stage_cycle` stays among the 64 configurable actions but is unbound by default, labelled "右栏切换（已移除）", and unbound actions do not appear in help); the lyrics column uses horizontal padding 2 columns on L/M and 1 column on S/C with horizontal centring, and the current line plus translation are vertically centred as a block. `c` hides the cover (spectrum stays in its column), `y` cycles four lyric states, `z` opens spectrum options, `l` opens lyric options (7 rows, including cycling font size small/medium/large and writing `lyrics.font_size` back), `b` cycles spectrum styles, `R` retries/refreshes the current online media (and resets the liked state so it can be fetched again). Pressing `Ctrl+F` on full-window pages such as playlist details (e.g. tracks inside online My playlists), Search, Help or Settings stacks the stage above that page and `Esc` returns to it; FilePicker, text inputs and modals are not hijacked.
- **Settings full-window page** (`s`): 7 sections — Appearance (21 rows: theme, language, normal / stage background presets, normal / stage background image and background library, fit, **eight 5%-step sliders** (Home/Stage dim 0–100%, scale 10%–1000%, X/Y -100–+100; click/drag or `h`/`l` steps), backdrop preview, motion, progress style with a live sample bar, time format, mouse, hints), Lyrics (7 rows: word-by-word lyrics, translation, **font size** small/medium/large, lyric offset, follow lyrics, frame divisor, show lyrics), Spectrum (with live preview), Online (account, enable, quality, download transcode, add to library, privacy/disclaimer), Playback (21 rows: default mode, **volume 0–100 5%-step slider that writes config and sends a live Volume RPC**, gapless, preload, prefetch, ReplayGain, mixed queue, resume, **Equalizer — the only entry point: on/off, 9 preset chips (Flat / Pop / Rock / Jazz / Classical / Bass / Treble / Vocal / Custom), preamp slider (-12..+12 dB, 1 dB steps) and ten band sliders (31 Hz–16 kHz, -12..+12 dB, 1 dB steps)**), Cache (limits / retention / startup cleanup / clear online cache / download queue and retry / clean downloads confirmation), Keys (read-only key table). Changes apply immediately and are written back to `config.toml` preserving comments (online enable/quality are persisted by the daemon); **equalizer changes first write the 13 `[audio] equalizer_*` keys (on write failure: warning toast only, no RPC), then send the `set_equalizer` RPC to apply live to the audio engine without rebuilding the output stream; no new shortcut/menu/CLI entry is added**.
- **Responsive**: `L ≥104×36`, `M ≥88×26`, `S ≥68×20`, `C ≥52×15`, `XS ≥46×12`; below 46×12 a "terminal too small" page is shown (e.g. 40×10). In small windows you can still play/pause, skip tracks, see progress, and open the queue, command palette, settings and stage.
- **Mouse**: every chip / row / transport / cover / tab / button has a hit area; the transport mini cover opens the stage, the play button toggles, the mode label click cycles the 5 presets, press-dragging the volume adjusts it, clicking/dragging the progress bar seeks; Settings slider tracks set a value on click and support press-drag (commit on release); the blank area of the mini yazi preview column never hits list rows; clicking the left side closes a right sheet, clicking outside a centered modal does not; the wheel only scrolls the top layer; no hover state (terminals do not report button-less motion).
- **File picker** (`Ctrl+O`): yazi-style full page (library folders etc.) with path breadcrumbs, directories first, `/` filter, `.` hidden files, `Ctrl+L` path jump (paste supported), right-side preview/metadata, wheel/single/double click and buttons. Uploading custom background images uses the **mini yazi upload panel** inside Settings › Appearance › background library instead (a smaller centered panel, not a full page; from L/M/S/C its right preview column shows the real image on Kitty and falls back to half-block pixels otherwise; XS shows no preview column).
- **Terminal guide** (`Ctrl+T` / `--terminal-guide`): full page with Homebrew commands and links for Kitty / Ghostty / WezTerm and tmux/SSH hints; shown automatically on first run for unsupported terminals, skipped with `--no-guide`.

## Requirements

- **macOS 13 or newer** (developed and verified on Apple Silicon).
- **Rust 1.95 or newer** (`rust-version = "1.95"`, required by the CRIA / compio stack; developed and verified locally with rustc 1.100.1).
- A terminal supporting the **Kitty graphics protocol** (kitty, Ghostty, WezTerm, etc.) gives the best covers / dual backgrounds / negative-z layering; iTerm2 inline images and half blocks (Blocks) are fallbacks, so any terminal works (`-g auto|kitty|iterm|blocks|off`). Under tmux / SSH negative z is conservatively off; verify manually.
- **No ffmpeg or other external player is required**; online features need a network, but are off by default and never connect on their own.
- `ymp --probe` reports terminal and audio backend capabilities.

## Installation

Requires a Rust toolchain (`rustup` or Homebrew `rust`, `rust-version = "1.95"`).

### Build from source

```bash
git clone https://github.com/masakiyuizzz/ymp.git
cd ymp
./install.sh          # cargo build --release, installs to ~/.local/bin/ymp
```

`install.sh` builds the release binary, writes and self-checks a temporary file in the destination directory, then atomically renames it over `~/.local/bin/ymp`. This avoids overwriting the binary still mapped by a running old ymp daemon in place — truncating it invalidates macOS code-signing pages so every later launch dies with `Killed: 9` (exit code 137). `YMP_INSTALL_DIR` changes the install directory. If old sessions are still running, the script notes that they keep the previous binary until `ymp quit --all` or a session restart.

### Other installation methods

| Method | Command | Requirement |
| --- | --- | --- |
| crates.io | `cargo install ymp` | Rust toolchain |
| Source repository | `cargo install --git https://github.com/masakiyuizzz/ymp` | Rust toolchain |
| Prebuilt archive | Extract `ymp-<version>-<arch>.tar.gz`, `cp ymp ~/.local/bin/`, run `xattr -c ~/.local/bin/ymp` | None |

> Binaries downloaded through a browser carry the quarantine attribute and are killed if executed directly (`Killed: 9`, exit code 137); `xattr -c` is required.

## Usage

```bash
ymp ~/Music                           # open/attach a session and scan the library
ymp ~/Music --play -m shuffle         # scan then shuffle-play
ymp --session work ~/Music            # named session
ymp --probe                           # terminal/audio capabilities
ymp status --json                     # machine-readable status
ymp play ~/Music/Album                # replace the queue and play inside the running session
ymp toggle                            # play/pause toggle
ymp volume 60                         # set volume
ymp next / ymp prev                   # next / previous track
ymp seek +30                          # relative seek +30s
ymp sessions                          # list running sessions
ymp quit --all                        # stop and end all sessions
```

- In the UI, `Space` plays/pauses, `?` opens help, `Tab` switches between Local and NetEase, `Ctrl+F` opens the stage, `q` detaches with playback continuing, and `Ctrl+Q` stops and ends the session.
- Without a path argument ymp uses the current directory (or `[library] default_dir`); directories, files and `.m3u8` playlists are all valid launch targets.
- Online operations (sign-in, search, downloads, cleanup) all happen inside the TUI; the CLI stays streamlined and adds no online subcommands.

## Command line (streamlined)

ymp's CLI is intentionally small; daily use lives in the TUI. Removed legacy commands/options (`queue`, `playlist`, `mode`, `repeat`, `mute`, `stop` subcommands and old flags such as `--config-dir`, `--replace-queue`, `--no-recursive`, `--device`, `--cell-aspect`, `--list-devices`) return a short hint and exit code 2; the capabilities remain available inside the TUI.

### Launch options

| Option | Value | Default | Description |
| --- | --- | --- | --- |
| `[PATH]...` | directories / audio files / `.m3u8` | cwd/config | Library/queue inputs, merged and deduplicated |
| `--session <NAME>` | `[A-Za-z0-9._-]{1,64}` | `default` | Session name; starts one when missing |
| `-m, --mode <MODE>` | `seq` `rev` `shuffle` `one` `all` | `seq` | Playback preset |
| `--volume <0-100>` | 0–100 | config `[playback] volume` (default 70) | Overrides the starting volume when passed; runtime changes go to the session snapshot and are not written back to config |
| `--play` | flag | off | Start playing after building the library |
| `-g, --graphics <BACKEND>` | `auto` `kitty` `iterm` `blocks` `off` | `auto` | Cover backend |
| `--no-guide` / `--terminal-guide` | flag | — | Skip/show the terminal install guide |
| `--probe [--json]` | flag | — | Print terminal/audio/config-path probe and exit |
| `--lang <cn|en>` | `cn` / `en` | config | UI language; alone it only saves the preference and exits |
| `-h` / `--help` / `-v` / `-V` / `--version` | — | — | Concise/full help, version info |

Hidden debug entry points remain: `--config <FILE>`, `--no-restore`, `--quit` (legacy alias), `--daemon-internal`, `--selftest`, `--print-default-config`. (`--render` renders the new TUI as offscreen text and remains available.)

### Control commands

| Command | Effect |
| --- | --- |
| `status [--json]` | Show current track, position, volume, mode, queue and clients; exit 3 when no session exists |
| `play [PATH...]` | Without paths resume the queue; with paths replace the queue and play the first track |
| `pause` / `toggle` | Pause / toggle play-pause |
| `next` / `prev` | Next / previous (history-aware prev) |
| `seek <+5|-5|mm:ss>` | Relative or absolute seek (clamped to duration) |
| `volume <0-100|+5|-5>` | Set or adjust volume relatively |
| `sessions [--json]` | List running sessions |
| `quit [--all]` | Stop and end a session (or all sessions) |

Exit codes: `0` success, `1` runtime/audio error, `2` usage/config error, `3` no running session, `4` terminal unsupported and the user chose to quit.

Help and error output use categorized colors, title/content hierarchy, width-aware wrapping and CJK line breaking; it honors `NO_COLOR`, `CLICOLOR_FORCE` and auto-disables color for non-TTY output.

Note: `status --json` currently only contains session/playback fields (including `buffering`) and has no online provider / source / quality fields yet; online state is fetched by the TUI via protocol commands such as `online_status`.

## Configuration

Main config: `~/.config/ym/ymp/config.toml` (resolution: `YM_CONFIG_DIR` > `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`; hidden `--config <FILE>` selects a one-off file).

- The legacy `~/.config/ymp/config` `lang` is migrated into the new file automatically; the old file is kept and can be removed manually.
- `ymp --lang cn|en` and Settings changes are written back preserving comments; unknown keys warn once, bad types/ranges exit 2 with `file:line: key`.
- Themes: `~/.config/ym/ymp/themes/<name>.toml`; custom background images and library folder: `~/.config/ym/ymp/backgrounds/` (uploaded images are copied here too); background cache: `~/.config/ym/ymp/backgrounds/.kitty/`; playlists: `~/.config/ym/ymp/playlists/*.m3u8`.
- Session state/snapshots: `~/.local/state/ym/ymp/`; index/cover caches: `~/.cache/ym/ymp/`.
- Online credentials: `~/.config/ym/ymp/providers/netease/auth.json` (0600, parent directory 0700; separate from `config.toml`, never in snapshots/logs/status/probe).
- Online cache: `~/Music/ymp/cache` (default); online downloads: `~/Music/ymp/downloads` (default).
- `ymp --print-default-config` prints every key (`[playback] [audio] [library] [graphics] [lyrics] [session] [integration] [ui] [providers.netease] [providers.netease.cache] [providers.netease.download]` and a `[keys]` example).

Key defaults and example:

```toml
# ~/.config/ym/ymp/config.toml
lang = "cn"                 # cn | en
theme = "paper"             # paper (default warm paper) | midnight | glass | amber | auto | name under themes/
theme_auto_dark = "midnight"
theme_auto_light = "paper"

[playback]
default_mode = "seq"        # seq | rev | shuffle | one | all
volume = 70                 # 0..100 (5%-step slider; also sends a live Volume RPC)
volume_curve = "perceptual" # linear | perceptual
gapless = true
preload = true
prefetch_next = true        # prefetch the next track for online playback
mix_queue = true            # local + online mix; takes effect after a session restart
replaygain = "off"          # off | track | album

[audio]
device = "default"          # device name or UID
sample_rate = "auto"        # auto | 44100 | 48000 | 96000
output_buffer_ms = 150
equalizer_enabled = false   # equalizer toggle (Settings only, via s; off by default)
equalizer_preset = "flat"   # flat | pop | rock | jazz | classical | bass | treble | vocal | custom
equalizer_preamp_db = 0.0   # -12.0..=12.0 dB
equalizer_band_31 = 0.0     # ten bands 31/62/125/250/500/1k/2k/4k/8k/16k Hz, -12.0..=12.0 dB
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
kitty_z = "auto"            # auto | on | off; dual backgrounds / negative z need on (choosing a preset writes on)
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
background_dim_normal = 35  # 0..=100; 5%-step slider (presets and custom images)
background_dim_stage = 50   # 0..=100; 5%-step slider (presets and custom images)
background_fit = "cover"    # cover | contain | stretch | center (explicit theme image only)
background_normal_image = ""  # file name in backgrounds/; empty = normal preset
background_stage_image = ""   # file name in backgrounds/; empty = stage preset
background_normal_fit = "cover"   # cover | contain | stretch | center (normal custom image)
background_stage_fit = "cover"    # cover | contain | stretch | center (stage custom image)
background_normal_scale = 1.0     # 0.1..=10.0 (slider 10%-1000%, 5% steps)
background_stage_scale = 1.0      # 0.1..=10.0
background_normal_x = 0.0         # -100.0..=100.0 (slider -100..+100, 5% steps)
background_normal_y = 0.0
background_stage_x = 0.0
background_stage_y = 0.0

[lyrics]
enabled = true
word_lyrics = true          # word-by-word lyrics
translation = true          # translation
font_size = "medium"        # small | medium | large; size step (terminals express it via lyric line spacing/whitespace)
offset_ms = 0
lyric_frame_divisor = 2     # 1..8

[ui]
mouse = true
animations = "full"         # full | lite | off
icons = "auto"              # auto | unicode | nerd | ascii
max_fps = 30

[providers.netease]
enabled = false             # off and unloaded by default; no network on its own
quality = "hires"           # standard | higher | exhigh | lossless | hires + 5 special tiers

[providers.netease.cache]
directory = "~/Music/ymp/cache"
max_size_mb = 2048
max_age_days = 30
clean_on_startup = true

[providers.netease.download]
directory = "~/Music/ymp/downloads"
transcode = "original"      # original | aac (AAC 256k is a P1 placeholder)
add_to_library = false

# [keys] overrides, e.g.:
# play_pause = ["space"]
```

### Theme and background example

```toml
# ~/.config/ym/ymp/themes/midnight.toml (background_* top-level keys go before [meta]; explicit images win over presets)
background_image = "night.png"   # relative to backgrounds/; absolute paths or ~/... also work
background_fit = "cover"         # cover | contain | stretch | center
background_scale = 1.0           # 0.1..=10.0
background_position = "center"   # center | top | bottom | left | right | corners | custom
background_x = 0                 # -100..=100
background_y = 0
background_dim = 0.0             # 0.0..=1.0

[meta]
base = "dark"                    # inherit built-in dark/light tokens
```

A custom slot image (`background_*_image`) takes precedence over the theme TOML `background_image`, which in turn takes precedence over that slot's preset; the normal and stage slots are independent. Choosing a preset, a slot image, a library entry, uploading or renaming, or adjusting values in the preview all write `[graphics] kitty_z = "on"` into `config.toml` and apply immediately; if you edit theme TOML background fields by hand, enable `kitty_z` yourself (or pick a preset once in Settings). Uploaded images live at `~/.config/ym/ymp/backgrounds/<name>.<ext>`; rename / delete also happen in the background library.

## Keyboard shortcuts

Default keys can be overridden per action under `[keys]` in `~/.config/ym/ymp/config.toml` (64 configurable actions; one action can bind several keys, `[]` unbinds, conflicts fail at load time); the help page and hints are generated from `effective_keymap()`. `cycle_mode` is unbound by default; `stage_cycle` stays a configurable action but is unbound by default (`t` is idle; the right column shows lyrics only, the action is labelled "side column cycle (removed)" / 右栏切换（已移除）, and unbound actions do not appear in help); `downloads` defaults to `d` (opens Downloads & Cache on home/stage; `d`/`u` still page inside lists); `page_down` defaults to `pgdn`; search scope switching `search_scope_next` defaults to `ctrl+b`.

| Key / action | Effect |
| --- | --- |
| `q` / `Ctrl+C` | Detach the UI; playback continues in the background |
| `Ctrl+Q` | Stop playback and end the current session |
| `Esc` | Stepwise: close the top layer → leave drill-down → clear filter/search → detach |
| `?` / `h` | Help full page (two columns, six groups) |
| `Space` | Play / pause (plays the selected entry when idle) |
| `Enter` | Play selection / enter an album or artist (cover wall) / open an online playlist; on online home cards open playlists or show a hint |
| `n` / `p` | Next / previous track |
| `←`/`→`, `,`/`.` | Seek back / forward 5s |
| `Shift+←/→` | Seek back / forward 30s |
| `+`/`-` (also `=`/`_`), `0` | Volume ±5, mute toggle |
| `j`/`k` or `↓`/`↑`, `d`/`u`, `g`/`G` | Move, page, first/last; **`d` on home or stage opens the Downloads & Cache sheet** (`d`/`u` still page inside list layers; `PgUp`/`PgDn` always work) |
| `1`–`5`, `r` | Five mode presets (seq/rev/shuffle/one/all), cycle repeat |
| `o` | Cycle sorting (this UI session only) |
| `Tab` | Switch source: Local ↔ NetEase (the first switch reads online status on demand; no network unless online is enabled or used) |
| `Ctrl+B` | Switch search scope (local: all/tracks/albums/artists; online: songs/albums/artists/playlists); `←`/`→` also work |
| `Ctrl+F` | Open / close the stage full-window page; on playlist details / Search / Help / Settings full pages it stacks the stage above them and `Esc` returns (FilePicker, text inputs and modals are not hijacked) |
| `/` | Search page (local filter / online search) |
| `s` | Open the Settings full-window page; `s` again inside Settings closes it |
| `v` | Toggle the queue right sheet |
| `m` | Open the `≡` menu right sheet |
| `l` | Lyrics options sheet (base/stage; 7 rows including font size, scrolls on small screens, clicks map through the scroll window); other pages jump to Settings › Lyrics |
| `z` | Spectrum options sheet; inside Settings `z` cycles to the next spectrum style and `b` to the previous |
| `b` | Cycle the 8 spectrum styles directly (base/stage) |
| `c` | Toggle stage cover (spectrum stays in its column) |
| `y` | Four lyric states: words + translation → words → whole line → off |
| `t` / `stage_cycle` | Idle by default (the stage right column shows lyrics only and no longer cycles; `stage_cycle` stays a configurable action but is unbound, labelled "side column cycle (removed)", and does not appear in help while unbound) |
| `f` | Base: toggle list follow; stage: pause/resume lyric follow scrolling |
| `e` / `a` / `x` / `Delete` / `K` / `J` / `Ctrl+U` | Play next / append / remove / move up / move down / clear queue (confirm) |
| `Ctrl+G` | Select the currently playing track |
| `Ctrl+P` / `Ctrl+S` | Open the playlists sheet / save-queue modal |
| `Ctrl+K` | Command palette (centered modal, clickable category chips) |
| `Ctrl+O` | Open the file/folder picker full page |
| `F5` / `Ctrl+R` / `Ctrl+T` | Rescan library / refresh cover cache / terminal install guide |
| `w` / `Ctrl+←` | Cycle focus / reverse focus |
| `Alt+1`–`Alt+4` | Local views: All / Albums / Artists / Folders |
| `R` (in the stage) | Retry / refresh the current online media (also resets the current track's liked state so it can be fetched again) |
| `r` / `R` (online home), `r` (login/error) | Retry loading / refresh QR / retry the current operation |
| Settings page | `1`–`7` jump to section, `j`/`k` (`↑`/`↓`) rows/sections, `h`/`l` (`←`/`→`, `Tab`) options (sliders step ±5%), `Enter`/`Space` activate, `z`/`b` cycle spectrum styles, `Esc` close; sliders also accept clicking a track position and press-drag (commit on release) |
| Background library (Settings › Appearance) | `j`/`k`, `g`/`G`, `PgUp`/`PgDn` select, `Enter`/`Space` or single/double click apply, `u` upload (mini yazi), `r` rename, `d`/`Delete` delete (confirm), `Esc` back |
| Mini yazi upload / naming modal | `Enter` pick or confirm, `Esc` step back; naming supports typing, `Backspace`/`Delete`, `←/→`/`Home`/`End`, `Ctrl+U/A/E` and bracketed paste; an existing name needs a second `Enter` to overwrite |
| Backdrop-only preview | `Esc`/`s`/`Enter` exit (row kept), `Tab` switch slot; custom image: `←`/`→` x ±5, `↑`/`↓` y ±5, `[`/`]` scale ±5% (0.05, 10%–1000%), `f` cycle fit, `h`/`l` (`-`/`_`, `+`/`=`) dim ±5% (clamped 0–100); mouse hold on "Backdrop preview" enters, release exits |
| Sign-in modal | `1`–`4` pick a method, `m`/`M` or `Tab`/`Shift+Tab` switch, `r` refresh QR / restart, `Esc` cancel, `Enter` submit |
| Confirm / error modals | `Enter`/`y` confirm, `n` cancel; error: `r` retry, `n` next, `Esc` close |
| Downloads & cache sheet | `j`/`k` select, `r` retry failed items, `Enter` retry / show a finished path, `c` clean online cache (confirm), `C` clean downloads (confirm), `o`/`O` show cache/download folders |
| Mouse | Top bar/transport/tab/chip/button clicks, transport mode label click cycles presets 1–5, press-drag volume (commit on release; the stage volume slider shares the drag state with the transport), stage favorite/quality chip clicks, list/cover-wall/playlist-grid click-select and double-click play, wheel, progress click/drag, Settings slider click/drag, right sheet closes on left click, file picker and mini yazi wheel/click/double-click |

While typing (search, command palette, path/save name/filter, sign-in fields) character keys go to the input; bracketed paste is supported.

## Layout and interaction (Cloud II)

- **Base page**: one-row top bar + home cover gallery + full-width transport; there is no persistent sidebar or persistent queue.
- **Home cover gallery**: greeting area (7 time brackets; L/M show greeting + question, C/XS show the greeting only); three feature cards (L/M/S show them, C a full-width "Continue listening" card, XS a single card); shelf tabs; cover wall; playlist strip; empty/loading/online-error/Blocks fallback notices.
- **Transport**: mini cover (click opens the stage; the clef icon shows when the real cover is not ready / non-Kitty), title and cache/up-next state, time and mini spectrum, transport keys and mode/volume (a visible mini slider `70% ━━●──`, press-draggable), progress bar, status or quality chip (e.g. `Local · FLAC 24/96`, `Online · cloud cache 68%`, `Buffering`), and one line of contextual key hints; 4 rows at ≥68 columns, otherwise 3 rows.
- **Stage**: centred left column (cover → same-width spectrum → info block: title, artist·album, source/format, progress+time, controls+mode, volume slider, favorite+quality, next track) + lyrics-only right column (horizontally centred, current line and translation vertically centred, dynamically filled from the right column height, `font_size` adjusts line spacing); on XS a left cover/spectrum with a 5-row info block top-right and lyrics on rows 6..=10; a "Now playing" strip and breadcrumbs sit on top; online caching, downgrades, VIP / copyright errors are shown on the stage (errors stack a centered modal over it).
- **Overlays**: full-window pages are one opaque full-window surface divided only by thin rules; centered modals follow the sheet approach — the base UI and background stay visible and dimmed (normal themes `BgScrim + DIM`; with a Kitty background image only `DIM` so the backdrop shows through), only the panel itself is solid, and a one-cell wide-character guard around the panel keeps borders intact; right sheets hug the right edge (width L 44 / M 33 / S·C·XS 28 columns) with the left side dimmed using the same rule (with a Kitty background image only `DIM`, no `BgScrim`, so `v`/queue etc. never grey the backdrop); Settings subviews (background library / upload / naming / delete confirmation) also use `DIM` only while a background image is active and keep underlay glyphs; only the top of the stack receives input (focus trap). Command palette, sign-in, errors and confirmations all expose clickable buttons.
- **Responsive**: L ≥104×36, M ≥88×26, S ≥68×20, C ≥52×15, XS ≥46×12 (minimum usable 46×12); below that (e.g. 40×10) only an enlarge-window notice is shown. In narrow windows some Settings labels may truncate; they remain scrollable.

## Online privacy, compliance and disclaimer

- **Account & scope**: online features use **only the user's own account** and access ordinary unencrypted audio streams within API permissions; no shared accounts, third-party cookie pools or proxy endpoints.
- **No decryption / no circumvention**: no `.ncm` or any DRM (Widevine / FairPlay etc.) decryption, and no bypassing paywalls, region limits or copyright protection; VIP / encrypted content is only played online within membership permissions or cached in-app (cache is bounded by TTL and size, and should be cleared when the session expires or after sign-out) and is **never exported as downloads**.
- **Downloads**: only unencrypted, savable content; the default `transcode = "original"` saves the original encoding, with no bundled FFmpeg; transcoding is not a decryption step.
- **Credential security**: cookies, passwords, captchas and QR keys only live in memory or in `~/.config/ym/ymp/providers/netease/auth.json` (file 0600, directory 0700, atomic writes); `Debug` output, logs, `status`, `probe` and session snapshots never include credentials (the protocol layer uses `SecretString` redaction); protocol errors and remote messages are sanitized of URLs/control characters. Signing out deletes the credential file, clears memory and writes `enabled = false` back.
- **Cookie import**: only `https` NetEase domains; saved only after validation succeeds; parse errors never echo content.
- **File cleanup**: cache/download cleanup never follows symlinks; clearing the cache never touches `downloads/` or the local library; clearing downloads requires explicit confirmation and never touches the local library.
- **Risk notice**: NetEase endpoints are unofficial and may change, rate-limit or break at any time; the third-party network layer is CRIA (`cria-api` 0.1.2, MIT license). This project is for personal study and use; follow local laws and the platform's terms of service. Account, network or legal risks from using online features are borne by the user.

## Known limitations

- macOS 13+ only; no Linux/Windows builds.
- **Untested online paths**: real NetEase account sign-in, search, playback, downloads, cache cleanup and online likes/favorites (`likelist` / `song_like`) have not been manually verified against the real network/account; automated tests are all local fakes with no real network. Verify in a small scope before relying on it, and expect the unofficial API to change.
- **Manual terminal matrix pending**: real-terminal Kitty negative z and dual-background pixels, live re-upload of custom image scale / position / dim adjustments, mini yazi preview placement and the footer mini cover z=0 overlay/switch-delete behavior, the Kitty home high-resolution tile layer (512 clef PNG / playlist covers), the reworked single-column lyrics stage and its favorite/quality/volume controls, lyric font-size/line-spacing feel, Blocks half-block covers, iTerm2 inline images and tmux/SSH behavior need manual acceptance; scanning the sign-in QR with a real phone (especially at 46×12 / 60×20 and in `NO_COLOR` terminals) needs real-device confirmation; Opus support on older macOS depends on system AudioToolbox.
- **Online recommendations, Daily and Radio (wired, real-network untested)**: Recommended playlists use CRIA `personalized` (`/api/personalized/playlist`), browsable as a guest, with real cover thumbnails in the grid; Daily picks use `recommend_songs_v1` (`/api/v3/discovery/recommend/songs`, xeapi, falling back to `recommend_songs` once on protocol/decode errors) and Personal radio uses `personal_fm` (`/api/v1/radio/get`); both require sign-in and open a full-window detail page (Play all / Queue all / Download all / `R` reload). **None of these endpoints or response wrapper shapes have been verified against a real account/network**, so real response-field, risk-control or encryption changes may cause failures; verify in a small scope with your own account. Playlist covers are shown as ≤512px cover PNGs by the Kitty home high-resolution tile layer, non-Truecolor falls back to 24×24 half-block thumbnails, and other terminals / failures fall back to the clef icon; Albums / Artists tabs open online search; the currently playing remote track cover still uses `online_cover`; remote tracks with empty lyrics show the "Online lyrics unavailable · R to refresh" empty state.
- **Online likes/favorites (wired, real-network untested)**: the stage favorite chip is wired asynchronously through CRIA `likelist` (POST `/api/song/like/get`, needs uid) and `song_like` (POST `/api/song/like`) plus the new RPCs `online_liked_songs` / `online_set_song_like`; the liked list is fetched once on demand after sign-in (a failure is silent and marks it loaded to avoid refetching every frame; stage `R` retries), local tracks / signed-out users cannot like (click only shows a hint), signed-in toggles use an optimistic pending state and roll back with a toast on failure; login/logout/expiry/account switch/cache clear reset the liked state. **These endpoints, response shapes, risk control and encryption have not been verified against a real account/network** and may fail; the liked state is only shown on the stage — list pages have no like markers yet.
- **Home high-resolution tile layer**: Kitty only (non-Kitty / no graphics protocol keeps the half-block clef and 24×24 RGB thumbnail fallbacks); clef tiles show the embedded 512×512 PNG at z=0 on Kitty; hidden on full pages/modals, and with a right sheet only non-overlapping tiles left of it stay; the playlist cover URL now uses `param=512y512`, adding a little download volume.
- **Stage**: the `[lyrics] font_size` steps are expressed through line spacing/whitespace and the number of visible lines (terminals cannot scale glyph pixels); default medium spacing is wider than before; XS info/lyrics areas are compact; `stage_cycle` is idle by default but kept as a configurable action for compatibility; in narrow-tall C the cover height/spectrum shrink adaptively (C 15–19 rows use the compact 6 rows, C 52×15 has no spectrum); the favorite chip only applies to the current NetEase remote track.
- **Downloads & transcoding**: AAC 256k is a P1 placeholder (selectable, requests return "not supported yet"); no FFmpeg is bundled; there is no separate single-track download entry (use "Download all" in details); downloads are not added to the local library automatically by default (`add_to_library = false`; when enabled, a successful download adds the downloads directory to library roots and triggers a rescan).
- **Mixed queue**: `[playback] mix_queue` shows "takes effect after a session restart" after being written back (the daemon reads it at session start).
- **System integration**: system Now Playing / media keys are not implemented (`[integration]` reserved); `notifications` is reserved only.
- **Audio**: `crossfade_ms > 0` is not implemented and warns/falls back to gapless at startup/update; lossless / Hi-Res means decode quality, not exclusive bit-perfect output; with `sample_rate = auto` the device may resample.
- **Equalizer**: adjusted only in Settings (`s`, Playback section) — no shortcut/menu/CLI entry; off by default; bypass is bit-exact when disabled or all bands 0 dB with preamp 0, and enabling it is no longer bit-perfect; ten RBJ peaking biquads (Q≈1.4) + linear preamp gain, bands at/above Nyquist are skipped; DSP processes stereo L/R only and keeps the chain ReplayGain → EQ → volume/pause fade → hard clamp; the real-time callback stays lock-free/allocation-free and re-computes coefficients on a version bump, **without coefficient smoothing or a soft limiter, so fast large changes may produce a slight transient — lower the preamp to avoid clipping**; built-in preset curves include 0.5 dB intermediate values while sliders step/display in 1 dB (first step snaps to an integer dB); on narrow windows (80×24/46×12) preset chips are clipped, so later presets (e.g. Custom) can still be cycled with `h`/`l` but not clicked; real CoreAudio listening and performance are untested by hand.
- **Graphics & backgrounds**: the terminal whitelist for `kitty_z = "auto"` is empty (treated as `off`), so zero-refetch negative-z covers and dual backgrounds need explicit `kitty_z = "on"` (choosing a preset, slot image, library entry, upload or adjusting values in the preview writes it automatically); backgrounds are skipped with a notice on non-Kitty / Blocks / iTerm2 (backdrop-only preview falls back to plain `bg.base` + a bottom hint); a missing custom image falls back to the explicit theme image / slot preset with a one-time notice; first preset generation or size / theme / parameter changes render synchronously and very large canvases may pause briefly.
- **Interaction**: terminals do not report button-less motion, so there is no hover highlight; the minimum usable size is 46×12, and narrow windows may truncate some labels (still scrollable); the mini yazi upload panel shows only a few list rows on XS and has no preview column (keyboard remains fully usable); a failed mini yazi preview is remembered per file version (a fixed file with the same size/mtime is not retried automatically); `picker_preview` assumes runtime cell pixel sizes stay fixed (recreate it if cell sizes are re-probed); presets cannot be moved / scaled / fitted (only custom images can; presets still support dim).
- **Online leftovers**: configurable `timeout_secs` / Cargo feature trimming are not done yet; `status --json` has no provider / source / quality fields yet (only `buffering` etc.); Recommended/Daily/Radio, playlist cover thumbnails and online likes (`likelist`, `song_like`) have not been verified against the real API, and playlist-cover cache cleanup has a tiny race with in-flight requests (after clearing the cache a late result may fail to decode and be marked failed until the list is refreshed / `R` is pressed).
- **Platform scope**: commercial overseas platforms (Spotify / Apple Music / YouTube Music) are out of scope; future sources are non-DRM own sources only (Subsonic/Navidrome, Jellyfin/Emby, WebDAV, internet radio).
- `--selftest` and legacy compatibility code remain; `--render` renders the new TUI as offscreen text.

## Feedback and contributions

Report issues via GitHub [Issues](https://github.com/masakiyuizzz/ymp/issues) or submit improvements via [Pull Requests](https://github.com/masakiyuizzz/ymp/pulls). For terminal/graphics issues, include the `ymp --probe --json` output and terminal type. For online issues, please **do not** include cookies, passwords, captchas or QR content.

## Documentation and license

- [Technical Documentation](docs/en-US/technical.md): protocol v2, online service, cache & downloads, audio pipeline, lyric parsing, graphics & dual backgrounds, TUI architecture, tests and unverified items
- [Copyright & License](docs/en-US/license.md): MIT + NO CLAUDE License (MITNC-1.0)
- [Chinese README](README.md)
