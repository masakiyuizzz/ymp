# ymp

[中文](README.md) | English

**Docs:** [Technical Documentation](docs/en-US/technical.md) · [Copyright & License](docs/en-US/license.md)

ymp 0.0.2 is a local music player for the macOS terminal: a background daemon keeps playing while the TUI is just a UI you can detach from and reattach to at any time. It scans your local library, reads tags, cover art and local lyrics, plays through a custom lock-free audio engine, and ships Kitty cover art with negative-z layering, themes, custom background images, queues, playlists, a settings page, a file picker and remappable keys.

![ymp initial main UI](docs/en-US/images/normal.webp)

*Screenshot: the ymp initial main UI (lyrics toggled off with `y` when captured for a cleaner frame): top bar with view tabs and quick buttons; left library list with a collapsible queue panel; right stage with cover, track info and spectrum.*

## How it works

- Written in Rust with ratatui / crossterm; **macOS 13+ only** (developed and verified on Apple Silicon).
- **Background sessions**: each session has its own daemon (Unix socket + JSON Lines protocol). Closing the UI (`q` / `Ctrl+C`) detaches while playback continues; running `ymp` again reattaches automatically; snapshots keep queue, position, volume and mode.
- **Audio engine**: Symphonia decoding plus macOS native AudioToolbox for ALAC; cpal / CoreAudio output; lock-free SPSC ring buffer and separate spectrum tap, decoder worker for preloading and gapless transitions, windowed-sinc resampling, ReplayGain, perceptual volume curve, multichannel downmixing and device selection.
- **Library**: directories / single files / `.m3u8` input, persistent index cache reused incrementally by path+mtime+size, cover payloads never read during scanning; All/Albums/Artists/Folders views, live filtering, sorting, playlists and local LRC/embedded lyrics.
- **Graphics & themes**: Kitty graphics for cover art (with negative `z` layering so overlays cover it cleanly), iTerm2 inline images and half-block fallback; 35 semantic tokens, four built-in themes (`midnight / paper / glass / amber`), `themes/*.toml` customization and terminal background images with a Kitty transcode cache.
- **TUI**: redesigned layout, mouse-drag resize/collapse panels, settings page, yazi-style file/folder tree picker, command palette, dynamic keymap help, terminal install guide and motion design; interactions work with both mouse and keyboard.

## Screenshots

### CLI help (`ymp -h`)

![ymp -h CLI help](docs/en-US/images/cli-help.webp)

*Screenshot: the categorized, colored help of `ymp -h`: commands grouped by purpose with title/content hierarchy, width-aware wrapping and CJK line breaking.*

### TUI key help (`?`)

![TUI key help overlay](docs/en-US/images/tui-help.webp)

*Screenshot: the dynamic key help overlay opened with `?`: generated from the active keymap, scrollable by keyboard and mouse.*

### Settings page

![Settings page](docs/en-US/images/setting.webp)

*Screenshot: the Settings page (`s` cycles to Settings): switch theme and language, select/import/clear background images and tune their parameters, toggle mouse, animations and more; changes preview live and are written back preserving comments.*

### Stage-only view

![Stage-only view: song metadata on the left, lyrics on the right](docs/en-US/images/s-full.webp)

*Screenshot: the stage-only view with the left pane collapsed: cover art and song metadata on the left, synced scrolling lyrics on the right.*

## Features

### Sessions and background playback

- Start or attach a daemon per session name (`--session NAME`, default `default`); multiple sessions are isolated.
- `q` / `Ctrl+C` closes the UI while playback continues; `Ctrl+Q` or `ymp quit` stops playback and ends the session.
- Session snapshots live in `~/.local/state/ym/ymp/` and restore queue/position/volume/mode on restart (paused by default); a session with no UI and no playback exits after `session.idle_exit_secs`.
- CLI remote control for running sessions (play/pause/next/prev/seek/volume/status/quit).

### Library and browsing

- Recursive or single-level directory scans, single audio files and `.m3u8` playlists; hidden directories and common irrelevant folders are skipped.
- Reads title, artist, album artist, album, disc number, track number, year and duration; missing tags fall back sensibly (title = filename, album = folder name, artist = Unknown Artist).
- Views: **All / Albums / Artists / Folders / Settings**; albums/artists/folders drill down through a full breadcrumb stack (e.g. `Artists / Akami / piano_BenTenz`), with `Esc` stepping back one level at a time.
- Live search filter, multiple sort keys (album/artist/title/year/path/track), jump to now playing (`Ctrl+G`), follow playback (`f`).
- Playlists: open/play/delete/save the current queue or library as `~/.config/ym/ymp/playlists/*.m3u8` (overwrite confirmation supported).

