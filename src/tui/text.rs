//! Display-width aware text helpers (design §3.1).
//!
//! Every width calculation goes through `unicode-width`; nothing in the UI
//! counts `char`s, so CJK titles keep the ledger columns aligned.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const ELLIPSIS: &str = "\u{2026}";

pub fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

pub fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Truncate to `max` display columns, appending a one-column ellipsis.
pub fn truncate(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    if max == 1 {
        return ELLIPSIS.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = char_width(c);
        if used + w + 1 > max {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push_str(ELLIPSIS);
    out
}

/// Middle truncation for paths: keeps the head and the tail.
pub fn truncate_middle(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    if max <= 3 {
        return truncate(text, max);
    }
    let budget = max - 1;
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;
    let mut head = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = char_width(c);
        if used + w > head_budget {
            break;
        }
        head.push(c);
        used += w;
    }
    let mut tail: Vec<char> = Vec::new();
    let mut tail_used = 0usize;
    for c in text.chars().rev() {
        let w = char_width(c);
        if tail_used + w > tail_budget {
            break;
        }
        tail.push(c);
        tail_used += w;
    }
    tail.reverse();
    let mut out = head;
    out.push_str(ELLIPSIS);
    out.extend(tail);
    out
}

/// Pad on the right up to `width` columns (truncating when too long).
#[allow(dead_code)]
pub fn fit(text: &str, max: usize) -> String {
    let cut = truncate(text, max);
    let used = width(&cut);
    if used >= max {
        return cut;
    }
    let mut out = cut;
    out.push_str(&" ".repeat(max - used));
    out
}

/// Pad on the left up to `width` columns (numeric columns).
#[allow(dead_code)]
pub fn fit_left(text: &str, max: usize) -> String {
    let cut = truncate(text, max);
    let used = width(&cut);
    if used >= max {
        return cut;
    }
    let mut out = " ".repeat(max - used);
    out.push_str(&cut);
    out
}

/// Greedy wrap that breaks on spaces for latin text and anywhere for CJK.
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    if max == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut used = 0usize;
        for token in tokens(raw) {
            let w = width(&token);
            if used + w > max && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            if w > max {
                // Hard break for over-long tokens.
                for c in token.chars() {
                    let cw = char_width(c);
                    if used + cw > max {
                        lines.push(std::mem::take(&mut current));
                        used = 0;
                    }
                    current.push(c);
                    used += cw;
                }
                continue;
            }
            current.push_str(&token);
            used += w;
        }
        lines.push(current);
    }
    lines
}

/// Split into wrap tokens: words keep their trailing space, CJK and other
/// wide characters become single-character tokens.
fn tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    for c in text.chars() {
        if char_width(c) > 1 {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
            out.push(c.to_string());
        } else if c == ' ' {
            word.push(c);
            out.push(std::mem::take(&mut word));
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Byte-safe slice of the first `max` display columns.
#[allow(dead_code)]
pub fn head(text: &str, max: usize) -> &str {
    let mut used = 0usize;
    for (index, c) in text.char_indices() {
        let w = char_width(c);
        if used + w > max {
            return &text[..index];
        }
        used += w;
    }
    text
}
