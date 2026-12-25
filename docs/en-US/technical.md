# ymp Technical Documentation

[Back to README](../../README_en-US.md) · [中文技术文档](../zh-CN/technical.md) · [Copyright & License](license.md)

> Applies to: ymp 0.0.2 (macOS 13+)

## 1. Overview

ymp is written in Rust. The UI uses ratatui 0.29 and crossterm 0.28, and the program runs as a **background session daemon plus a detachable/reattachable TUI client**. Main dependencies: Symphonia (decoding), cpal/CoreAudio (output), lofty (tags/lyrics/ReplayGain tags), rustfft (spectrum), image (cover/background resizing/encoding), serde/serde_json and toml_edit (comment-preserving config writes). There is no ffmpeg or external player dependency.

Design goals: local library with no third-party music platform integration; continuous background playback; lock-free allocation-free audio callback; Kitty graphics first with real fallbacks; portable config rooted at `~/.config/ym/ymp/`; complete mouse and keyboard operation; macOS only.

## 2. Module layout

```text
src/main.rs            entry routing: --daemon-internal / info paths / CLI control / bare UI / --render / --selftest
src/cli.rs             CLI parsing, streamlined subcommands, coloured help/version/errors, probe output
src/config.rs          Config model/defaults/validation, path rules, legacy migration, comment-preserving writers
src/theme.rs           35 theme tokens, four built-in palettes, theme TOML parsing, background config writing
src/term.rs            non-blocking terminal probe (kitty/iTerm2/background/cell/tmux/ssh)
src/guide.rs           terminal install guide data and one-time state
src/graphics.rs        CoverTarget/sync state machine, Kitty/iTerm2/blocks backends, cover cache/requests, negative z
src/backend.rs         RealSessionBackend: AudioEngine + library scan/index + event bridge + spectrum pump
src/core/              pure logic: track/mode/history/queue/rng/view/library/index/cover_probe/playlist/lyrics
src/audio/
  ring.rs              SPSC PCM/marker/callback-event ring and lock-free tap
  shared.rs            cross-thread atomic state, markers, playback state
  render.rs            lock-free allocation-free callback core: audible timeline, gains/fades, sample conversion
  worker.rs            decoder worker: Load/Seek/preload/gapless transitions/generation-based stale cancellation
  decoder.rs           Symphonia decoding + resampler wrapper
  resampler.rs         fixed-phase windowed-sinc resampler
  dsp.rs               volume curves/smoothing/ReplayGain/downmix/clamping
  replaygain.rs        ReplayGain tag reader via lofty
  alac.rs              macOS AudioToolbox/ExtAudioFile native ALAC decoder
  output.rs            OutputBackend abstraction, CpalOutput (CoreAudio), virtual output
  engine.rs            AudioEngine thread, commands/events/state API
  compat.rs            thin wrapper preserving the legacy 0.0.1 Player API
src/daemon/
  protocol.rs          protocol version/handshake/RPC commands/events/StatusSnapshot/LibraryView/Spectrum
  backend.rs           SessionBackend trait and BackendCommand/BackendEvent
  actor.rs             session actor: queue, playback state, debounced snapshots, failure skip guard
  server.rs            Unix socket server, single-instance flock, permissions, broadcasts, session list
  client.rs            SessionClient (hello/request/status/library/events/spectrum)
  runtime.rs           --daemon-internal, spawn/reattach, setsid and signals
  snapshot.rs          atomic session snapshot persistence/corruption handling
  spectrum.rs          daemon-side spectrum analyzer (FFT → log bands)
  playlist.rs          session-side playlist operations
src/tui/
  mod.rs / app.rs      TUI entry, event loop, daemon client, keyboard/mouse routing, background engine
  layout.rs            responsive layout, pane collapse/resize, queue panel, stage cover+lyrics geometry
  model.rs             client state, drill stack, filters, queue, settings/overlay state
  actions.rs           57 configurable actions and RPC calls
  input.rs             key-name candidate resolution (space/modifiers/case)
  overlay.rs / help.rs / palette.rs   overlay stack, shared hit geometry, help and command palette
  file_picker.rs       yazi-style file/folder tree picker state/reading/filtering/preview/hit-testing
  settings.rs          settings page line model, widgets and persistence commands
  background.rs        background transcode cache, fit/scale/position/dim, separate Kitty layer
  cover.rs             cover front-end engine: async loading, generations, cache, sync/overlay policy
  spectrum.rs          client-side spectrum smoothing/decay
  draw/*               header/list/stage/queue/footer/overlays/settings/file picker/pages rendering
  style.rs / strings.rs / text.rs / anim.rs  palette, glyph tiers, strings, width utilities, motion
src/app.rs, ui.rs, model.rs, scan.rs, spectrum.rs, selftest.rs   legacy 0.0.1 UI and --selftest compatibility code
```