### Queue and playback modes

- Queue is separate from the browse list: `Enter` replaces the queue with the visible list and starts playing; `e` play next, `a` append, `x`/`Delete` remove, `K`/`J` move up/down, `Ctrl+U` clear.
- Five presets: `seq`, `rev`, `shuffle` (shuffle once without repeats, current track pinned first), `one` single-track repeat, `all` list repeat; repeat can also be cycled independently; `prev` prefers actual playback history.
- Failed tracks are skipped with a notice; consecutive failures up to the queue length stop playback with the error kept, avoiding loops; output device errors never skip tracks.

### Audio

- Formats: `mp3 / flac / m4a(AAC/ALAC) / aac / wav / aiff / ogg / opus` and more depending on Symphonia and macOS codecs; ALAC uses native AudioToolbox.
- Gapless playback and next-track preload, audible-position + device-latency aware end detection, precise seek reusing the open decoder, windowed-sinc resampling, ReplayGain (track/album, preamp, clipping protection), perceptual/linear volume curves with smooth mute, and multichannel downmixing.
- Output device selection, fallback to the default device when missing, recovery when the default device changes; out-of-range buffer requests are silently clamped into the device-supported range.
- Spectrum is computed and streamed by the daemon only while a UI client is attached and playing (1024-point FFT, logarithmic bands, configurable bands/rows/style/fps/smoothing); no CPU is spent when paused or headless.

### Local lyrics

- Automatically loads sidecar `.lrc` files with the same name (case-insensitive) or embedded lyrics (Vorbis / ID3 USLT).
- Supports multiple timestamps, `[offset:]`, CJK text and plain-text fallback; highlights the current line and auto-scrolls with playback/seek/pause (`lyrics_follow` can disable it); centered empty state when no lyrics exist.

### Themes, colors and background images

- Four built-in themes: `midnight` (Tokyo Night cool blue night), `paper` (Gruvbox Light warm paper), `glass` (Rosé Pine, transparent-terminal friendly with `bg.base` not painted), `amber` (amber CRT monochrome warm).
- `theme = "auto"` selects `theme_auto_dark` / `theme_auto_light` based on the OSC 11 terminal background brightness; unknown replies default to dark.
- Custom themes: `~/.config/ym/ymp/themes/<name>.toml` can override 35 semantic tokens (`[bg] [text] [accent] [state] [border] [spectrum] [lyrics] [progress] [hint]`), with 256-color/ANSI16 fallbacks, `NO_COLOR` and `icons = auto|unicode|nerd|ascii` degradation.
- **Background images**: theme TOML supports `background_image / background_fit / background_scale / background_position / background_x / background_y / background_dim`; sources may live in `~/.config/ym/ymp/backgrounds/` and the Kitty transcode cache is stored in `~/.config/ym/ymp/backgrounds/.kitty/` (reused on hit, rebuilt on parameter/terminal-size changes, bounded variant count). Backgrounds are drawn on a separate Kitty layer beneath covers and text and require `[graphics] kitty_z = "on"` (only when Kitty and negative z are active; otherwise skipped with a notice).
- Backgrounds can be imported/selected/adjusted from Settings and auto-enable `kitty_z`: importing or selecting a background persists `[graphics] kitty_z = "on"` into `config.toml` while preserving comments, so no manual config edit is needed.

### TUI layout and interaction

