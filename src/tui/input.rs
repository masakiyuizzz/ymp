//! Key canonicalisation and the action key map (design §8.4).
//!
//! Keys are resolved through `Config::effective_keymap()`, never through a
//! hard-coded default table, so `[keys]` overrides and unbinding work.

use std::collections::{BTreeMap, HashMap};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::config::{Config, KEY_ACTIONS};

#[derive(Debug, Clone, Default)]
pub struct KeyMap {
    by_key: HashMap<String, String>,
    by_action: BTreeMap<String, Vec<String>>,
}

impl KeyMap {
    pub fn from_config(cfg: &Config) -> Self {
        let effective = cfg.effective_keymap();
        let mut by_key: HashMap<String, String> = HashMap::new();
        let mut by_action: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for action in KEY_ACTIONS {
            let keys = effective.get(*action).cloned().unwrap_or_default();
            for key in &keys {
                by_key.entry(key.clone()).or_insert_with(|| (*action).to_string());
            }
            by_action.insert((*action).to_string(), keys);
        }
        // Actions that only exist in a user config still get a reverse entry.
        for (action, keys) in &effective {
            by_action.entry(action.clone()).or_insert_with(|| keys.clone());
            for key in keys {
                by_key.entry(key.clone()).or_insert_with(|| action.clone());
            }
        }
        Self { by_key, by_action }
    }

    pub fn action_for(&self, key: &str) -> Option<&str> {
        self.by_key.get(key).map(String::as_str)
    }

    pub fn keys_for(&self, action: &str) -> &[String] {
        self.by_action
            .get(action)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn primary_key(&self, action: &str) -> Option<&str> {
        self.keys_for(action).first().map(String::as_str)
    }

    /// `n / Tab`, or an em dash when the action is unbound (design §4.14).
    pub fn display_keys(&self, action: &str) -> String {
        let keys = self.keys_for(action);
        if keys.is_empty() {
            return "\u{2014}".to_string();
        }
        keys.iter()
            .map(|key| pretty_key(key))
            .collect::<Vec<_>>()
            .join(" / ")
    }

    #[allow(dead_code)]
    pub fn actions(&self) -> impl Iterator<Item = &String> {
        self.by_action.keys()
    }

    /// Resolve a key event to an action, trying the most specific spelling
    /// first.
    pub fn resolve(&self, event: &KeyEvent) -> Option<String> {
        for candidate in candidates(event) {
            if let Some(action) = self.action_for(&candidate) {
                return Some(action.to_string());
            }
        }
        None
    }
}

/// Human key label matching the design table: `space` → `Space`, `ctrl+f` →
/// `Ctrl+F`, `shift+left` → `Shift+←`, `f5` → `F5`. Single characters keep
/// their case (`G` stays `G`, `g` stays `g`).
pub fn pretty_key(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if raw.chars().count() == 1 {
        return raw.to_string();
    }
    let named = |part: &str| -> Option<&'static str> {
        Some(match part {
            "space" => "Space",
            "enter" => "Enter",
            "esc" => "Esc",
            "tab" => "Tab",
            "backtab" => "Shift+Tab",
            "up" => "↑",
            "down" => "↓",
            "left" => "←",
            "right" => "→",
            "pgup" => "PgUp",
            "pgdn" => "PgDn",
            "home" => "Home",
            "end" => "End",
            "delete" => "Del",
            "insert" => "Ins",
            "backspace" => "Backspace",
            _ => return None,
        })
    };
    let mut parts: Vec<String> = Vec::new();
    for part in raw.split('+') {
        if part.is_empty() {
            parts.push("+".to_string());
            continue;
        }
        if let Some(label) = match part {
            "ctrl" => Some("Ctrl"),
            "alt" => Some("Alt"),
            "shift" => Some("Shift"),
            _ => None,
        } {
            parts.push(label.to_string());
            continue;
        }
        if let Some(label) = named(part) {
            parts.push(label.to_string());
            continue;
        }
        let is_fn = part.len() >= 2
            && part.starts_with('f')
            && part[1..].chars().all(|c| c.is_ascii_digit());
        if is_fn {
            parts.push(format!("F{}", &part[1..]));
            continue;
        }
        if raw.contains('+') && part.chars().count() == 1 {
            parts.push(part.to_uppercase());
        } else {
            parts.push(part.to_string());
        }
    }
    parts.join("+")
}

fn format_key(ctrl: bool, alt: bool, shift: bool, base: &str) -> String {
    let mut out = String::new();
    if ctrl {
        out.push_str("ctrl+");
    }
    if alt {
        out.push_str("alt+");
    }
    if shift {
        out.push_str("shift+");
    }
    out.push_str(base);
    out
}

/// Candidate spellings for one key event, most specific first.
pub fn candidates(event: &KeyEvent) -> Vec<String> {
    if event.kind == KeyEventKind::Release {
        return Vec::new();
    }
    let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let alt = event.modifiers.contains(KeyModifiers::ALT);
    let shift = event.modifiers.contains(KeyModifiers::SHIFT);

    // Named key `space` is how `[keys]` spells the space bar (the config
    // validator only accepts single characters or named keys), so the space
    // character must canonicalise to "space". The literal " " stays as a
    // compatibility candidate for user bindings written as a single space.
    let (base, is_char, implied_shift, literal_space) = match event.code {
        KeyCode::Char(' ') => ("space".to_string(), true, false, true),
        KeyCode::Char(c) => (c.to_string(), true, false, false),
        KeyCode::Enter => ("enter".to_string(), false, false, false),
        KeyCode::Esc => ("esc".to_string(), false, false, false),
        KeyCode::Tab => ("tab".to_string(), false, false, false),
        KeyCode::BackTab => ("tab".to_string(), false, true, false),
        KeyCode::Up => ("up".to_string(), false, false, false),
        KeyCode::Down => ("down".to_string(), false, false, false),
        KeyCode::Left => ("left".to_string(), false, false, false),
        KeyCode::Right => ("right".to_string(), false, false, false),
        KeyCode::PageUp => ("pgup".to_string(), false, false, false),
        KeyCode::PageDown => ("pgdn".to_string(), false, false, false),
        KeyCode::Home => ("home".to_string(), false, false, false),
        KeyCode::End => ("end".to_string(), false, false, false),
        KeyCode::Delete => ("delete".to_string(), false, false, false),
        KeyCode::Insert => ("insert".to_string(), false, false, false),
        KeyCode::Backspace => ("backspace".to_string(), false, false, false),
        KeyCode::F(n) => (format!("f{n}"), false, false, false),
        _ => return Vec::new(),
    };
    let shift = shift || implied_shift;

    let mut out: Vec<String> = Vec::new();
    out.push(format_key(ctrl, alt, shift, &base));
    if is_char {
        if shift {
            out.push(base.clone());
        }
        if shift || ctrl {
            let lower = base.to_lowercase();
            if lower != base {
                out.push(format_key(ctrl, alt, false, &lower));
            }
        }
    }
    if !out.contains(&base) {
        out.push(base.clone());
    }
    if literal_space && !shift {
        out.push(" ".to_string());
    }
    out.dedup();
    out
}

/// The single most specific spelling (used by tests and logging).
#[allow(dead_code)]
pub fn canonical(event: &KeyEvent) -> Option<String> {
    candidates(event).into_iter().next()
}