## 3. Session daemon and protocol

- Each session name (`[A-Za-z0-9._-]{1,64}`, default `default`) owns one daemon, one Unix socket (`~/.local/state/ym/ymp/run/<name>.sock`, falling back to `/tmp/ym-<uid>/ymp/` when the path is too long), one single-instance `flock` and one snapshot (`sessions/<name>.json`); run dir is 0700 and socket 0600.
- The daemon holds no terminal fd; `SIGTERM` saves and exits gracefully while `SIGINT`/`SIGHUP` are ignored; closing the UI never stops playback. With `session.background=true`, a session with no UI and non-playing state exits after `idle_exit_secs` (0 = never) and saves.
- The protocol is JSON Lines over the Unix socket, every message carrying protocol version `v=1`. Handshake:
  - Client: `{"type":"hello","v":1,"protocol":1,"app_version":"0.0.2","role":"ui"|"ctl"}`
  - Server: `hello_ok` or `hello_error` (a version mismatch is rejected explicitly and never kills the old session).
- Requests: `{"type":"request","v":1,"id":N,"cmd":"...",...}`. RPC supports `status`, `play`, `pause`, `toggle`, `stop`, `next`, `prev`, `seek`, `volume`, `mute`, `mode`, `repeat`, `queue` (list/add/next/remove/move/clear/play), `playlist` (list/show/save/play/remove), `library`, `set_library_roots`, `sessions`, `quit` and more (the CLI exposes only a common subset; the TUI uses the full set).
- Broadcast events: `status` (includes `buffering`), `queue`, `library_updated` (UI role only; lightweight summary `roots/track_count/errors/scanning`; UIs re-fetch with `library()`), `notice` (kind/message), `shutdown` (reason), `spectrum` (`bands: [f32; spectrum_bands]`, 0..1, low frequencies first).
- The session actor owns playback state, queue, snapshot saving and backend events: natural track advancement, `repeat` semantics, track-level error auto-skip, and stopping with the error preserved once consecutive failures reach queue length (output device errors never skip tracks). Snapshots are written atomically (150ms debounce + periodic `autosave_secs` + mandatory on exit); restore drops missing paths, clamps positions, and resumes paused unless `restore_playback=true`.
- Daemons start via the hidden same-binary entry `ymp --daemon-internal --session NAME` (`setsid` detached from the controlling terminal, stdio redirected to log or `/dev/null`); clients try to connect first and otherwise use `daemon::ensure_daemon_session` to spawn and wait for ready.
- `RealSessionBackend` owns `AudioEngine`, library snapshot/scanner and an event bridge: startup serves the index cache immediately, background `scan_and_cache` incrementally updates and triggers `library_updated` without touching the playback queue. The spectrum pump reads `AudioEngine::tap()` and computes FFT using `output_rate()` only while at least one UI client is attached and state is playing; headless/paused/stopped sessions compute and send nothing.

## 4. Audio engine

### Data flow

```text
Decoder worker (load on demand / preload next / seek reuses decoder)
  Symphonia or native AudioToolbox decoding for ALAC
  → stereo f32 (multichannel downmix, mono duplication)
  → windowed-sinc resampling only when needed
  → ReplayGain (per-track gain/clipping protection)
  → SPSC PCM ring (~decode_ahead_ms read-ahead)
Output callback (cpal/CoreAudio, lock-free, allocation-free, no I/O)
  → volume curve / 25ms smoothing / pause fade / hard clamp / sample format conversion
  → output samples + lock-free tap ring
  → audible timeline, position, ended/underrun events
```