- Top bar: current session/status, view tabs (All/Albums/Artists/Folders/Settings), `[s] [t] [v]` collapse/queue buttons, command palette, quick menu, search, help and clickable mode/volume controls.
- Left pane (`s`): current view on top, collapsible queue panel below (VS Code-style panel). Drag the horizontal divider to resize; dragging below a minimum collapses it; collapsed state keeps a one-line full-width button, and clicking it or pressing `v` expands/collapses; **Settings and Folders views hide the queue bar/panel entirely**.
- Stage (`t`): cover + info + spectrum on the left and lyrics on the right form one visual group centered horizontally and vertically; the left/stage divider can be dragged to resize, collapses when too small, and clicking `[s]` / `[t]` in the top bar (or the keys) restores it; hiding cover/spectrum/lyrics re-centers the remaining content.
- Settings page (`s` → Settings): switch themes (built-in/user/auto), switch Chinese/English, select/import/clear backgrounds and adjust fit/position/scale/x/y/dim, toggle mouse/animations/background layer mode; changes preview live and are written back preserving comments.
- File/folder picker: "import image…" in Settings opens an image file tree; `Ctrl+O` / quick menu opens a folder tree to pick library roots. The yazi-style modal supports path breadcrumb, directories-first sorting, icon tiers, filter (`/`), hidden files (`.`), `Ctrl+L` path jump (paste supported), right-side preview/metadata, mouse wheel/click/double-click and buttons; manual path entry remains as a fallback.
- Command palette (`Ctrl+K`): category tabs (All/Actions/Tracks/Playlists/Themes) are clickable with the mouse; items support wheel/click-select/double-click execute.
- Help overlay (`?`) is generated from `effective_keymap()`; terminal install guide (`Ctrl+T` / `--terminal-guide`) shows Homebrew commands and links for Kitty/Ghostty/WezTerm plus tmux/SSH hints.
- Mouse: top/bottom buttons, tabs, list/queue click-select, double-click play, progress click/drag, overlay wheel/click, divider dragging; every window previously reachable only by shortcut also has a clickable entry (quick menu `≡`, etc.).
- Motion: selection/focus, overlay enter/exit, toast, progress smoothing, spectrum, loading and lyrics follow frame budgets and `ui.max_fps`; `ui.animations`/`reduce_motion` can disable them; idle performs no redraws.

## Requirements

- **macOS 13 or newer** (developed and verified on Apple Silicon).
- A terminal supporting the **Kitty graphics protocol** (kitty, Ghostty, WezTerm, ELYTerminal, etc.) gives the best covers/background/negative-z layering; iTerm2 inline images and half blocks (Blocks) are fallbacks, so any terminal works (`-g auto|kitty|iterm|blocks|off`).
- No ffmpeg or other external player is required; `ymp --probe` reports terminal and audio backend capabilities.
- Terminals without Kitty support show a first-run install guide with `brew install --cask kitty` and similar commands/links.

## Installation

Requires a Rust toolchain (`rustup` or Homebrew `rust`, `rust-version = "1.75"`).

### Build from source

```bash
git clone https://github.com/masakiyuizzz/ymp.git
cd ymp
./install.sh          # cargo build --release, installs to ~/.local/bin/ymp
```

`install.sh` builds the release binary, writes and self-checks a temporary file in the destination directory, then atomically renames it over `~/.local/bin/ymp`. This avoids overwriting a binary still mapped by a running old ymp daemon in place — truncating it invalidates macOS code-signing pages so every later launch dies with `Killed: 9` (exit code 137). `YMP_INSTALL_DIR` changes the install directory. If old sessions are still running, the script notes that they keep the previous binary until `ymp quit --all` or a session restart.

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

- In the UI, `Space` plays/pauses, `?` opens the dynamic key help, `q` detaches with playback continuing, and `Ctrl+Q` stops and ends the session.
- Without a path argument ymp uses the current directory (or `[library] default_dir`); directories, files and `.m3u8` playlists are all valid launch targets.

## Command line (streamlined)

ymp's CLI is intentionally small; daily use lives in the TUI. Removed legacy commands/options (`queue`, `playlist`, `mode`, `repeat`, `mute`, `stop` subcommands and several niche launch flags) return a short hint and exit code 2; the capabilities remain available inside the TUI.

### Launch options

| Option | Value | Default | Description |
| --- | --- | --- | --- |
| `[PATH]...` | directories / audio files / `.m3u8` | cwd/config | Library/queue inputs, merged and deduplicated |
| `--session <NAME>` | `[A-Za-z0-9._-]{1,64}` | `default` | Session name; starts one when missing |
| `-m, --mode <MODE>` | `seq` `rev` `shuffle` `one` `all` | `seq` | Playback preset |
| `--volume <0-100>` | 0–100 | `80` | Starting volume (runtime changes go to the session snapshot) |
| `--play` | flag | off | Start playing after building the library |
| `-g, --graphics <BACKEND>` | `auto` `kitty` `iterm` `blocks` `off` | `auto` | Cover backend |
| `--no-guide` / `--terminal-guide` | flag | — | Skip/show the terminal install guide |
| `--probe [--json]` | flag | — | Print terminal/audio/config-path probe and exit |
| `--lang <cn|en>` | `cn` / `en` | config | UI language; alone it only saves the preference and exits |
| `-h` / `--help` / `-v` / `-V` / `--version` | — | — | Concise/full help, version info |

