//! Terminal install guide data and one-time notification state (docs/kitty.md §3).
//!
//! This module only owns the data model, the `once/always/never` decision and
//! the persisted "already shown" marker. Drawing the panel is left to the UI.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::Lang;
use crate::term::Caps;

/// Strategy from `[graphics] guide`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuideMode {
    /// Show once per app version + terminal combination (default).
    #[default]
    Once,
    /// Show every time the resolved backend is not Kitty.
    Always,
    /// Never show automatically; `--terminal-guide` still opens it on demand.
    Never,
}

impl GuideMode {
    pub const ALL: [GuideMode; 3] = [Self::Once, Self::Always, Self::Never];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "once" => Some(Self::Once),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

impl fmt::Display for GuideMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One recommended macOS terminal with its Homebrew cask and official page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalOption {
    pub name: &'static str,
    pub brew: &'static str,
    pub url: &'static str,
}

/// Recommended terminals (docs/kitty.md §3.2). We never install or download
/// anything automatically; these are only copyable commands and links.
pub static TERMINALS: [TerminalOption; 3] = [
    TerminalOption {
        name: "kitty",
        brew: "brew install --cask kitty",
        url: "https://sw.kovidgoyal.net/kitty/",
    },
    TerminalOption {
        name: "Ghostty",
        brew: "brew install --cask ghostty",
        url: "https://ghostty.org/",
    },
    TerminalOption {
        name: "WezTerm",
        brew: "brew install --cask wezterm",
        url: "https://wezfurlong.org/wezterm/",
    },
];

pub fn terminals() -> &'static [TerminalOption] {
    &TERMINALS[..]
}

/// Extra tmux settings needed for image passthrough (apply, then restart tmux).
pub static TMUX_HINTS: [&str; 3] = [
    "set -g allow-passthrough on",
    "set -ga update-environment TERM",
    "set -ga update-environment TERM_PROGRAM",
];

pub fn tmux_hints() -> &'static [&'static str] {
    &TMUX_HINTS[..]
}

pub fn tmux_note(lang: Lang) -> &'static str {
    match lang {
        Lang::Cn => "改完后重启 tmux 才会生效。",
        Lang::En => "Restart tmux after applying these settings.",
    }
}

pub fn ssh_note(lang: Lang) -> &'static str {
    match lang {
        Lang::Cn => "SSH 会话：共享内存（shm）传输仅在本机有效，将优先使用直传或 PNG 帧。",
        Lang::En => "SSH session: shared-memory (shm) transfer only works locally; direct transfer or PNG frames are preferred.",
    }
}

pub fn explanation(lang: Lang) -> &'static str {
    match lang {
        Lang::Cn => "当前终端不支持 Kitty 图形协议，封面和图片会改用回退方式显示。",
        Lang::En => "This terminal does not support the Kitty graphics protocol; covers and images fall back to a simpler renderer.",
    }
}

pub fn title(lang: Lang) -> &'static str {
    match lang {
        Lang::Cn => "终端图形引导",
        Lang::En => "Terminal graphics guide",
    }
}

static ACTIONS_CN: [(&str, &str); 4] = [
    ("Enter", "用回退模式继续"),
    ("q", "退出"),
    ("?", "稍后再看 / 查看完整提示"),
    ("o", "在浏览器打开 Kitty 下载页"),
];

static ACTIONS_EN: [(&str, &str); 4] = [
    ("Enter", "continue with fallback rendering"),
    ("q", "quit"),
    ("?", "see you later / show the full hint"),
    ("o", "open the Kitty download page in the browser"),
];

/// Everything the guide panel needs to render (visual layout is the UI's job).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideContent {
    pub term: String,
    pub term_program: String,
    pub kitty: bool,
    pub iterm: bool,
    pub tmux: bool,
    pub ssh: bool,
    pub title: &'static str,
    pub explanation: &'static str,
    pub terminals: &'static [TerminalOption],
    /// Empty unless the current session runs under tmux/screen.
    pub tmux_hints: &'static [&'static str],
    pub tmux_note: Option<&'static str>,
    /// Present only for SSH sessions (shm transfer hint).
    pub ssh_note: Option<&'static str>,
    /// (key, description) pairs for the available choices.
    pub actions: &'static [(&'static str, &'static str)],
}