- The old linear resampler and mutex inside the callback are gone; the ring/tap are custom lock-free structures with no new external dependencies.
- **Gapless**: when the current track has less than the preload window left, the worker pre-decodes the next track onto the ring tail; same-rate tracks are sample-continuous (0 silent frames). With gapless disabled the output stream is rebuilt per track rate and playback continues automatically.
- **End detection**: audible position follows the device timeline `min(consumed, rendered_since_origin - latency)`; pause freezes it; underrun silence advances device time without counting as played frames. Track end fires only after the audible end, preventing early track changes; `repeat=one` is handled by the session layer.
- **Seek**: the worker reuses the open decoder for accurate seeking and flushes the ring/resampler; rapid seeks are coalesced with generation tokens so only the last target commits; seeking while paused stays paused; the worker never blocks the engine/UI.
- **Resampling**: fixed-phase windowed sinc (high/medium, Blackman-Harris window, linear phase-table interpolation) with group-delay compensation and exact end-of-track flush; only used when source and output rates differ.
- **Volume & ReplayGain**: `volume_curve = perceptual` (default `(v/100)^3`) or `linear`, one-pole smoothing with a ~25ms time constant normalized by output rate; `replaygain = off|track|album` + preamp + clipping protection, ~20ms ramp across track boundaries.
- **Downmix**: mono duplicated; Symphonia follows channel layout while the native path uses a positional matrix (FL/FR 1.0, FC/surround -3dB, LFE dropped) to stereo.
- **Devices & sample rate**: list/select output devices (name or UID), fall back to default with a notice when missing, detect default-device changes once per second and rebuild the stream while continuing playback; `sample_rate = auto` prefers the device-supported source rate, otherwise uses the default/nearest rate with resampling; fixed rates force resampling. Out-of-range `output_buffer_ms` is silently clamped into the device range (abnormal ranges fall back to the default buffer), logged only under `YMP_DEBUG=1`.
- **Formats**: Symphonia handles mp3/flac/m4a(AAC)/wav/aiff/ogg/opus etc.; ALAC uses macOS AudioToolbox ExtAudioFile (with Symphonia ALAC fallback); on macOS 26 Opus decodes through AudioToolbox, while older systems may not support it. Decode failures emit Error events and the session layer notices and auto-skips.
- **Limitations**: `crossfade_ms > 0` is not implemented and warns/falls back to gapless; real listening, device hotplug and latency precision still merit real-machine verification.

## 5. Library, index, playlists and lyrics