Hidden debug entry points remain: `--config <FILE>`, `--no-restore`, `--quit` (legacy alias), `--daemon-internal`, `--render`, `--selftest`, `--print-default-config`.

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

## Configuration

Main config: `~/.config/ym/ymp/config.toml` (resolution: `YM_CONFIG_DIR` > `$XDG_CONFIG_HOME/ym` > `$HOME/.config/ym`; hidden `--config <FILE>` selects a one-off file).

- The legacy `~/.config/ymp/config` `lang` is migrated into the new file automatically; the old file is kept and can be removed manually.
- `ymp --lang cn|en` and Settings changes are written back preserving comments; unknown keys warn once, bad types/ranges exit 2 with `file:line: key`.
- Themes: `~/.config/ym/ymp/themes/<name>.toml`; background sources: `~/.config/ym/ymp/backgrounds/`; Kitty transcode cache: `~/.config/ym/ymp/backgrounds/.kitty/`; playlists: `~/.config/ym/ymp/playlists/*.m3u8`.
- Session state/snapshots: `~/.local/state/ym/ymp/`; index/cover caches: `~/.cache/ym/ymp/`.
- `ymp --print-default-config` prints every key (`[playback] [audio] [library] [graphics] [lyrics] [session] [integration] [ui] [keys]`).

Minimal example:

```toml
# ~/.config/ym/ymp/config.toml
lang = "cn"                # cn | en
theme = "auto"             # auto | midnight | paper | glass | amber | custom name
theme_auto_dark = "midnight"
theme_auto_light = "paper"

[playback]
volume = 80
gapless = true
replaygain = "off"         # off | track | album

[audio]
device = "default"         # device name or UID
sample_rate = "auto"       # auto | 44100 | 48000 | 96000
output_buffer_ms = 150

[graphics]
backend = "auto"           # auto | kitty | iterm | blocks | off
kitty_z = "auto"           # auto | on | off; on is needed for zero-refetch overlays/backgrounds
spectrum = true
spectrum_bands = 16

[ui]
mouse = true
animations = "auto"        # auto | on | off
icons = "auto"             # auto | unicode | nerd | ascii
background = "terminal"    # terminal | solid | tint
max_fps = 30

# [keys] overrides, e.g.:
# play_pause = ["space"]
```

### Theme and background example

```toml
# ~/.config/ym/ymp/themes/midnight.toml (background_* top-level keys go before [meta])
background_image = "night.png"   # relative to backgrounds/; absolute or ~/... also accepted
background_fit = "cover"         # cover | contain | stretch | center
background_scale = 1.0           # 0.1..=10.0
background_position = "center"   # center | top | bottom | left | right | corners | custom
background_x = 0                 # -100..=100
background_y = 0
background_dim = 0.0             # 0.0..=1.0

[meta]
base = "dark"                    # inherit built-in dark/light tokens below overrides
```

Importing or selecting a background in Settings automatically writes `[graphics] kitty_z = "on"` into `config.toml` and applies it live; manually configured theme backgrounds need `kitty_z` enabled once.

## Keyboard shortcuts

Defaults can be overridden by action name under `[keys]` in `~/.config/ym/ymp/config.toml` (multiple keys per action, `[]` unbinds, conflicts error at load); help and footer hints are generated from the active keymap.