/// Build the panel data for a detected terminal.
pub fn content(caps: &Caps, lang: Lang) -> GuideContent {
    let en = matches!(lang, Lang::En);
    let tmux = caps.tmux;
    let ssh = caps.ssh;
    GuideContent {
        term: caps.term.clone(),
        term_program: caps.term_program.clone(),
        kitty: caps.kitty,
        iterm: caps.iterm,
        tmux,
        ssh,
        title: title(lang),
        explanation: explanation(lang),
        terminals: terminals(),
        tmux_hints: if tmux { tmux_hints() } else { &[] },
        tmux_note: if tmux { Some(tmux_note(lang)) } else { None },
        ssh_note: if ssh { Some(ssh_note(lang)) } else { None },
        actions: if en { &ACTIONS_EN[..] } else { &ACTIONS_CN[..] },
    }
}

/// Whether the resolved backend needs the guide at all (before applying
/// `graphics.guide` / `--no-guide` / state). A failed forced Kitty backend
/// always needs it; an explicit `off` never does.
pub fn needs_guide(is_kitty_backend: bool, explicit_off: bool, forced_kitty_failed: bool) -> bool {
    forced_kitty_failed || (!is_kitty_backend && !explicit_off)
}

/// Inputs for the pure `once | always | never` decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuideDecision {
    pub mode: GuideMode,
    pub needs_guide: bool,
    /// Only interactive TTY sessions show the guide; `--probe`/tests pass false.
    pub interactive: bool,
    /// `--no-guide`: skip the guide for this run.
    pub no_guide: bool,
    /// `--terminal-guide`: explicitly reopen the guide.
    pub terminal_guide: bool,
    /// The current version + terminal marker was already shown.
    pub already_seen: bool,
}

/// Decide whether the guide should be shown.
///
/// Precedence: non-interactive never shows; `--no-guide` suppresses even an
/// explicit `--terminal-guide`; `--terminal-guide` otherwise reopens the
/// guide regardless of mode or prior state; automatic guides require
/// `needs_guide` and follow `guide = once|always|never`.
pub fn should_show(decision: GuideDecision) -> bool {
    if !decision.interactive || decision.no_guide {
        return false;
    }
    if decision.terminal_guide {
        return true;
    }
    if !decision.needs_guide {
        return false;
    }
    match decision.mode {
        GuideMode::Never => false,
        GuideMode::Always => true,
        GuideMode::Once => !decision.already_seen,
    }
}

/// Stable marker for "this app version on this terminal combination".
pub fn marker(caps: &Caps, app_version: &str) -> String {
    format!(
        "{}|{}|{}|kitty={}|iterm={}|tmux={}|ssh={}",
        app_version,
        caps.term,
        caps.term_program,
        caps.kitty as u8,
        caps.iterm as u8,
        caps.tmux as u8,
        caps.ssh as u8
    )
}

fn state_version() -> u32 {
    1
}

/// Persisted set of markers that have already been shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuideState {
    #[serde(default = "state_version")]
    pub version: u32,
    #[serde(default)]
    pub seen: BTreeSet<String>,
}

impl Default for GuideState {
    fn default() -> Self {
        Self {
            version: state_version(),
            seen: BTreeSet::new(),
        }
    }
}

impl GuideState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_seen(&self, marker: &str) -> bool {
        self.seen.contains(marker)
    }

    /// Record a marker; returns true when it was not present before.
    pub fn mark(&mut self, marker: &str) -> bool {
        self.seen.insert(marker.to_string())
    }

    pub fn forget(&mut self, marker: &str) -> bool {
        self.seen.remove(marker)
    }

    pub fn clear(&mut self) {
        self.seen.clear();
    }
}

/// Result of consulting the state store for one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideOutcome {
    pub show: bool,
    pub marker: String,
    pub already_seen: bool,
}

/// Inputs for [`GuideStore::check`].
#[derive(Debug, Clone, Copy)]
pub struct GuideQuery<'a> {
    pub mode: GuideMode,
    pub caps: &'a Caps,
    pub app_version: &'a str,
    pub needs_guide: bool,
    pub interactive: bool,
    pub no_guide: bool,
    pub terminal_guide: bool,
}

/// One-time guide state stored under the state directory
/// (`<state_dir>/terminal-guide.json`). Missing or corrupt files are treated
/// as "nothing shown yet" so a broken state file never blocks startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideStore {
    state_dir: PathBuf,
}

impl GuideStore {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn state_path(&self) -> PathBuf {
        self.state_dir.join("terminal-guide.json")
    }

    pub fn load(&self) -> GuideState {
        let Ok(text) = std::fs::read_to_string(self.state_path()) else {
            return GuideState::default();
        };
        let mut state: GuideState = serde_json::from_str(&text).unwrap_or_default();
        if state.version == 0 {
            state.version = state_version();
        }
        state
    }