- **Scanning**: follows `[library]` settings for recursion/depth, symlinks, hidden entries, ignored dirs and extensions (default `mp3 flac m4a aac alac wav aiff ogg oga opus`); parallel metadata extraction with `metadata_threads` (0 = auto, capped at 8); only current-directory metadata is read, covers are never eagerly loaded.
- **Lazy cover references**: header probing detects embedded covers (FLAC PICTURE, ID3v2 APIC/PIC, MP4 covr, WAV/AIFF id3, Ogg first 128KiB best-effort) and stores only `CoverRef::{None,Embedded{path,index},Loose{path}}` without reading image payloads; loose covers are looked up per folder and cached.
- **Sorting & grouping**: default album (case-insensitive) → disc_no → track_no (missing last) → title (case-insensitive) → path; `[library] sort` and `sort_reverse` supported. Views All / Albums / Artists / Folders; artist drill-down lists album groups; group rows can be played/queued as a whole.
- **Index cache**: `~/.cache/ym/ymp/index.sqlite` (JSON content, rebuildable) reuses metadata by path+mtime+size; `index_cache=false` disables reads/writes; corrupt/version-mismatched caches are ignored. Second launches show cached data immediately and rescan incrementally in background.
- **Playlists**: `core::playlist` implements UTF-8 M3U/M3U8 reading/writing (`#EXTINF`, relative paths resolved against the playlist directory, missing entries skipped and counted, filename validation against traversal); stored in `~/.config/ym/ymp/playlists/`.
- **Lyrics**: sidecar `.lrc` (case-insensitive) preferred, then embedded lyrics (Vorbis LYRICS / ID3 USLT); parses multiple timestamps, `[offset:]`, `lyrics.offset_ms` applied additively, CRLF/BOM, plain lines and lossy non-UTF-8; exposes current line, scroll window and empty state. Positive offsets follow the common LRC convention of showing lyrics earlier.
- **Errors**: corrupt files are marked, unreadable folders reported; consecutive-failure auto-skip guard is in `3.

## 6. Graphics: covers, negative z and background images

### Cover state machine

- Every frame explicitly calls `Graphics::sync(out, &CoverTarget, image)` (or `sync_encoded`), including `CoverTarget::None` (no cover / hidden / loading / decode failure / too-small window) — never only when a cover is visible.
- `CoverKey` contains the content identifier `CoverId` (content hash/source id rather than track index), target cols/rows/pixels, position, backend, `z` and layout version; same key means zero traffic, changes delete only our own old placement/image precisely before uploading/placing the new one.
- Only the session's own image/placement id range is used; exit calls `clear_own` to remove only its own images, and **no code path sends `d=A` broadcast deletes**.
- Async cover requests carry generation/cover_id: `CoverRequestTracker` drops late/out-of-order results; `CoverCache` has two-level LRU (decoded originals + encoded payload keyed by content hash/pixel size/backend) bounded by `cover_cache_items`/`cover_cache_mb`.
- Hard constraint: the cover's negative-z Kitty layer sits below text and non-default-background cells, so cells inside the cover rectangle must keep the default background and contain no text/borders or the cover would hide itself; render tests assert this.

### Kitty negative-z layering and fallbacks

- `[graphics] kitty_z = auto|on|off` and `kitty_z_index` (default `-1100000000`, range -2147483648..0). `on` appends `z=...` to the upload command; `auto` consults a terminal whitelist (currently empty, so behaves as `off`); tmux/SSH conservatively resolve off.
- With `on`, modals/scrims use opaque cell backgrounds that cover the cover image directly, making open/close cost zero graphics commands/re-uploads. With `off`, an intersection test hides the cover (`CoverTarget::None` precise delete) when an overlay overlaps its rect and restores it from cache afterwards. iTerm2 cannot delete a single image and repaints an opaque full-rect placeholder; Blocks/Off redraw text only.
- Overlay types (modal/drawer/popover/palette/toast) are managed in a stack with focus traps; the underlying UI stays visible (dim modifier rather than opaque black fill), error modals take priority and never cover header/footer.

### Background images

- Theme TOML top-level keys `background_image / background_fit / background_scale / background_position / background_x / background_y / background_dim` parse into `BackgroundSpec`; resolution accepts absolute paths, `~/` and paths relative to `~/.config/ym/ymp/backgrounds/`.
- `src/tui/background.rs` fits/scales/positions/dims the source to terminal pixel size, preserves alpha padding where applicable and writes a transcoded PNG to `~/.config/ym/ymp/backgrounds/.kitty/bg-<pathhash>-<variant>.png` (variant covers version, source fingerprint, target size and parameters). Hits are reused, parameter/size changes rebuild, corrupt cache files are deleted/rebuilt, max 4 variants per source and 24 files total.
- Rendering uses an independent image/placement id and `z = kitty_z_index - 900_000_000` (default `-2000000000`, below the cover), uploading once per target change and deleting only its own image id on exit. Requires the Kitty protocol with negative z active; otherwise it is skipped with a one-time notice.
- When a background is active, large base cells switch to the terminal default background so the wallpaper shows through while selections/overlays keep solid backgrounds for readability. Importing/selecting a background in Settings automatically writes `[graphics] kitty_z = "on"` to `config.toml` preserving comments and applies it live.

## 7. Themes, configuration and Settings

- **Config paths**: `YM_CONFIG_DIR` > `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`, tool subdir `ymp/`; main file `config.toml`; legacy `~/.config/ymp/config` `lang` is auto-migrated while keeping the old file. Hidden `--config <FILE>` selects a one-off file.
- **Validation & writes**: unknown keys warn once with line numbers; bad types/ranges exit 2 with `file:line: key`; `--lang`, theme/language/settings switches, background fields and auto `kitty_z` use `toml_edit` comment/order-preserving writes and atomic replace; missing files are created minimally; corrupt TOML is never overwritten and produces a notice.
- **Themes**: 35 semantic tokens: `[bg] (base/surface/elevated/scrim/selection) [text] (primary/secondary/muted/inverse) [accent] (primary/secondary/tertiary) [state] (playing/selected/focus/danger/warning/success/info) [border] (subtle/strong/focus) [spectrum] (low/mid/high/peak) [lyrics] (current/past/future) [progress] (played/track/head/tick) [hint] (key/label)`. Each token has 24-bit HEX plus ANSI256 and ANSI16 fallbacks.
- **Built-ins**: `midnight` (Tokyo Night cool night: `#1A1B26` base, `#7AA2F7`/`#7DCFFF`/`#BB9AF7` accents), `glass` (Rosé Pine transparent-friendly, `bg.base=none`, `#1F1D2E` surfaces, rose/iris/foam accents), `paper` (Gruvbox Light warm paper, `#FBF1C7` surfaces, warm accents), `amber` (amber CRT monochrome warm). `theme="auto"` selects `theme_auto_dark`/`theme_auto_light` from OSC 11 terminal brightness (defaults dark when probing fails).
- **Theme files**: `~/.config/ym/ymp/themes/<name>.toml` with `[meta] base = "dark"|"light"` inheriting built-in tokens then overriding tokens/`background_*`; unknown tokens warn, missing tokens fall back to the base theme, bad values error and fall back safely.
- **Settings persistence**: theme/language/mouse/animations/background-mode write `config.toml` (`write_theme_to_paths`/`write_lang_to_paths`/`write_ui_*`); background fields write to the file for the currently resolved theme `themes/<name>.toml` (new file only carries background_* and `[meta] base`; existing files keep tokens/comments; `theme="auto"` writes the resolved theme such as midnight without changing `config.theme`; clearing deletes all `background_*`). `paths::backgrounds_dir()/background_cache_dir()` expose the folders.
- **Degradation**: `NO_COLOR` removes TUI colors while keeping structure; `CLICOLOR_FORCE`/`NO_COLOR`/non-TTY decide CLI color; `ui.icons = auto|unicode|nerd|ascii` tiers; 256-color terminals use the token ANSI256 fallback.

