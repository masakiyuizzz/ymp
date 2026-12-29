//! Terminal-too-small guard page.

use ratatui::buffer::Buffer;

use super::{bold, fill, put_center};
use super::super::model::Model;
use super::super::strings::tr;
use crate::theme::TokenId;

pub fn draw_too_small(buf: &mut Buffer, model: &Model, cols: u16, rows: u16) {
    if cols == 0 || rows == 0 {
        return;
    }
    let pal = &model.palette;
    fill(buf, *buf.area(), pal.pair(TokenId::TextPrimary, TokenId::BgBase));
    let lang = model.lang;
    let area = ratatui::layout::Rect::new(0, 0, cols, rows);
    let mid = rows / 2;
    let lines: Vec<String> = if cols >= 40 {
        vec![
            tr(lang, "终端窗口过小", "Terminal window too small").to_string(),
            format!("{} {}×{} · {} 46×12", tr(lang, "当前", "now"), cols, rows, tr(lang, "最小", "min")),
            tr(lang, "请放大窗口或 Ctrl+Q 退出", "Enlarge the window or press Ctrl+Q").to_string(),
        ]
    } else {
        vec![
            tr(lang, "窗口过小", "Too small").to_string(),
            format!("{}×{} · {} 46×12", cols, rows, tr(lang, "最小", "min")),
            tr(lang, "放大窗口 / Ctrl+Q", "Enlarge / Ctrl+Q").to_string(),
        ]
    };
    let start = mid.saturating_sub(lines.len() as u16 / 2);
    for (i, line) in lines.iter().enumerate() {
        let style = if i == 0 { bold(pal.fg(TokenId::TextPrimary)) } else { pal.fg(TokenId::TextSecondary) };
        put_center(buf, area, start + i as u16, line, style);
    }
}