    /// Atomic write (temp file + rename), creating the state directory.
    pub fn save(&self, state: &GuideState) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        let mut bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        bytes.push(b'\n');
        let path = self.state_path();
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.flush()?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    pub fn has_seen(&self, marker: &str) -> bool {
        self.load().is_seen(marker)
    }

    /// Persist that `marker` was shown (call after the user chooses to continue).
    pub fn mark_seen(&self, marker: &str) -> std::io::Result<()> {
        let mut state = self.load();
        state.version = state_version();
        state.mark(marker);
        self.save(&state)
    }

    /// Remove the state file, so `once` shows the guide again next launch.
    pub fn clear(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.state_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Consult the stored marker and return whether to show the guide plus
    /// the marker to record once the user continues.
    pub fn check(&self, query: &GuideQuery<'_>) -> GuideOutcome {
        let marker = marker(query.caps, query.app_version);
        let already_seen = self.has_seen(&marker);
        let show = should_show(GuideDecision {
            mode: query.mode,
            needs_guide: query.needs_guide,
            interactive: query.interactive,
            no_guide: query.no_guide,
            terminal_guide: query.terminal_guide,
            already_seen,
        });
        GuideOutcome {
            show,
            marker,
            already_seen,
        }
    }

    /// Convenience for callers that mark as soon as the guide is displayed.
    pub fn mark_shown(&self, outcome: &GuideOutcome) -> std::io::Result<()> {
        if outcome.show {
            self.mark_seen(&outcome.marker)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(term: &str, program: &str) -> Caps {
        Caps {
            kitty: false,
            iterm: false,
            light: false,
            cell_w: 8,
            cell_h: 17,
            cell_detected: false,
            term: term.to_string(),
            term_program: program.to_string(),
            tmux: false,
            ssh: false,
        }
    }

    fn decision(mode: GuideMode) -> GuideDecision {
        GuideDecision {
            mode,
            needs_guide: true,
            interactive: true,
            no_guide: false,
            terminal_guide: false,
            already_seen: false,
        }
    }

    #[test]
    fn terminal_list_matches_the_spec() {
        let names: Vec<_> = TERMINALS.iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["kitty", "Ghostty", "WezTerm"]);
        assert_eq!(TERMINALS[0].brew, "brew install --cask kitty");
        assert_eq!(TERMINALS[0].url, "https://sw.kovidgoyal.net/kitty/");
        assert_eq!(TERMINALS[1].brew, "brew install --cask ghostty");
        assert_eq!(TERMINALS[1].url, "https://ghostty.org/");
        assert_eq!(TERMINALS[2].brew, "brew install --cask wezterm");
        assert_eq!(TERMINALS[2].url, "https://wezfurlong.org/wezterm/");
        assert_eq!(terminals().len(), 3);
    }

    #[test]
    fn tmux_hints_and_language_helpers() {
        assert_eq!(TMUX_HINTS[0], "set -g allow-passthrough on");
        assert_eq!(TMUX_HINTS[1], "set -ga update-environment TERM");
        assert_eq!(TMUX_HINTS[2], "set -ga update-environment TERM_PROGRAM");
        assert_eq!(tmux_hints(), &TMUX_HINTS[..]);
        assert!(!tmux_note(Lang::Cn).is_empty());
        assert!(!tmux_note(Lang::En).is_empty());
        assert!(!ssh_note(Lang::Cn).is_empty());
        assert!(!ssh_note(Lang::En).is_empty());
    }

    #[test]
    fn guide_mode_parses_round_trips() {
        for mode in GuideMode::ALL {
            assert_eq!(GuideMode::parse(mode.as_str()), Some(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert_eq!(GuideMode::parse("sometimes"), None);
        assert_eq!(GuideMode::default(), GuideMode::Once);
    }

    #[test]
    fn should_show_matrix() {
        // once: shows until seen
        assert!(should_show(decision(GuideMode::Once)));
        let mut seen = decision(GuideMode::Once);
        seen.already_seen = true;
        assert!(!should_show(seen));

        // always: ignores seen, still requires needs_guide
        let mut always = decision(GuideMode::Always);
        always.already_seen = true;
        assert!(should_show(always));
        always.needs_guide = false;
        assert!(!should_show(always));

        // never: no automatic guide
        assert!(!should_show(decision(GuideMode::Never)));

        // --terminal-guide reopens regardless of mode/seen/needs_guide
        let mut forced = decision(GuideMode::Never);
        forced.already_seen = true;
        forced.needs_guide = false;
        forced.terminal_guide = true;
        assert!(should_show(forced));

        // --no-guide and non-interactive sessions never block
        let mut silenced = decision(GuideMode::Once);
        silenced.no_guide = true;
        assert!(!should_show(silenced));
        let mut probe = decision(GuideMode::Once);
        probe.interactive = false;
        assert!(!should_show(probe));

        // no-guide wins over terminal-guide
        let mut both = decision(GuideMode::Once);
        both.terminal_guide = true;
        both.no_guide = true;
        assert!(!should_show(both));
    }

    #[test]
    fn needs_guide_rules() {
        assert!(!needs_guide(true, false, false)); // Kitty backend
        assert!(needs_guide(false, false, false)); // blocks/iTerm fallback
        assert!(!needs_guide(false, true, false)); // explicit off
        assert!(needs_guide(true, false, true)); // forced Kitty failed
        assert!(needs_guide(false, true, true));
    }

    #[test]
    fn content_includes_tmux_and_ssh_only_when_detected() {
        let plain = caps("xterm-256color", "Apple_Terminal");
        let content_plain = content(&plain, Lang::Cn);
        assert_eq!(content_plain.term, "xterm-256color");
        assert_eq!(content_plain.term_program, "Apple_Terminal");
        assert!(content_plain.tmux_hints.is_empty());
        assert!(content_plain.tmux_note.is_none());
        assert!(content_plain.ssh_note.is_none());
        assert_eq!(content_plain.terminals.len(), 3);
        assert_eq!(content_plain.actions.len(), 4);

        let mut remote = caps("tmux-256color", "tmux");
        remote.tmux = true;
        remote.ssh = true;
        let content_remote = content(&remote, Lang::En);
        assert_eq!(content_remote.tmux_hints.len(), 3);
        assert!(content_remote.tmux_note.is_some());
        assert!(content_remote.ssh_note.is_some());
        assert_eq!(content_remote.title, title(Lang::En));
        assert_eq!(content_remote.explanation, explanation(Lang::En));
    }

    #[test]
    fn marker_depends_on_version_and_terminal_combo() {
        let a = caps("xterm-256color", "Apple_Terminal");
        let b = caps("xterm-256color", "Apple_Terminal");
        assert_eq!(marker(&a, "0.1.0"), marker(&b, "0.1.0"));
        assert_ne!(marker(&a, "0.1.0"), marker(&a, "0.2.0"));
        let mut tmux = a.clone();
        tmux.tmux = true;
        assert_ne!(marker(&a, "0.1.0"), marker(&tmux, "0.1.0"));
    }

    #[test]
    fn store_round_trips_seen_markers_with_injected_state_dir() {
        let dir = tempfile::tempdir().unwrap();
        let store = GuideStore::new(dir.path().join("state"));
        let caps = caps("xterm-256color", "Apple_Terminal");
        assert!(!store.has_seen(&marker(&caps, "0.1.0")));

        let query = GuideQuery {
            mode: GuideMode::Once,
            caps: &caps,
            app_version: "0.1.0",
            needs_guide: true,
            interactive: true,
            no_guide: false,
            terminal_guide: false,
        };
        let first = store.check(&query);
        assert!(first.show);
        assert!(!first.already_seen);

        store.mark_seen(&first.marker).unwrap();
        assert!(store.state_path().exists());
        let second = store.check(&query);
        assert!(!second.show);
        assert!(second.already_seen);

        // always mode still shows even after the marker is stored
        let mut always = query;
        always.mode = GuideMode::Always;
        assert!(store.check(&always).show);

        // a different app version is a new marker
        let mut newer = query;
        newer.app_version = "0.2.0";
        assert!(store.check(&newer).show);

        // clear() forgets everything
        store.clear().unwrap();
        assert!(store.check(&query).show);
    }

    #[test]
    fn corrupt_state_file_is_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("terminal-guide.json"), b"not json").unwrap();
        let store = GuideStore::new(dir.path());
        let state = store.load();
        assert_eq!(state.version, 1);
        assert!(state.seen.is_empty());
        store.mark_seen("m").unwrap();
        assert!(store.has_seen("m"));
    }

    #[test]
    fn state_mark_and_forget() {
        let mut state = GuideState::new();
        assert!(state.mark("a"));
        assert!(!state.mark("a"));
        assert!(state.is_seen("a"));
        assert!(state.forget("a"));
        assert!(!state.is_seen("a"));
    }
}