| Key / action | Effect |
| --- | --- |
| `q` / `Ctrl+C` | Detach the UI; playback continues in the background |
| `Ctrl+Q` | Stop playback and end the session |
| `Esc` | Layered: close overlay → clear filter/exit input → leave group/settings → detach |
| `?` / `h` | Help overlay |
| `Space` | Play / pause (plays selection when idle) |
| `Enter` / `l` | Play selection (replace queue with visible list) / enter group |
| `n` / `Tab`, `p` / `Shift+Tab` | Next / previous track |
| `←`/`→`, `,`/`.` | Seek back/forward 5s |
| `Shift+←/→` | Seek back/forward 30s |
| `+`/`-`, `0` | Volume ±5, mute toggle |
| `j`/`k` or `↓`/`↑`, `d`/`u`, `g`/`G` | List move, page, top/bottom |
| `1`–`5`, `m`, `r` | Five presets, cycle mode, cycle repeat |
| `s` | Cycle views (All→Albums→Artists→Folders→Settings); restores a collapsed left pane first |
| `t` | Collapse / restore the stage (cover + lyrics area) |
| `v` | Expand/collapse the left queue panel (shows a notice in Settings/Folders) |
| `y` / `c` / `z` | Toggle lyrics / cover / spectrum |
| `/` | Search filter (Enter uses results as queue, Esc cancels) |
| `e` / `a` / `x` / `K` / `J` / `Ctrl+U` | Play next / append / remove / move up / move down / clear queue |
| `Ctrl+G` / `f` | Select now playing / toggle follow playback |
| `Ctrl+P` / `Ctrl+S` | Open playlists / save queue as playlist |
| `F5` / `Ctrl+R` / `Ctrl+T` | Rescan library / refresh cover cache / terminal install guide |
| `w` / `Ctrl+←` | Cycle focus / previous focus |
| `Ctrl+K` | Command palette (category tabs clickable) |
| `Ctrl+O` | Open library folder picker |
| `Alt+1~4` | Jump directly to All/Albums/Artists/Folders |
| Mouse | Top/bottom buttons, list/queue click and double-click, wheel, progress click/drag, overlay click/wheel, divider drag resize/collapse |

While typing in text inputs (search, path/save-name/filter, command palette filter), character keys belong to the input; in Settings, `c`/`z`/`y` still toggle cover/spectrum/lyrics when not editing text.

## Layout and mouse

- **Top bar**: status lamp (click = play/pause), view tabs, `[s] [t] [v]` pane buttons, `[cmd]`, quick menu `[≡]`, help, search, playlists, mode/volume etc. Every overlay has a clickable entry.
- **Left pane**: current list/settings + draggable queue panel. Drag the left/stage vertical divider to resize; dragging below the minimum collapses the pane; the collapsed edge handle can drag it back or click `[s]` / `[t]` in the top bar to restore. The collapsed queue is a full-width one-line centered button.
- **Stage**: cover (with track info/spectrum) and lyrics sit side by side, dynamically sized and centered as one group horizontally and vertically; when the left pane collapses the stage uses the remaining width and re-centers; lyric empty state and hiding any part re-center everything.
- **Overlays**: Help, command palette, file picker and settings prompts use solid panels while keeping the underlying UI visible (no opaque black scrim); keyboard, mouse wheel, click/double-click and click-outside-to-close are supported.

## Known limitations

- macOS 13+ only; no Linux/Windows builds.
- `crossfade_ms > 0` is not implemented yet; ymp warns and falls back to gapless on startup/update.
- The tested-terminal whitelist for `kitty_z = "auto"` is currently empty (resolves to `off`); cover negative-z layering and background images require explicitly setting `kitty_z = "on"` in a Kitty-capable terminal (importing/selecting a background in Settings enables it automatically).
- Background images depend on Kitty negative z; `kitty_z=off`, iTerm2, Blocks and Off skip backgrounds with a notice. Transcoding runs synchronously on first use or parameter/size change, so very large images may pause briefly.
- System Now Playing / media-key integration is not implemented yet (config keys reserved).
- Terminal mouse protocols do not report hover motion without a button, so there is no hover highlight; narrow terminals (e.g. 46×12) may truncate some settings labels but remain scrollable and operable.
- Negative-z layering, iTerm2 cover overlay, true-color half-block preview, real CoreAudio listening and device hotplug are still worth verifying manually across terminals; Opus support on older macOS depends on system AudioToolbox.
- `--selftest` keeps the legacy self-check path; `--render` renders the new TUI offscreen as text.

## Feedback and contributions

Please report issues through GitHub [Issues](https://github.com/masakiyuizzz/ymp/issues) or submit improvements through [Pull Requests](https://github.com/masakiyuizzz/ymp/pulls). For terminal/graphics issues, attaching `ymp --probe --json` output and your terminal type helps a lot.

## Documentation and license

- [Technical Documentation](docs/en-US/technical.md): session protocol, audio pipeline, library index, graphics/themes, layout and testing details
- [Copyright & License](docs/en-US/license.md): MIT + NO CLAUDE License (MITNC-1.0)
- [中文 README](README.md)
