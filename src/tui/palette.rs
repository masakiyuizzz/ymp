//! Command palette model (design §4.19, §8.4).

use crate::daemon::PlaylistInfo;

use super::model::{Model, Row};
use super::strings::action_label;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteKind {
    Action,
    Track,
    Album,
    Playlist,
    Theme,
}

impl PaletteKind {
    #[allow(dead_code)]
    pub fn tag(self) -> &'static str {
        match self {
            PaletteKind::Action => "ACT",
            PaletteKind::Track => "TRACK",
            PaletteKind::Album => "ALBUM",
            PaletteKind::Playlist => "PL",
            PaletteKind::Theme => "THEME",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PalettePayload {
    Action(String),
    /// Path of a track.
    Track(String),
    /// Group key of an album / artist row.
    Group(String),
    Playlist(String),
    Theme(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub kind: PaletteKind,
    pub title: String,
    pub subtitle: String,
    pub key_hint: String,
    pub payload: PalettePayload,
}

/// Category filter order used by `tab` (design §8.4).
pub const CATEGORIES: [&str; 5] = ["all", "actions", "tracks", "playlists", "themes"];

pub fn category_label(index: usize, lang: crate::i18n::Lang) -> &'static str {
    use super::strings::tr;
    match index {
        1 => tr(lang, "动作", "actions"),
        2 => tr(lang, "曲目", "tracks"),
        3 => tr(lang, "播放列表", "playlists"),
        4 => tr(lang, "主题", "themes"),
        _ => tr(lang, "全部", "all"),
    }
}

/// Build every candidate item. Cheap enough to rebuild on each keystroke for
/// libraries up to a few thousand tracks; the palette is closed otherwise.
pub fn build_items(
    model: &Model,
    themes: &[String],
    playlists: &[PlaylistInfo],
) -> Vec<PaletteItem> {
    let mut items: Vec<PaletteItem> = Vec::new();
    for action in crate::config::KEY_ACTIONS {
        let label = action_label(model.lang, action).unwrap_or("?");
        items.push(PaletteItem {
            kind: PaletteKind::Action,
            title: label.to_string(),
            subtitle: String::new(),
            key_hint: model.keymap.display_keys(action),
            payload: PalettePayload::Action((*action).to_string()),
        });
    }
    for row in &model.rows {
        match row {
            Row::Track(index) => {
                if let Some(track) = model.snapshot.tracks.get(*index) {
                    items.push(PaletteItem {
                        kind: PaletteKind::Track,
                        title: track.display_title(),
                        subtitle: track.artist.clone(),
                        key_hint: String::new(),
                        payload: PalettePayload::Track(
                            track.path.to_string_lossy().into_owned(),
                        ),
                    });
                }
            }
            Row::Group(group) => {
                items.push(PaletteItem {
                    kind: PaletteKind::Album,
                    title: group.title.clone(),
                    subtitle: group.subtitle.clone(),
                    key_hint: String::new(),
                    payload: PalettePayload::Group(group.key.clone()),
                });
            }
        }
    }
    for playlist in playlists {
        items.push(PaletteItem {
            kind: PaletteKind::Playlist,
            title: playlist.name.clone(),
            subtitle: format!("{}", playlist.entries),
            key_hint: String::new(),
            payload: PalettePayload::Playlist(playlist.name.clone()),
        });
    }
    for theme in themes {
        items.push(PaletteItem {
            kind: PaletteKind::Theme,
            title: theme.clone(),
            subtitle: String::new(),
            key_hint: String::new(),
            payload: PalettePayload::Theme(theme.clone()),
        });
    }
    items
}

/// Match score: exact prefix beats substring beats subsequence.
pub fn score(query: &str, text: &str) -> Option<u32> {
    if query.is_empty() {
        return Some(0);
    }
    let query = query.to_lowercase();
    let text = text.to_lowercase();
    if text.starts_with(&query) {
        return Some(300);
    }
    if let Some(position) = text.find(&query) {
        return Some(200 - (position as u32).min(100));
    }
    let mut chars = query.chars();
    let mut wanted = chars.next()?;
    let mut hits = 0u32;
    for c in text.chars() {
        if c == wanted {
            hits += 1;
            match chars.next() {
                Some(next) => wanted = next,
                None => return Some(100 + hits.min(50)),
            }
        }
    }
    None
}

/// Filtered item indices, best first, capped at `limit`.
pub fn filter(items: &[PaletteItem], query: &str, category: usize, limit: usize) -> Vec<usize> {
    let mut scored: Vec<(u32, usize)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let category_ok = match category {
            1 => item.kind == PaletteKind::Action,
            2 => matches!(item.kind, PaletteKind::Track | PaletteKind::Album),
            3 => item.kind == PaletteKind::Playlist,
            4 => item.kind == PaletteKind::Theme,
            _ => true,
        };
        if !category_ok {
            continue;
        }
        let haystack = format!("{} {}", item.title, item.subtitle);
        if let Some(value) = score(query, &haystack) {
            scored.push((value, index));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(limit).map(|(_, index)| index).collect()
}