## 8. TUI architecture and interaction

- **Layout**: header (status, view tabs, `[s] [t] [v]`, palette/quick menu/help/search/playlists/mode/volume controls, all clickable), main "left pane + stage", footer (transport buttons/track info/progress/key hints). Windows below 46×12 show a too-small page; 46×12 is the minimum usable size; breakpoints hide/compact secondary columns and controls.
- **Left pane (`s`)**: current view (list/settings) above a collapsible queue panel. Drag the horizontal divider to resize; below 3 rows it collapses into a full-width one-line centered "Queue" button; click it or press `v` to expand. Settings/Folders views hide both queue bar and panel and restore the prior state when switching back.
- **Stage (`t`)**: cover column (cover/info/spectrum) + lyrics column form one visual group centered horizontally and vertically; when the left pane collapses the stage fills the remaining width, redistributes cover/lyrics widths and re-centers; lyric empty state is centered; `c`/`z`/`y` toggles re-center remaining content. The left/stage vertical divider drags to resize, auto-collapses when too narrow and leaves an edge handle; clicking `[s]`/`[t]` in the header (or the keys) restores it with remembered preferred width/height.
- **Input**: key candidates normalise `KeyCode::Char(' ')` to `"space"` (keeping `" "` for compatibility) and handle ctrl/alt/shift chords; text inputs consume characters first and support bracketed paste (`Event::Paste` routed to settings path/search/overlay inputs, folding newlines for single-line fields); `settings_key` only swallows playback/queue actions that would disturb music, while `c/z/y` visibility toggles still work on Settings.
- **Overlays**: unified overlay stack and hit rectangles shared by drawing/input; Help/command palette/file picker/path dialogs expand to nearly the full body; underlying UI stays visible (DIM modifier, no black scrim); command palette category tabs respond to mouse clicks and Tab; click-outside closes (except semantics-specific dialogs).
- **File picker**: `src/tui/file_picker.rs` pure state + shared geometry; reads only the current directory, dirs-first sorting, hidden toggle (`.`), filter (`/`), `Ctrl+L` path jump (`~/`, surrounding quotes/backticks, `file://`, spaces/CJK), canonicalized symlinks to avoid loops, permission errors preserved as in-modal errors; right preview/metadata (directory children capped at 512 for stats, images ≤12MiB decode to half-block preview ≤18×6 cells); image mode only confirms png/jpg/jpeg/webp, folder mode `Space`/button confirms the current directory; mouse wheel/click/double-click/quick locations/buttons/outside close. Settings "import image…" and library `Ctrl+O`/quick menu default to this picker; manual path input remains as fallback.
- **Motion & performance**: selection/focus/overlays/toast/progress/spectrum/lyrics honor frame budgets and `ui.animations`/`reduce_motion`/`max_fps`; idle performs no redraws; spectrum consumes daemon `spectrum` events and decays locally on pause; Kitty cover/background syncs only on target changes; background visibility obeys `ui.background` and the background state.
- **CLI help rendering**: categorized colours (session/playback/display/diagnostics/misc/commands), `▌` group titles + bold + uppercase English labels, flag/placeholder/enum/default/path (underlined)/exit-code tiers; width from ioctl/`COLUMNS`/non-TTY 80, display-width wrapping with CJK line-breaking rules; `NO_COLOR` takes priority over `CLICOLOR_FORCE`; subcommand `--help` supported; config paths and legacy migration shown on every help page.

