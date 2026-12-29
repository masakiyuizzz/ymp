//! Dynamic key help (design §4.14).
//!
//! Every entry comes from `Config::effective_keymap()`; unbound actions are
//! shown with an em dash instead of a key.

use super::model::Model;
use super::strings::{action_label, ActionGroup};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpEntry {
    pub action: String,
    pub keys: String,
    pub label: &'static str,
    pub bound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpGroup {
    pub title: &'static str,
    pub entries: Vec<HelpEntry>,
}

/// Build the grouped help for the current key map and language.
pub fn build(model: &Model) -> Vec<HelpGroup> {
    let mut groups: Vec<HelpGroup> = ActionGroup::ALL
        .iter()
        .map(|group| HelpGroup {
            title: group.title(model.lang),
            entries: Vec::new(),
        })
        .collect();
    for action in crate::config::KEY_ACTIONS {
        let group = ActionGroup::group_of(action);
        let index = ActionGroup::ALL
            .iter()
            .position(|candidate| *candidate == group)
            .unwrap_or(1);
        let keys = model.keymap.display_keys(action);
        let bound = !model.keymap.keys_for(action).is_empty();
        let label = action_label(model.lang, action).unwrap_or("?");
        groups[index].entries.push(HelpEntry {
            action: (*action).to_string(),
            keys,
            label,
            bound,
        });
    }
    groups
}

/// The four mandatory path lines at the bottom of the help overlay
/// (design §4.14).
#[allow(dead_code)]
pub fn path_block(lang: crate::i18n::Lang) -> Vec<(&'static str, &'static str)> {
    use crate::i18n::Lang::*;
    match lang {
        Cn => vec![
            ("配置", "~/.config/ym/ymp/config.toml"),
            ("主题", "~/.config/ym/ymp/themes/<name>.toml"),
            ("播放列表", "~/.config/ym/ymp/playlists/*.m3u8"),
            (
                "旧配置",
                "~/.config/ymp/config 的 lang 会自动迁移并保留旧文件",
            ),
        ],
        En => vec![
            ("config", "~/.config/ym/ymp/config.toml"),
            ("themes", "~/.config/ym/ymp/themes/<name>.toml"),
            ("playlists", "~/.config/ym/ymp/playlists/*.m3u8"),
            (
                "legacy",
                "lang from ~/.config/ymp/config is migrated; the old file is kept",
            ),
        ],
    }
}
