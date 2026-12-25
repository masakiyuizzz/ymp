//! Full-screen states: too small, tiny, welcome / empty library
//! (design §2.3.8, §2.7, §4.17).

use ratatui::layout::Rect;
use ratatui::Frame;

use crate::theme::TokenId;

use super::super::layout::{MIN_COLS, MIN_ROWS};
use super::super::model::{ConnState, Model};
use super::super::strings::tr;
use super::super::text;
use super::{put, Row};

pub fn draw_tiny(frame: &mut Frame, model: &Model, layout: &super::super::layout::Layout) {
    let message = format!(
        "ymp: {} ({}x{})",
        tr(model.lang, "终端太小", "terminal too small"),
        layout.cols,
        layout.rows
    );
    let row = Row::new().text(&message, model.palette.fg(TokenId::TextPrimary), layout.cols as usize);
    put(frame, Rect::new(0, 0, layout.cols, 1), row.finish(layout.cols as usize));
}

pub fn draw_too_small(frame: &mut Frame, model: &Model, layout: &super::super::layout::Layout) {
    let pal = &model.palette;
    let width = layout.cols as usize;
    let lines = [
        format!(
            "{} · {} {MIN_COLS}x{MIN_ROWS}",
            tr(model.lang, "终端太小", "terminal too small"),
            tr(model.lang, "需要", "needs")
        ),
        format!(
            "{} {}x{}",
            tr(model.lang, "当前", "current"),
            layout.cols,
            layout.rows
        ),
        String::new(),
        tr(
            model.lang,
            "放大窗口，或按 [q] 脱离（后台继续播放）",
            "enlarge the window, or press [q] to detach (playback continues)",
        )
        .to_string(),
    ];
    let top = layout.rows.saturating_sub(lines.len() as u16) / 2;
    for (index, line) in lines.iter().enumerate() {
        let y = top + index as u16;
        if y >= layout.rows {
            break;
        }
        let pad = width.saturating_sub(text::width(line)) / 2;
        let row = Row::new()
            .spaces(pad)
            .text(line, pal.fg(TokenId::TextPrimary), width.saturating_sub(pad));
        put(frame, Rect::new(0, y, layout.cols, 1), row.finish(width));
    }
}

pub fn draw_welcome(frame: &mut Frame, model: &Model, layout: &super::super::layout::Layout) {
    let pal = &model.palette;
    let area = layout.list.unwrap_or(layout.body);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width as usize;
    let lang = model.lang;
    let mut y = area.y + 1;

    let brand = Row::new()
        .tag(pal, "ON AIR", TokenId::AccentPrimary)
        .spaces(2)
        .text("ymp", super::bold(pal.fg(TokenId::AccentPrimary)), 8)
        .finish(width);
    put(frame, Rect::new(area.x, y, area.width, 1), brand);
    y += 2;

    let tagline = tr(
        lang,
        "午夜电台 · 终端里的本地音乐播放器",
        "midnight broadcast · a local music player for the terminal",
    );
    put(
        frame,
        Rect::new(area.x, y, area.width, 1),
        Row::new().text(tagline, pal.fg(TokenId::TextSecondary), width).finish(width),
    );
    y += 2;

    let (headline, examples) = if model.library.scanning {
        (
            format!(
                "{} … {} {}",
                tr(lang, "正在扫描", "scanning"),
                model.library.tracks.len(),
                tr(lang, "首", "tracks")
            ),
            Vec::new(),
        )
    } else if matches!(model.conn, ConnState::Connecting) {
        (
            tr(lang, "正在连接会话 …", "connecting to the session ...").to_string(),
            Vec::new(),
        )
    } else {
        (
            tr(lang, "还没有曲库。指定一个目录开始：", "no library yet. point ymp at a folder:").to_string(),
            vec![
                ("ymp ~/Music", tr(lang, "打开界面", "open the UI")),
                (
                    "ymp ~/Music --play -m shuffle",
                    tr(lang, "扫描后随机播放", "scan then shuffle"),
                ),
                (
                    "ymp play ~/Music/Album",
                    tr(lang, "在已有会话里播放", "play inside a running session"),
                ),
            ],
        )
    };

    put(
        frame,
        Rect::new(area.x, y, area.width, 1),
        Row::new().text(&headline, pal.fg(TokenId::TextPrimary), width).finish(width),
    );
    y += 1;

    if model.library.tracks.is_empty() && !model.library.scanning {
        let extensions = model.cfg.library.extensions.join(" ");
        let row = Row::new()
            .text(
                &format!(
                    "{}: {}",
                    tr(lang, "支持", "supported"),
                    extensions
                ),
                pal.fg(TokenId::TextMuted),
                width,
            )
            .finish(width);
        y += 1;
        if y < area.y + area.height {
            put(frame, Rect::new(area.x, y, area.width, 1), row);
        }
    }

    for (command, note) in examples {
        y += 1;
        if y >= area.y + area.height {
            break;
        }
        let row = Row::new()
            .text("$", pal.fg(TokenId::AccentSecondary), 1)
            .spaces(1)
            .text(command, pal.fg(TokenId::TextPrimary), width / 2)
            .spaces(2)
            .text_fit(note, pal.fg(TokenId::TextMuted), width);
        put(frame, Rect::new(area.x, y, area.width, 1), row.finish(width));
    }

    let hints = format!(
        "[{}] {}    [{}] {}    [{}] {}    [{}] {}",
        model.keymap.primary_key("open_dir").unwrap_or("ctrl+o"),
        tr(lang, "输入曲库路径", "enter library paths"),
        model.keymap.primary_key("terminal_guide").unwrap_or("ctrl+t"),
        tr(lang, "终端安装引导", "terminal guide"),
        model.keymap.primary_key("help").unwrap_or("?"),
        tr(lang, "帮助", "help"),
        model.keymap.primary_key("detach").unwrap_or("q"),
        tr(lang, "脱离", "detach"),
    );
    let hint_y = area.y + area.height.saturating_sub(1);
    if hint_y > y {
        put(
            frame,
            Rect::new(area.x, hint_y, area.width, 1),
            Row::new().text(&hints, pal.fg(TokenId::HintKey), width).finish(width),
        );
    }
}