## 9. Testing, diagnostics and development

```bash
ymp --probe [--json]              # terminal/graphics/background/cell size/audio backend/paths/kitty_z decision
ymp --terminal-guide              # print terminal install guide (brew commands/links/tmux hints)
ymp --print-default-config        # print the complete default config.toml
ymp --render                      # new TUI offscreen text rendering; YMP_RENDER_W/H set dimensions
ymp <dir> --selftest              # legacy compatibility self-check path
YMP_DEBUG=1 ymp ...               # debug logging (daemon log / debug info)
```

- Tests: `cargo test --all-targets` includes 400+ unit tests, CLI/daemon process tests (`tests/cli_daemon.rs`), real PTY mouse/terminal-sequence and bracketed-paste tests (`tests/tui_mouse_pty.rs`), and new TUI offscreen rendering tests (`tests/tui_render.rs`); the audio module runs a silent CoreAudio smoke when a device is available and skips otherwise. Test-only `YMP_AUDIO_VIRTUAL=1` selects a virtual output for PTY/process tests.
- Troubleshooting:
  - No cover/covered cover: check `ymp --probe --json` for `kitty`/`kitty_z`; set `kitty_z="on"` on negative-z terminals; iTerm2/blocks fall back automatically.
  - Background missing: confirm Kitty protocol, `kitty_z = on`, theme `background_image` path and `~/.config/ym/ymp/backgrounds/.kitty/` cache; selecting it once in Settings enables `kitty_z` automatically.
  - Silent audio/no device: check `[audio] device`, audio backend in `ymp --probe --json` and `YMP_DEBUG=1` logs; buffer requests clamp automatically.
  - Session not found: `ymp sessions` lists running sessions/sockets; `--session` names must pass validation.
  - Config errors: messages include `file:line: key`; use `--config` to validate a one-off file.

## 10. Building and distribution

- Rust `edition = "2021"`, `rust-version = "1.75"`, macOS 13+; `cargo build --release` produces a single `ymp` binary hosting both daemon and TUI client roles with no extra files.
- `./install.sh`: build release → write a temporary file in the destination directory → self-check execution → atomically rename over `~/.local/bin/ymp` (never overwrite a running daemon's mapped old inode in place, which invalidates macOS code-signing pages and causes `Killed: 9`) → verify the installed version and warn about old sessions still running; `YMP_INSTALL_DIR` changes the destination.
- `./release.sh`: creates `dist/ymp-<version>-<arch>.tar.gz` (binary, `README.md`, `LICENSE`, `INSTALL.txt`) plus SHA-256; builds the current architecture only, package Intel/cross targets on that target.
- Browser-downloaded binaries need `xattr -c` first; the version comes from `Cargo.toml` (currently `0.0.2`).

## 11. Known limitations and verification status

- macOS 13+ only; no cross-platform support.
- `crossfade_ms > 0` is not implemented (P1); startup/update warns and falls back to gapless.
- The `kitty_z = "auto"` whitelist is currently empty (effectively off); zero-refetch negative-z covers and background images require explicit `kitty_z="on"`; real Kitty/Ghostty/WezTerm/tmux negative-z behavior still needs a device matrix check.
- Backgrounds are skipped on non-Kitty, `kitty_z=off`, iTerm2/Blocks/Off; first transcode/parameter changes run synchronously, so very large images may pause briefly; translucent scrims are unavailable (only `background_dim` dims the source image).
- System Now Playing/media-key integration is not implemented yet (config keys under `[integration]` reserved); `notifications` is reserved too.
- Terminal mouse protocols do not report button-less motion, so there is no hover state; narrow sizes such as 46×12 may truncate settings labels (still scrollable/operable).
- Verification boundaries: audible CoreAudio output and hardware hotplug were verified only via silent smoke/virtual injection; real graphical-terminal cover/background/overlay/iTerm2 layering, mouse feel and motion aesthetics need manual acceptance; Opus support on older macOS depends on system AudioToolbox.
- `app.rs/ui.rs` etc. and `--selftest` are kept for compatibility/history; daily use goes through the new TUI and daemon.
