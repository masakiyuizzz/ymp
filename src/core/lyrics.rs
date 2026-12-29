//! Lyrics: local sidecar .lrc lookup, embedded tag lyrics, LRC / enhanced LRC
//! / YRC parsing and online lyric merging (docs/ymp.md section 4.4,
//! YMP-OPS-07, docs/ymp-v0.0.3.md section 4.9).
//!
//! - Sources: same-folder same-stem .lrc first, then embedded lyrics read via
//!   lofty (ID3 USLT / Vorbis LYRICS / MP4 copyright-lyr all map to
//!   ItemKey::Lyrics). No network access; online payloads are merged by
//!   [`parse_online_lyrics`] from strings supplied by the online service.
//! - Local parser: [mm:ss], [mm:ss.xx], [mm:ss.xxx], multiple timestamps per
//!   line, [offset:+/-ms], CRLF, untimed text lines (plain view), metadata tags
//!   such as [ti:...] ignored, non-UTF-8 input decoded lossily. Enhanced LRC
//!   (`<mm:ss.xx>` word tags) and YRC (LRC style `[start,dur](ws,wd,0)word`
//!   and per-line JSON `{"t":...,"c":[{"tx":...,"tr":[offset,dur]}]}`) add
//!   word timings.
//! - Timing model: `LyricLine::time_ms` keeps the raw line timestamp for
//!   compatibility; `end_ms` and `LyricWord` timestamps use the same raw
//!   millisecond timeline. Missing timings are never invented: `end_ms` is
//!   derived from an explicit duration or the next line when possible
//!   (otherwise `None`), and words without timing stay zero-length.
//! - Offset semantics: the combined offset is file [offset:] + [lyrics]
//!   offset_ms. A line becomes active when
//!   time_ms <= position_ms + effective_offset_ms (positive offset makes lyrics
//!   appear earlier). Seek/pause just re-evaluate the playback position.
//!   [`Lyrics::effective_position_ms`], [`Lyrics::line_progress`] and
//!   [`Lyrics::word_progress`] apply the combined offset for UI consumers.

use std::fs;
use std::path::{Path, PathBuf};

use lofty::config::ParseOptions;
use lofty::prelude::*;
use lofty::probe::Probe;

use crate::config::LyricsConfig;
use crate::core::track::Track;

/// Fallback duration used only by [`Lyrics::line_progress`] interpolation when
/// neither an explicit end nor a following line exists. The model
/// (`LyricLine::end_ms`) stays `None` in that case; this constant never fills
/// line or word timings.
pub const LINE_PROGRESS_FALLBACK_MS: u64 = 5_000;

/// Tolerance for aligning translation timestamps to main lyric lines.
pub const TRANSLATION_ALIGN_TOLERANCE_MS: i64 = 120;

/// Where the loaded lyrics came from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LyricsSource {
    #[default]
    None,
    Sidecar(PathBuf),
    Embedded,
    /// Merged from an online lyric payload by [`parse_online_lyrics`].
    Online,
}

/// One timed word inside a lyric line (YRC or enhanced LRC).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LyricWord {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// One timed lyric line. time_ms is the raw timestamp from the source.
///
/// `end_ms` holds an explicit duration end from the source or the next line's
/// start when it could be derived from the timeline; otherwise it is `None`
/// (see [`Lyrics::line_end_ms`]). `words` is empty for ordinary LRC lines;
/// `translation` is attached by timestamp alignment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LyricLine {
    pub time_ms: i64,
    pub text: String,
    pub end_ms: Option<u64>,
    pub words: Vec<LyricWord>,
    pub translation: Option<String>,
}

/// Parsed lyrics plus offset metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lyrics {
    /// Timed lines, sorted by time (stable).
    pub lines: Vec<LyricLine>,
    /// Untimed text lines (shown as plain text when there are no timed lines).
    pub plain: Vec<String>,
    /// [offset:...] found inside the LRC file.
    pub file_offset_ms: i32,
    /// [lyrics] offset_ms from configuration.
    pub user_offset_ms: i32,
    pub source: LyricsSource,
}

/// One row of the scrolling lyrics view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricViewLine {
    /// Global line index (into Lyrics::lines or Lyrics::plain).
    pub index: usize,
    pub time_ms: Option<i64>,
    pub text: String,
    pub current: bool,
}

/// Visible window of lyrics for a given position and height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsView {
    pub lines: Vec<LyricViewLine>,
    /// Current line index (global), None before the first timestamp, for plain
    /// text, or when there are no lyrics.
    pub current: Option<usize>,
    /// First global line index shown in the window.
    pub scroll: usize,
    pub total_lines: usize,
    /// True when there is nothing to show (empty state).
    pub empty: bool,
    /// True when untimed plain text is being shown.
    pub plain: bool,
}

impl Lyrics {
    /// Empty lyrics carrying the configured user offset.
    pub fn empty(user_offset_ms: i32) -> Self {
        Self {
            user_offset_ms,
            ..Default::default()
        }
    }

    /// Combined offset: file [offset:] + [lyrics] offset_ms.
    pub fn effective_offset_ms(&self) -> i32 {
        self.file_offset_ms.saturating_add(self.user_offset_ms)
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.plain.is_empty()
    }

    pub fn is_timed(&self) -> bool {
        !self.lines.is_empty()
    }

    /// Playback position expressed on the lyrics timeline (raw position plus
    /// the combined file + user offset). Negative when a negative offset puts
    /// the timeline before zero.
    pub fn effective_position_ms(&self, position_ms: u64) -> i64 {
        let position = position_ms.min(i64::MAX as u64) as i64;
        position.saturating_add(self.effective_offset_ms() as i64)
    }

    /// Apply the configured `[lyrics] offset_ms` (builder style). Online
    /// parsing returns `user_offset_ms = 0`; call this (or set the public
    /// field) so the combined offset matches the local `load_lyrics` path.
    pub fn with_user_offset(mut self, user_offset_ms: i32) -> Self {
        self.user_offset_ms = user_offset_ms;
        self
    }

    /// Index of the active timed line at position_ms (last line whose
    /// timestamp is <= position + effective offset). None before the first line.
    pub fn current_index(&self, position_ms: u64) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        let threshold = self.effective_position_ms(position_ms);
        let count = self.lines.partition_point(|line| line.time_ms <= threshold);
        if count == 0 {
            None
        } else {
            Some(count - 1)
        }
    }

    /// Active line at position_ms.
    pub fn current_line(&self, position_ms: u64) -> Option<&LyricLine> {
        self.current_index(position_ms)
            .and_then(|index| self.lines.get(index))
    }

    /// Raw start of line `index` in milliseconds (clamped at zero).
    pub fn line_start_ms(&self, index: usize) -> Option<u64> {
        self.lines.get(index).map(|line| line.time_ms.max(0) as u64)
    }

    /// End of line `index` in milliseconds when it can be derived: the parsed
    /// `end_ms` when it lies after the start, else the next line's start when
    /// that is later. `None` when no end is known (for example the last line
    /// of an LRC file without a duration).
    pub fn line_end_ms(&self, index: usize) -> Option<u64> {
        let line = self.lines.get(index)?;
        let start = line.time_ms.max(0) as u64;
        if let Some(end) = line.end_ms {
            if end > start {
                return Some(end);
            }
        }
        self.lines
            .get(index + 1)
            .map(|next| next.time_ms.max(0) as u64)
            .filter(|next| *next > start)
    }

    /// Progress through line `index` at `position_ms` in `0.0..=1.0` (combined
    /// offset applied). Returns `0.0` before the line starts and for an unknown
    /// index. When no end can be derived, interpolation falls back to
    /// [`LINE_PROGRESS_FALLBACK_MS`] without storing a duration in the model.
    pub fn line_progress(&self, index: usize, position_ms: u64) -> f32 {
        let Some(line) = self.lines.get(index) else {
            return 0.0;
        };
        let start = line.time_ms.max(0) as u64;
        let start_i = start.min(i64::MAX as u64) as i64;
        let effective = self.effective_position_ms(position_ms);
        if effective < start_i {
            return 0.0;
        }
        let end = self
            .line_end_ms(index)
            .unwrap_or_else(|| start.saturating_add(LINE_PROGRESS_FALLBACK_MS));
        if end <= start {
            return 1.0;
        }
        let elapsed = (effective - start_i) as f64;
        let total = (end - start) as f64;
        ((elapsed / total) as f32).clamp(0.0, 1.0)
    }

    /// Progress through word `word_index` of line `line_index` at
    /// `position_ms` in `0.0..=1.0` (combined offset applied). Words without
    /// real timing (zero-length) jump from `0.0` to `1.0` at their start;
    /// unknown line/word indices return `0.0`.
    pub fn word_progress(&self, line_index: usize, word_index: usize, position_ms: u64) -> f32 {
        let Some(word) = self
            .lines
            .get(line_index)
            .and_then(|line| line.words.get(word_index))
        else {
            return 0.0;
        };
        let effective = self.effective_position_ms(position_ms);
        let start = word.start_ms.min(i64::MAX as u64) as i64;
        if effective < start {
            return 0.0;
        }
        if word.end_ms <= word.start_ms {
            return 1.0;
        }
        let end = word.end_ms.min(i64::MAX as u64) as i64;
        if effective >= end {
            return 1.0;
        }
        let elapsed = (effective - start) as f64;
        let total = (word.end_ms - word.start_ms) as f64;
        ((elapsed / total) as f32).clamp(0.0, 1.0)
    }

    /// Index of the word currently being sung (the last word whose start is at
    /// or before the effective position) in line `line_index`. `None` when the
    /// line has no words or the position is before the first word.
    pub fn current_word_index(&self, line_index: usize, position_ms: u64) -> Option<usize> {
        let line = self.lines.get(line_index)?;
        if line.words.is_empty() {
            return None;
        }
        let effective = self.effective_position_ms(position_ms);
        let mut current = None;
        for (index, word) in line.words.iter().enumerate() {
            let start = word.start_ms.min(i64::MAX as u64) as i64;
            if start <= effective {
                current = Some(index);
            }
        }
        current
    }

    /// Scrolling window for the given playback position and visible height.
    /// Keeps the current line centered while possible; returns the empty state
    /// when there are no lyrics.
    pub fn view(&self, position_ms: u64, height: usize) -> LyricsView {
        if self.is_empty() {
            return LyricsView {
                lines: Vec::new(),
                current: None,
                scroll: 0,
                total_lines: 0,
                empty: true,
                plain: false,
            };
        }
        if !self.lines.is_empty() {
            let total = self.lines.len();
            let current = self.current_index(position_ms);
            let effective_height = height.max(1);
            let scroll = match current {
                Some(cur) => cur
                    .saturating_sub(effective_height / 2)
                    .min(total.saturating_sub(effective_height)),
                None => 0,
            };
            let mut lines = Vec::new();
            if height > 0 {
                let end = (scroll + height).min(total);
                for index in scroll..end {
                    lines.push(LyricViewLine {
                        index,
                        time_ms: Some(self.lines[index].time_ms),
                        text: self.lines[index].text.clone(),
                        current: current == Some(index),
                    });
                }
            }
            return LyricsView {
                lines,
                current,
                scroll,
                total_lines: total,
                empty: false,
                plain: false,
            };
        }
        // Untimed plain text.
        let total = self.plain.len();
        let lines = self
            .plain
            .iter()
            .take(height)
            .enumerate()
            .map(|(index, text)| LyricViewLine {
                index,
                time_ms: None,
                text: text.clone(),
                current: false,
            })
            .collect();
        LyricsView {
            lines,
            current: None,
            scroll: 0,
            total_lines: total,
            empty: false,
            plain: true,
        }
    }
}

/// Parse a timestamp body (inside brackets) as milliseconds.
/// Accepts mm:ss, mm:ss.x, mm:ss.xx, mm:ss.xxx (extra fraction digits are
/// truncated to milliseconds).
fn parse_timestamp(inner: &str) -> Option<i64> {
    let inner = inner.trim();
    let (min_part, rest) = inner.split_once(':')?;
    if min_part.is_empty() || !min_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (sec_part, frac_part) = match rest.split_once('.') {
        Some((sec, frac)) => (sec, Some(frac)),
        None => (rest, None),
    };
    if sec_part.is_empty() || !sec_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: i64 = min_part.parse().ok()?;
    let seconds: i64 = sec_part.parse().ok()?;
    let frac_ms: i64 = match frac_part {
        None => 0,
        Some(frac) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let digits: String = frac.chars().take(3).collect();
            let mut value: i64 = digits.parse().ok()?;
            for _ in digits.len()..3 {
                value *= 10;
            }
            value
        }
    };
    Some(minutes * 60_000 + seconds * 1_000 + frac_ms)
}

fn parse_offset_tag(inner: &str) -> Option<i32> {
    let (key, value) = inner.split_once(':')?;
    if !key.trim().eq_ignore_ascii_case("offset") {
        return None;
    }
    value.trim().parse::<i32>().ok()
}

/// LRC metadata tags like [ti:...], [ar:...], [al:...], [by:...], [length:...].
fn is_metadata_tag(inner: &str) -> bool {
    let Some((key, _value)) = inner.split_once(':') else {
        return false;
    };
    let key = key.trim();
    !key.is_empty() && key.len() <= 16 && key.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Parse LRC text. user_offset_ms is [lyrics] offset_ms and is added to the
/// file's own [offset:...] value.
pub fn parse_lrc(content: &str, user_offset_ms: i32) -> Lyrics {
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut timed: Vec<(LyricLine, bool)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut file_offset_ms: i32 = 0;

    for raw_line in normalized.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut rest = line;
        let mut times: Vec<i64> = Vec::new();
        let mut tag_only = false;
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                break;
            };
            let inner = &rest[1..close];
            if let Some(ts) = parse_timestamp(inner) {
                times.push(ts);
                rest = rest[close + 1..].trim_start();
                continue;
            }
            if let Some(offset) = parse_offset_tag(inner) {
                file_offset_ms = offset;
                tag_only = true;
                rest = rest[close + 1..].trim_start();
                continue;
            }
            if is_metadata_tag(inner) {
                tag_only = true;
                rest = rest[close + 1..].trim_start();
                continue;
            }
            // Not a tag (for example "[Chorus]") -> keep as lyric text.
            break;
        }
        let text = rest.trim();
        if !times.is_empty() {
            if text.is_empty() {
                // Timestamp-only line (instrumental gap): nothing to show.
                continue;
            }
            for ts in times {
                let (line_text, words, end_ms, open_word) = build_timed_lrc_line(text, ts);
                timed.push((
                    LyricLine {
                        time_ms: ts,
                        text: line_text,
                        end_ms,
                        words,
                        translation: None,
                    },
                    open_word,
                ));
            }
        } else if tag_only {
            // Metadata / offset lines ([ti:...], [offset:...]) are not lyrics.
            continue;
        } else if !text.is_empty() {
            plain.push(text.to_string());
        }
    }

    timed.sort_by_key(|(line, _)| line.time_ms);
    let mut open_flags: Vec<bool> = timed.iter().map(|(_, open)| *open).collect();
    let mut lines: Vec<LyricLine> = timed.into_iter().map(|(line, _)| line).collect();
    fill_line_end_times(&mut lines);
    // An open final enhanced-LRC word ends with the line (next line / trailing
    // tag), or stays zero-length when no bound exists.
    for (line, open) in lines.iter_mut().zip(open_flags.drain(..)) {
        if !open {
            continue;
        }
        if let Some(word) = line.words.last_mut() {
            let end = line.end_ms.unwrap_or(word.start_ms).max(word.start_ms);
            word.end_ms = end;
        }
    }
    Lyrics {
        lines,
        plain,
        file_offset_ms,
        user_offset_ms,
        source: LyricsSource::None,
    }
}

fn normalize_lyrics_text(content: &str) -> String {
    content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// First `[offset:...]` value found in the document (used to inherit a file
/// offset when the main source is YRC but the offset tag lives in the LRC).
fn find_offset_tag(content: &str) -> Option<i32> {
    let normalized = normalize_lyrics_text(content);
    for raw in normalized.split('\n') {
        let mut rest = raw.trim();
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                break;
            };
            let inner = &rest[1..close];
            if let Some(offset) = parse_offset_tag(inner) {
                return Some(offset);
            }
            if parse_timestamp(inner).is_none() && !is_metadata_tag(inner) {
                break;
            }
            rest = rest[close + 1..].trim_start();
        }
    }
    None
}

/// Fill missing line ends from the following line's start. Never invents a
/// duration for the last line or for zero-length gaps.
fn fill_line_end_times(lines: &mut [LyricLine]) {
    for index in 0..lines.len() {
        if lines[index].end_ms.is_some() {
            continue;
        }
        let start = lines[index].time_ms.max(0) as u64;
        let next_start = lines.get(index + 1).map(|next| next.time_ms.max(0) as u64);
        if let Some(next_start) = next_start {
            if next_start > start {
                lines[index].end_ms = Some(next_start);
            }
        }
    }
}

fn sort_and_fill_lines(lines: &mut [LyricLine]) {
    lines.sort_by_key(|line| line.time_ms);
    fill_line_end_times(lines);
}

/// Parse the content after a leading LRC timestamp as enhanced LRC.
///
/// `<mm:ss.xx>` tags are word boundaries; anything else (including plain
/// angle text or malformed tags) stays lyric text. Returns `None` when no
/// valid tag exists (ordinary LRC). The bool reports whether the final word is
/// "open" (started by a tag but not closed by another tag or trailing tag), so
/// its end can be bounded by the next line after sorting.
fn parse_enhanced_words(
    content: &str,
    line_start_ms: i64,
) -> Option<(String, Vec<LyricWord>, Option<u64>, bool)> {
    let line_start = line_start_ms.max(0) as u64;
    let mut tags: Vec<(usize, usize, u64)> = Vec::new();
    let mut search = 0usize;
    while search < content.len() {
        let Some(relative_open) = content[search..].find('<') else {
            break;
        };
        let open = search + relative_open;
        let Some(relative_close) = content[open + 1..].find('>') else {
            break;
        };
        let close = open + 1 + relative_close;
        match parse_timestamp(&content[open + 1..close]) {
            Some(ms) if ms >= 0 => {
                tags.push((open, close + 1, ms as u64));
                search = close + 1;
            }
            _ => {
                search = open + 1;
            }
        }
    }
    if tags.is_empty() {
        return None;
    }

    let mut text = String::new();
    let mut words: Vec<LyricWord> = Vec::new();
    let mut cursor = 0usize;
    let mut word_start = line_start;
    let mut last_tag: Option<u64> = None;
    for (open, after, raw_time) in &tags {
        // Keep word timings monotonic even if a source emits a backwards tag.
        let time = (*raw_time).max(word_start);
        let part = &content[cursor..*open];
        text.push_str(part);
        if !part.is_empty() {
            words.push(LyricWord {
                text: part.to_string(),
                start_ms: word_start,
                end_ms: time,
            });
        }
        word_start = time;
        last_tag = Some(time);
        cursor = *after;
    }
    let tail = &content[cursor..];
    text.push_str(tail);
    let open_word = last_tag.is_some() && !tail.is_empty();
    if open_word {
        // Real start, no known end yet: placeholder zero length until the
        // following line (or a trailing tag) bounds it; never a fixed duration.
        words.push(LyricWord {
            text: tail.to_string(),
            start_ms: word_start,
            end_ms: word_start,
        });
    }
    // A trailing tag with no text after it acts as the explicit line end.
    let end_ms = last_tag.filter(|_| tail.is_empty());
    Some((text, words, end_ms, open_word))
}

fn build_timed_lrc_line(content: &str, ts: i64) -> (String, Vec<LyricWord>, Option<u64>, bool) {
    match parse_enhanced_words(content, ts) {
        Some((text, words, end_ms, open_word)) => (text, words, end_ms, open_word),
        None => (content.to_string(), Vec::new(), None, false),
    }
}

/// Convert a non-negative JSON number (integer or float) to milliseconds.
/// Floats round to the nearest millisecond; negative, non-finite or
/// non-numeric values return `None`.
fn json_number_to_u64(value: &serde_json::Value) -> Option<u64> {
    let serde_json::Value::Number(number) = value else {
        return None;
    };
    if let Some(integer) = number.as_u64() {
        return Some(integer);
    }
    if let Some(integer) = number.as_i64() {
        return (integer >= 0).then_some(integer as u64);
    }
    loose_f64_to_u64(number.as_f64()?)
}

fn loose_f64_to_u64(value: f64) -> Option<u64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    // Rust's float-to-int cast saturates at u64::MAX.
    Some(value.round() as u64)
}

/// Timing value for `tr`: JSON numbers as well as numeric strings (e.g.
/// `"500"` or `"500.0"`) are accepted and converted safely.
fn json_timing_to_u64(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(integer) = trimmed.parse::<u64>() {
                return Some(integer);
            }
            loose_f64_to_u64(trimmed.parse::<f64>().ok()?)
        }
        _ => json_number_to_u64(value),
    }
}

/// Parse one JSON YRC line:
/// `{"t": line_start_ms, "c": [{"tx": text, "tr": [offset, duration]}]}`.
///
/// Parsing is deliberately lenient so one odd scalar does not drop the line:
/// `t` accepts integers or floats (fractional values round to the nearest
/// millisecond), `tr` may contain numbers or numeric strings, and a `tr` that
/// is not an array or has fewer than two convertible values means the word has
/// no known timing (its text is kept at the current cursor with zero length;
/// no duration is invented). A line whose JSON, `t`, or text is unusable
/// returns `None`; callers skip only that line.
///
/// `tr` semantics (same convention as CNMPlayer's parser): `tr[0]` is the word
/// start offset relative to the line's `t` (not absolute), and `tr[1]` is the
/// word duration, so `word.start_ms = t + tr[0]`, `word.end_ms = start + tr[1]`.
/// If no word on the line carries timing at all, `words` is cleared and
/// `end_ms` is left for next-line derivation.
fn parse_json_yrc_line(raw: &str) -> Option<LyricLine> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let object = value.as_object()?;
    let line_start = object.get("t").and_then(json_number_to_u64)?;
    let items: &[serde_json::Value] = object
        .get("c")
        .and_then(|c| c.as_array())
        .map(|c| c.as_slice())
        .unwrap_or(&[]);
    let mut words = Vec::with_capacity(items.len());
    let mut text = String::new();
    let mut cursor = line_start;
    let mut timed_end: Option<u64> = None;
    for item in items {
        let Some(word) = item.as_object() else {
            continue;
        };
        let Some(tx) = word.get("tx").and_then(|tx| tx.as_str()) else {
            continue;
        };
        if tx.is_empty() {
            continue;
        }
        let timing = word
            .get("tr")
            .and_then(|tr| tr.as_array())
            .and_then(|values| {
                if values.len() < 2 {
                    return None;
                }
                let offset = json_timing_to_u64(&values[0])?;
                let duration = json_timing_to_u64(&values[1])?;
                Some((offset, duration))
            });
        let (start, end) = if let Some((offset, duration)) = timing {
            let start = line_start.saturating_add(offset);
            let end = start.saturating_add(duration);
            timed_end = Some(timed_end.map_or(end, |previous| previous.max(end)));
            (start, end)
        } else {
            (cursor, cursor)
        };
        cursor = end;
        text.push_str(tx);
        words.push(LyricWord {
            text: tx.to_string(),
            start_ms: start,
            end_ms: end,
        });
    }
    if text.trim().is_empty() {
        return None;
    }
    let end_ms = match timed_end {
        Some(end) if end > line_start => Some(end),
        _ => {
            if timed_end.is_none() {
                words.clear();
            }
            None
        }
    };
    Some(LyricLine {
        time_ms: line_start.min(i64::MAX as u64) as i64,
        text,
        end_ms,
        words,
        translation: None,
    })
}

/// A complete `(wordStart, wordDur, x)` tag inside an LRC-style YRC line.
struct YrcWordTag {
    open: usize,
    after: usize,
    start: u64,
    dur: u64,
}

/// Find complete `(u,u,0)` tags. The third field must be the literal `0`;
/// ordinary parentheses such as `(2026)`, `(1,2)`, `(1,2,3)`, `(1,2,3,4)` or
/// `(a,b,c)` are not tags and stay lyric text.
fn yrc_word_tags(content: &str) -> Vec<YrcWordTag> {
    let mut tags = Vec::new();
    let mut search = 0usize;
    while search < content.len() {
        let Some(relative_open) = content[search..].find('(') else {
            break;
        };
        let open = search + relative_open;
        let Some(relative_close) = content[open + 1..].find(')') else {
            break;
        };
        let close = open + 1 + relative_close;
        let inner = &content[open + 1..close];
        let parsed = (|| {
            let mut fields = inner.split(',');
            let start = fields.next()?.trim();
            let duration = fields.next()?.trim();
            let third = fields.next()?.trim();
            if fields.next().is_some() {
                return None;
            }
            // YRC word tags always carry literal `0` as the third field; other
            // parenthesised triples such as lyric text `(1,2,3)` stay text.
            if start.is_empty()
                || duration.is_empty()
                || third != "0"
                || !start.bytes().all(|b| b.is_ascii_digit())
                || !duration.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            Some((start.parse::<u64>().ok()?, duration.parse::<u64>().ok()?))
        })();
        match parsed {
            Some((start, dur)) => {
                tags.push(YrcWordTag {
                    open,
                    after: close + 1,
                    start,
                    dur,
                });
                search = close + 1;
            }
            None => search = open + 1,
        }
    }
    tags
}

/// Parse an exact `[start,duration]` pair (LRC-style YRC header). LRC time
/// tags like `[00:01.00]` and metadata tags do not match.
fn parse_lrc_style_pair(inner: &str) -> Option<(u64, u64)> {
    let mut parts = inner.split(',');
    let start = parts.next()?.trim();
    let duration = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }
    if start.is_empty()
        || duration.is_empty()
        || !start.bytes().all(|b| b.is_ascii_digit())
        || !duration.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((start.parse().ok()?, duration.parse().ok()?))
}

/// Parse one LRC-style YRC line: `[start,duration](wordStart,wordDur,0)word...`.
/// Returns `None` when the header pair or at least one complete word tag is
/// missing, or when the line has no lyric text.
fn parse_lrc_style_yrc_line(raw: &str) -> Option<LyricLine> {
    let close = raw.find(']')?;
    let (line_start, line_duration) = parse_lrc_style_pair(&raw[1..close])?;
    let content = &raw[close + 1..];
    let tags = yrc_word_tags(content);
    if tags.is_empty() {
        return None;
    }

    let mut text = String::new();
    let mut words: Vec<LyricWord> = Vec::new();
    let mut computed_end = line_start.saturating_add(line_duration);

    // Text before the first tag has no word time: keep it as a zero-length
    // word at the line start instead of dropping text or inventing duration.
    let leading = &content[..tags[0].open];
    if !leading.is_empty() {
        text.push_str(leading);
        words.push(LyricWord {
            text: leading.to_string(),
            start_ms: line_start,
            end_ms: line_start,
        });
    }
    for (index, tag) in tags.iter().enumerate() {
        let word_end = tag.start.saturating_add(tag.dur);
        computed_end = computed_end.max(word_end);
        let segment_end = tags.get(index + 1).map_or(content.len(), |next| next.open);
        let segment = &content[tag.after..segment_end];
        if segment.is_empty() {
            continue;
        }
        text.push_str(segment);
        words.push(LyricWord {
            text: segment.to_string(),
            start_ms: tag.start,
            end_ms: word_end,
        });
    }
    if text.trim().is_empty() {
        return None;
    }
    let end_ms = (computed_end > line_start).then_some(computed_end);
    Some(LyricLine {
        time_ms: line_start.min(i64::MAX as u64) as i64,
        text,
        end_ms,
        words,
        translation: None,
    })
}

/// Parse YRC text in either encoding: per-line JSON or LRC style. Returns
/// `None` when no valid timed YRC line exists (callers then fall back to LRC).
fn parse_yrc(content: &str) -> Option<Vec<LyricLine>> {
    let normalized = normalize_lyrics_text(content);
    let mut lines = Vec::new();
    for raw in normalized.split('\n') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        if raw.starts_with('[') {
            if let Some(close) = raw.find(']') {
                if parse_offset_tag(&raw[1..close]).is_some() {
                    continue;
                }
            }
        }
        let parsed = if raw.starts_with('{') {
            parse_json_yrc_line(raw)
        } else if raw.starts_with('[') {
            parse_lrc_style_yrc_line(raw)
        } else {
            None
        };
        if let Some(line) = parsed {
            if !line.text.trim().is_empty() {
                lines.push(line);
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    sort_and_fill_lines(&mut lines);
    Some(lines)
}

/// Strip valid enhanced-LRC word tags from a translation line, keeping all
/// other text (translations render as one line of text).
fn enhanced_lrc_plain_text(content: &str) -> String {
    let mut text = String::new();
    let mut cursor = 0usize;
    let mut search = 0usize;
    while search < content.len() {
        let Some(relative_open) = content[search..].find('<') else {
            break;
        };
        let open = search + relative_open;
        let Some(relative_close) = content[open + 1..].find('>') else {
            break;
        };
        let close = open + 1 + relative_close;
        match parse_timestamp(&content[open + 1..close]) {
            Some(ms) if ms >= 0 => {
                text.push_str(&content[cursor..open]);
                cursor = close + 1;
                search = close + 1;
            }
            _ => search = open + 1,
        }
    }
    text.push_str(&content[cursor..]);
    text
}

/// Extract `(timestamp_ms, text)` translation entries from a translation
/// payload. Accepts plain / enhanced LRC, LRC-style YRC and JSON YRC lines;
/// untimed text cannot be aligned and is ignored.
fn parse_translation_entries(content: &str) -> Vec<(i64, String)> {
    let normalized = normalize_lyrics_text(content);
    let mut entries: Vec<(i64, String)> = Vec::new();
    for raw in normalized.split('\n') {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('{') {
            if let Some(parsed) = parse_json_yrc_line(line) {
                let text = parsed.text.trim();
                if !text.is_empty() {
                    entries.push((parsed.time_ms, text.to_string()));
                }
            }
            continue;
        }
        if let Some(parsed) = parse_lrc_style_yrc_line(line) {
            let text = parsed.text.trim();
            if !text.is_empty() {
                entries.push((parsed.time_ms, text.to_string()));
            }
            continue;
        }
        let mut rest = line;
        let mut times: Vec<i64> = Vec::new();
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                break;
            };
            let inner = &rest[1..close];
            if let Some(ts) = parse_timestamp(inner) {
                times.push(ts);
                rest = rest[close + 1..].trim_start();
                continue;
            }
            if parse_offset_tag(inner).is_some() || is_metadata_tag(inner) {
                rest = rest[close + 1..].trim_start();
                continue;
            }
            break;
        }
        if times.is_empty() {
            // Untimed / metadata / unrecognised text cannot be aligned.
            continue;
        }
        let plain = enhanced_lrc_plain_text(rest.trim());
        let text = plain.trim();
        if text.is_empty() {
            continue;
        }
        for ts in times {
            entries.push((ts, text.to_string()));
        }
    }
    entries.sort_by_key(|(time, _)| *time);
    entries
}

/// Align translation entries to main lines by nearest timestamp within
/// [`TRANSLATION_ALIGN_TOLERANCE_MS`] (±120 ms; ties prefer the earlier
/// entry). Empty translations are skipped. Returns how many lines received a
/// non-empty translation.
fn align_translation(lines: &mut [LyricLine], content: &str) -> usize {
    let entries = parse_translation_entries(content);
    if entries.is_empty() {
        return 0;
    }
    let mut applied = 0usize;
    for line in lines.iter_mut() {
        let target = line.time_ms;
        let index = entries.partition_point(|(time, _)| *time <= target);
        let mut best: Option<(i64, usize)> = None;
        if index > 0 {
            let distance = (entries[index - 1].0 - target).abs();
            best = Some((distance, index - 1));
        }
        if index < entries.len() {
            let distance = (entries[index].0 - target).abs();
            if best.map_or(true, |(best_distance, _)| distance < best_distance) {
                best = Some((distance, index));
            }
        }
        if let Some((distance, entry_index)) = best {
            if distance <= TRANSLATION_ALIGN_TOLERANCE_MS {
                let text = entries[entry_index].1.trim();
                if !text.is_empty() {
                    line.translation = Some(text.to_string());
                    applied += 1;
                }
            }
        }
    }
    applied
}

/// Merge the four lyric payloads returned by NetEase `lyric_new`.
///
/// Rules (docs/ymp-v0.0.3.md §4.9.1):
/// - `yrc` wins when it yields valid YRC lines (either encoding); line text
///   comes from `yrc`. Translation prefers `ytlrc`; `tlyric` is used only when
///   `ytlrc` produced no usable (aligned, non-empty) translations.
/// - Without usable `yrc`, `lrc` is used (enhanced LRC word tags and JSON timed
///   lines are supported); translation comes from `tlyric`.
/// - Translations are attached to the nearest main line within ±120 ms and
///   share the main line's time; empty translations are not filled.
/// - Untimed text degrades to `plain`; no content at all returns an empty
/// `Lyrics` with `LyricsSource::None`.
/// - `user_offset_ms` is always 0 here; apply `[lyrics] offset_ms` afterwards
///   with [`Lyrics::with_user_offset`] (or by setting the field). `[offset:]`
///   tags found in the payload become `file_offset_ms`.
pub fn parse_online_lyrics(
    lrc: Option<&str>,
    yrc: Option<&str>,
    tlyric: Option<&str>,
    ytlrc: Option<&str>,
) -> Lyrics {
    let lrc = lrc.filter(|text| !text.trim().is_empty());
    let yrc = yrc.filter(|text| !text.trim().is_empty());
    let tlyric = tlyric.filter(|text| !text.trim().is_empty());
    let ytlrc = ytlrc.filter(|text| !text.trim().is_empty());

    // 1. YRC takes priority when it yields usable timed lines.
    if let Some(yrc_text) = yrc {
        if let Some(mut lines) = parse_yrc(yrc_text) {
            // Translation: ytlrc first; fall back to tlyric only when ytlrc
            // produced no usable (aligned, non-empty) translations.
            let mut applied = 0usize;
            if let Some(ytlrc_text) = ytlrc {
                applied = align_translation(&mut lines, ytlrc_text);
            }
            if applied == 0 {
                if let Some(tlyric_text) = tlyric {
                    align_translation(&mut lines, tlyric_text);
                }
            }
            // [offset:] comes from yrc when present; otherwise inherit lrc's.
            let file_offset_ms = find_offset_tag(yrc_text)
                .or_else(|| lrc.and_then(find_offset_tag))
                .unwrap_or(0);
            return Lyrics {
                lines,
                plain: Vec::new(),
                file_offset_ms,
                user_offset_ms: 0,
                source: LyricsSource::Online,
            };
        }
    }

    // 2. No usable yrc: use lrc (enhanced LRC / JSON timed lines supported),
    //    translation comes from tlyric.
    let mut timed_lines: Vec<LyricLine> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut file_offset_ms = 0i32;

    if let Some(lrc_text) = lrc {
        let parsed = parse_lrc(lrc_text, 0);
        file_offset_ms = parsed.file_offset_ms;
        if !parsed.lines.is_empty() {
            timed_lines = parsed.lines;
            plain = parsed.plain;
        } else if let Some(lines) = parse_yrc(lrc_text) {
            // Some payloads carry JSON-format timed lines in the lrc field.
            timed_lines = lines;
        } else {
            plain = parsed.plain;
        }
    }

    if timed_lines.is_empty() && plain.is_empty() {
        return Lyrics::empty(0);
    }
    if !timed_lines.is_empty() {
        if let Some(tlyric_text) = tlyric {
            align_translation(&mut timed_lines, tlyric_text);
        }
    }
    Lyrics {
        lines: timed_lines,
        plain,
        file_offset_ms,
        user_offset_ms: 0,
        source: LyricsSource::Online,
    }
}

/// Find a same-folder same-stem sidecar lyrics file (.lrc, .LRC).
pub fn find_sidecar_lrc(audio_path: &Path) -> Option<PathBuf> {
    let lower = audio_path.with_extension("lrc");
    if lower.is_file() {
        return Some(lower);
    }
    let upper = audio_path.with_extension("LRC");
    if upper.is_file() {
        return Some(upper);
    }
    None
}

/// Read embedded lyrics through lofty (never fails; unsupported/bad files
/// simply return None). Cover art is not loaded.
pub fn read_embedded_lyrics(audio_path: &Path) -> Option<String> {
    let options = ParseOptions::new().read_cover_art(false);
    let tagged = Probe::open(audio_path).ok()?.options(options).read().ok()?;
    for tag in tagged.tags() {
        if let Some(text) = tag.get_string(&ItemKey::Lyrics) {
            let cleaned = text.trim_matches('\0').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn load_from_sidecar_file(path: &Path, user_offset_ms: i32) -> Option<Lyrics> {
    let bytes = fs::read(path).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let mut lyrics = parse_lrc(&content, user_offset_ms);
    lyrics.source = LyricsSource::Sidecar(path.to_path_buf());
    if lyrics.is_empty() {
        None
    } else {
        Some(lyrics)
    }
}

/// Load lyrics for an audio file according to [lyrics] configuration:
/// disabled -> empty; sidecar (when enabled) first, then embedded; empty when
/// neither exists.
pub fn load_lyrics(audio_path: &Path, config: &LyricsConfig) -> Lyrics {
    let user_offset = config.offset_ms;
    if !config.enabled {
        return Lyrics::empty(user_offset);
    }
    if config.search_sidecar {
        if let Some(sidecar) = find_sidecar_lrc(audio_path) {
            if let Some(lyrics) = load_from_sidecar_file(&sidecar, user_offset) {
                return lyrics;
            }
        }
    }
    if let Some(text) = read_embedded_lyrics(audio_path) {
        let mut lyrics = parse_lrc(&text, user_offset);
        lyrics.source = LyricsSource::Embedded;
        if !lyrics.is_empty() {
            return lyrics;
        }
    }
    Lyrics::empty(user_offset)
}

/// Load lyrics for a library track: prefers the scanned sidecar reference
/// (when it still exists), then falls back to the standard lookup.
pub fn load_lyrics_for_track(track: &Track, config: &LyricsConfig) -> Lyrics {
    let user_offset = config.offset_ms;
    if !config.enabled {
        return Lyrics::empty(user_offset);
    }
    if config.search_sidecar {
        if let Some(reference) = track.lyrics_ref.as_deref() {
            if reference.is_file() {
                if let Some(lyrics) = load_from_sidecar_file(reference, user_offset) {
                    return lyrics;
                }
            }
        }
    }
    load_lyrics(&track.path, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_support::*;

    fn texts(lyrics: &Lyrics) -> Vec<&str> {
        lyrics.lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn parses_multi_timestamps_fraction_variants_and_metadata() {
        let content = "[ti:Title]\n[ar:Artist]\n[al:Album]\n[00:01.00]line one\n[00:02.5][00:05.250]chorus\n[00:10]ten seconds\n[00:12.1234]extra digits\n";
        let lyrics = parse_lrc(content, 0);
        assert!(lyrics.plain.is_empty());
        assert_eq!(
            lyrics.lines,
            vec![
                LyricLine {
                    time_ms: 1_000,
                    text: "line one".into(),
                    end_ms: Some(2_500),
                    ..Default::default()
                },
                LyricLine {
                    time_ms: 2_500,
                    text: "chorus".into(),
                    end_ms: Some(5_250),
                    ..Default::default()
                },
                LyricLine {
                    time_ms: 5_250,
                    text: "chorus".into(),
                    end_ms: Some(10_000),
                    ..Default::default()
                },
                LyricLine {
                    time_ms: 10_000,
                    text: "ten seconds".into(),
                    end_ms: Some(12_123),
                    ..Default::default()
                },
                LyricLine {
                    time_ms: 12_123,
                    text: "extra digits".into(),
                    ..Default::default()
                },
            ]
        );
        assert_eq!(lyrics.file_offset_ms, 0);
        assert_eq!(lyrics.user_offset_ms, 0);
        assert!(lyrics.is_timed());
        assert!(!lyrics.is_empty());
    }

    #[test]
    fn handles_crlf_bom_and_offset_combined_with_user_offset() {
        let content = "\u{feff}[offset:+500]\r\n[00:10.00]ten\r\n[00:20.00]twenty\r\n";
        let lyrics = parse_lrc(content, -200);
        assert_eq!(lyrics.file_offset_ms, 500);
        assert_eq!(lyrics.user_offset_ms, -200);
        assert_eq!(lyrics.effective_offset_ms(), 300);
        assert_eq!(texts(&lyrics), vec!["ten", "twenty"]);
        // Effective time = timestamp - 300ms: 10s line becomes active at 9.7s.
        assert_eq!(lyrics.current_index(9_699), None);
        assert_eq!(lyrics.current_index(9_700), Some(0));
        assert_eq!(lyrics.current_line(9_700).unwrap().text, "ten");
        assert_eq!(lyrics.current_index(19_700), Some(1));

        // Negative file offset delays lyrics.
        let delayed = parse_lrc("[offset:-1000]\n[00:10.00]ten", 0);
        assert_eq!(delayed.effective_offset_ms(), -1_000);
        assert_eq!(delayed.current_index(10_999), None);
        assert_eq!(delayed.current_index(11_000), Some(0));

        // File + user offsets add up.
        let combined = parse_lrc("[offset:300]\n[00:05.00]five", 200);
        assert_eq!(combined.effective_offset_ms(), 500);
        assert_eq!(combined.current_index(4_500), Some(0));
    }

    #[test]
    fn current_index_tracks_seek_pause_and_duplicate_timestamps() {
        let lyrics = parse_lrc("[00:01.00]one\n[00:03.00]two\n[00:05.00]three", 0);
        assert_eq!(lyrics.current_index(0), None);
        assert_eq!(lyrics.current_index(999), None);
        assert_eq!(lyrics.current_index(1_000), Some(0));
        assert_eq!(lyrics.current_index(2_999), Some(0));
        // Seek forward / backward.
        assert_eq!(lyrics.current_index(3_000), Some(1));
        assert_eq!(lyrics.current_index(5_200), Some(2));
        assert_eq!(lyrics.current_index(600_000), Some(2));
        assert_eq!(lyrics.current_index(1_500), Some(0));
        assert!(lyrics.current_line(0).is_none());

        // Duplicate timestamps: the last line at that time is current.
        let dup = parse_lrc("[00:02.00]original\n[00:02.00]translation", 0);
        assert_eq!(dup.current_index(2_000), Some(1));
        assert_eq!(dup.current_line(2_000).unwrap().text, "translation");
    }

    #[test]
    fn view_scrolls_to_keep_current_visible_and_has_empty_state() {
        let mut content = String::new();
        for i in 1..=20 {
            content.push_str(&format!("[00:{:02}.00]line {}\n", i, i));
        }
        let lyrics = parse_lrc(&content, 0);
        assert_eq!(lyrics.lines.len(), 20);

        let view = lyrics.view(10_500, 5);
        assert!(!view.empty);
        assert!(!view.plain);
        assert_eq!(view.current, Some(9));
        assert_eq!(view.total_lines, 20);
        // current 9 centered in height 5 -> scroll 7, rows 7..12
        assert_eq!(view.scroll, 7);
        assert_eq!(view.lines.len(), 5);
        assert_eq!(
            view.lines.iter().map(|l| l.index).collect::<Vec<_>>(),
            vec![7, 8, 9, 10, 11]
        );
        assert_eq!(view.lines.iter().filter(|l| l.current).count(), 1);
        assert!(view.lines[2].current);
        assert_eq!(view.lines[2].text, "line 10");
        assert_eq!(view.lines[2].time_ms, Some(10_000));

        // Near the end the window is clamped.
        let tail = lyrics.view(20_000, 5);
        assert_eq!(tail.current, Some(19));
        assert_eq!(tail.scroll, 15);
        assert_eq!(tail.lines.last().unwrap().index, 19);

        // Before the first line: no current, window from top.
        let before = lyrics.view(0, 4);
        assert_eq!(before.current, None);
        assert_eq!(before.scroll, 0);
        assert_eq!(before.lines.len(), 4);
        assert!(before.lines.iter().all(|l| !l.current));

        // Height 0 does not panic and exposes no visible rows.
        let zero = lyrics.view(10_500, 0);
        assert!(zero.lines.is_empty());
        assert_eq!(zero.current, Some(9));
        assert_eq!(zero.total_lines, 20);
        assert!(!zero.empty);

        // Empty lyrics -> empty state.
        let empty = Lyrics::empty(0);
        let empty_view = empty.view(1_000, 10);
        assert!(empty_view.empty);
        assert!(empty_view.lines.is_empty());
        assert_eq!(empty_view.current, None);
        assert_eq!(empty_view.total_lines, 0);
        assert!(!empty_view.plain);
    }

    #[test]
    fn plain_text_without_timestamps_is_shown_unsynced() {
        let lyrics = parse_lrc("first line\nsecond line\n[Chorus]\nthird line\n", 0);
        assert!(lyrics.lines.is_empty());
        assert_eq!(
            lyrics.plain,
            vec!["first line", "second line", "[Chorus]", "third line"]
        );
        assert!(!lyrics.is_empty());
        assert!(!lyrics.is_timed());
        assert_eq!(lyrics.current_index(5_000), None);

        let view = lyrics.view(5_000, 3);
        assert!(!view.empty);
        assert!(view.plain);
        assert_eq!(view.current, None);
        assert_eq!(view.scroll, 0);
        assert_eq!(view.total_lines, 4);
        assert_eq!(view.lines.len(), 3);
        assert_eq!(view.lines[0].text, "first line");
        assert_eq!(view.lines[0].time_ms, None);
        assert!(view.lines.iter().all(|l| !l.current));
    }

    #[test]
    fn bracket_text_and_empty_timed_lines_are_handled() {
        // "[Chorus]" is lyrics text, not a metadata tag; timestamp-only lines
        // are treated as gaps and skipped.
        let lyrics = parse_lrc("[00:01.00]\n[00:02.00][Chorus] sing\n[00:03.00]  ", 0);
        assert_eq!(texts(&lyrics), vec!["[Chorus] sing"]);
        assert_eq!(lyrics.lines[0].time_ms, 2_000);

        // Malformed timestamps stay as plain text; unknown [word:...] tags are
        // metadata and ignored.
        let weird = parse_lrc(
            "[aa:bb] tag ignored\n[0a:bb] nope\n[00:xx.00] nope2\n[00:05.00] ok",
            0,
        );
        assert_eq!(texts(&weird), vec!["ok"]);
        assert_eq!(weird.plain, vec!["[0a:bb] nope", "[00:xx.00] nope2"]);
    }

    #[test]
    fn non_utf8_sidecar_is_decoded_lossily() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("song.flac");
        fs::write(&audio, b"not really audio").unwrap();
        let mut bytes = b"[00:01.00]hello ".to_vec();
        bytes.extend_from_slice(&[0xff, 0xfe]);
        bytes.extend_from_slice(b" world\r\n[00:02.00]");
        bytes.extend_from_slice(&[0xe4, 0xb8, 0xad, 0xe6, 0x96, 0x87]); // UTF-8 CJK
        bytes.extend_from_slice(&[0x81, 0x82]); // invalid trailing bytes
        bytes.extend_from_slice(b"\r\n");
        fs::write(dir.path().join("song.lrc"), &bytes).unwrap();

        let lyrics = load_lyrics(&audio, &LyricsConfig::default());
        assert_eq!(
            lyrics.source,
            LyricsSource::Sidecar(dir.path().join("song.lrc"))
        );
        assert_eq!(lyrics.lines.len(), 2);
        assert!(lyrics.lines[0].text.starts_with("hello "));
        assert!(lyrics.lines[0].text.contains("world"));
        assert!(lyrics.lines[0].text.contains('\u{FFFD}'));
        assert!(lyrics.lines[1].text.contains('\u{FFFD}'));
        assert_eq!(lyrics.current_index(1_000), Some(0));
        assert_eq!(lyrics.current_index(2_000), Some(1));
    }

    #[test]
    fn sidecar_lookup_prefers_sidecar_and_honours_config() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("track.flac");
        write_flac(
            &audio,
            &[("TITLE", "Track"), ("LYRICS", "[00:01.00]embedded line")],
            None,
            1000,
        );
        // No sidecar yet -> embedded is used.
        let embedded = load_lyrics(&audio, &LyricsConfig::default());
        assert_eq!(embedded.source, LyricsSource::Embedded);
        assert_eq!(texts(&embedded), vec!["embedded line"]);

        // Sidecar appears -> sidecar wins.
        let lrc = dir.path().join("track.lrc");
        fs::write(&lrc, "[00:02.00]sidecar line\n").unwrap();
        assert_eq!(find_sidecar_lrc(&audio), Some(lrc.clone()));
        let sidecar = load_lyrics(
            &audio,
            &LyricsConfig {
                enabled: true,
                search_sidecar: true,
                offset_ms: 250,
                ..LyricsConfig::default()
            },
        );
        assert_eq!(sidecar.source, LyricsSource::Sidecar(lrc.clone()));
        assert_eq!(texts(&sidecar), vec!["sidecar line"]);
        assert_eq!(sidecar.user_offset_ms, 250);
        assert_eq!(sidecar.current_index(1_750), Some(0));

        // search_sidecar = false -> embedded only.
        let no_sidecar = load_lyrics(
            &audio,
            &LyricsConfig {
                enabled: true,
                search_sidecar: false,
                offset_ms: 0,
                ..LyricsConfig::default()
            },
        );
        assert_eq!(no_sidecar.source, LyricsSource::Embedded);

        // enabled = false -> empty state regardless of sources.
        let disabled = load_lyrics(
            &audio,
            &LyricsConfig {
                enabled: false,
                search_sidecar: true,
                offset_ms: 100,
                ..LyricsConfig::default()
            },
        );
        assert!(disabled.is_empty());
        assert_eq!(disabled.source, LyricsSource::None);
        assert_eq!(disabled.user_offset_ms, 100);

        // No sidecar, no embedded -> empty state.
        let plain_audio = dir.path().join("plain.flac");
        write_flac(&plain_audio, &[("TITLE", "Plain")], None, 1000);
        let none = load_lyrics(&plain_audio, &LyricsConfig::default());
        assert!(none.is_empty());
        assert_eq!(none.source, LyricsSource::None);
    }

    #[test]
    fn uppercase_lrc_extension_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("Song.flac");
        write_flac(&audio, &[("TITLE", "Song")], None, 1000);
        let upper = dir.path().join("Song.LRC");
        fs::write(&upper, "[00:01.00]upper\n").unwrap();
        // On case-insensitive filesystems (default macOS APFS) the lowercase
        // spelling resolves to the same file; both spellings are acceptable.
        let found = find_sidecar_lrc(&audio).expect("sidecar .LRC should be found");
        assert!(found.is_file());
        assert!(found
            .file_name()
            .unwrap()
            .to_string_lossy()
            .eq_ignore_ascii_case("Song.LRC"));
        let lyrics = load_lyrics(&audio, &LyricsConfig::default());
        assert_eq!(lyrics.source, LyricsSource::Sidecar(found));
        assert_eq!(texts(&lyrics), vec!["upper"]);
    }

    #[test]
    fn embedded_vorbis_lyrics_are_read_from_flac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("embedded.flac");
        write_flac(
            &path,
            &[
                ("TITLE", "Embedded"),
                ("LYRICS", "[00:01.00]embedded one\n[00:03.00]embedded two"),
            ],
            None,
            1000,
        );
        let raw = read_embedded_lyrics(&path).expect("embedded lyrics");
        assert!(raw.contains("embedded one"));
        let lyrics = load_lyrics(&path, &LyricsConfig::default());
        assert_eq!(lyrics.source, LyricsSource::Embedded);
        assert_eq!(texts(&lyrics), vec!["embedded one", "embedded two"]);
        assert_eq!(lyrics.current_index(3_000), Some(1));
    }

    #[test]
    fn embedded_id3_uslt_lyrics_are_read_from_wav() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uslt.wav");
        let id3 = id3v2_3(&[(
            "USLT",
            id3_uslt_payload("[00:02.00]id3 lyric line\n[00:04.00]second line"),
        )]);
        fs::write(&path, &wav_with_id3_bytes(1000, &id3)).unwrap();
        assert_eq!(
            read_embedded_lyrics(&path).as_deref(),
            Some("[00:02.00]id3 lyric line\n[00:04.00]second line")
        );
        let lyrics = load_lyrics(&path, &LyricsConfig::default());
        assert_eq!(lyrics.source, LyricsSource::Embedded);
        assert_eq!(texts(&lyrics), vec!["id3 lyric line", "second line"]);
        assert_eq!(lyrics.current_index(2_000), Some(0));
        assert_eq!(lyrics.current_index(4_000), Some(1));
    }

    #[test]
    fn load_for_track_prefers_scanned_reference_and_tolerates_failures() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("track.flac");
        write_flac(&audio, &[("TITLE", "Track")], None, 1000);
        let custom = dir.path().join("custom.lrc");
        fs::write(&custom, "[00:01.00]from ref\n").unwrap();

        let mut track = Track::new(audio.clone());
        track.lyrics_ref = Some(custom.clone());
        let lyrics = load_lyrics_for_track(&track, &LyricsConfig::default());
        assert_eq!(lyrics.source, LyricsSource::Sidecar(custom.clone()));
        assert_eq!(texts(&lyrics), vec!["from ref"]);

        // Stale reference -> falls back to standard lookup (empty here).
        fs::remove_file(&custom).unwrap();
        let stale = load_lyrics_for_track(&track, &LyricsConfig::default());
        assert!(stale.is_empty());

        // Corrupt/non-audio file: embedded lookup fails gracefully.
        let bad = dir.path().join("bad.flac");
        fs::write(&bad, b"garbage").unwrap();
        assert_eq!(read_embedded_lyrics(&bad), None);
        let empty = load_lyrics(&bad, &LyricsConfig::default());
        assert!(empty.is_empty());
    }

    fn word(text: &str, start_ms: u64, end_ms: u64) -> LyricWord {
        LyricWord {
            text: text.to_string(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn online_yrc_lrc_style_parses_words_and_keeps_parentheses() {
        let yrc = "[ti:ignored]\n[offset:0]\n[1000,2000](1000,500,0)Hello (1500,500,0)world (2026)\n[3500,1000](3500,300,0)Next (2026) (1,2) (1,2,3,4) (3900,100,0)end\n";
        let lyrics = parse_online_lyrics(None, Some(yrc), None, None);
        assert_eq!(lyrics.source, LyricsSource::Online);
        assert_eq!(lyrics.user_offset_ms, 0);
        assert_eq!(lyrics.file_offset_ms, 0);
        assert_eq!(
            texts(&lyrics),
            vec!["Hello world (2026)", "Next (2026) (1,2) (1,2,3,4) end"]
        );
        assert_eq!(lyrics.lines[0].time_ms, 1_000);
        // [start,duration] gives the line end and wins over the last word end.
        assert_eq!(lyrics.lines[0].end_ms, Some(3_000));
        assert_eq!(
            lyrics.lines[0].words,
            vec![
                word("Hello ", 1_000, 1_500),
                word("world (2026)", 1_500, 2_000),
            ]
        );
        assert_eq!(lyrics.lines[1].time_ms, 3_500);
        assert_eq!(lyrics.lines[1].end_ms, Some(4_500));
        assert_eq!(
            lyrics.lines[1].words,
            vec![
                word("Next (2026) (1,2) (1,2,3,4) ", 3_500, 3_800),
                word("end", 3_900, 4_000),
            ]
        );
    }

    #[test]
    fn online_yrc_json_parses_relative_offsets_and_does_not_invent_timings() {
        // tr[0] is an offset relative to the line's t (1000 + 0, 1000 + 500);
        // tr[1] is the word duration (500). Word b has no tr: zero-length at
        // the cursor, never a fabricated fixed duration.
        let yrc = r#"{"t":1000,"c":[{"tx":"Hello ","tr":[0,500]},{"tx":"world","tr":[500,500]}]}
{"t":2500,"c":[{"tx":"a","tr":[0,200]},{"tx":"b"},{"tx":"c","tr":[300,100]}]}
{"t":4000,"c":[{"tx":"no timing yet"}]}
{"t":6000,"c":[{"tx":"tail","tr":[0,400]}]}"#;
        let lyrics = parse_online_lyrics(Some("[00:09.00]ignored lrc"), Some(yrc), None, None);
        assert_eq!(
            texts(&lyrics),
            vec!["Hello world", "abc", "no timing yet", "tail"]
        );
        assert_eq!(lyrics.lines[0].time_ms, 1_000);
        assert_eq!(lyrics.lines[0].end_ms, Some(2_000));
        assert_eq!(
            lyrics.lines[0].words,
            vec![word("Hello ", 1_000, 1_500), word("world", 1_500, 2_000)]
        );
        assert_eq!(lyrics.lines[1].time_ms, 2_500);
        assert_eq!(
            lyrics.lines[1].words,
            vec![
                word("a", 2_500, 2_700),
                word("b", 2_700, 2_700),
                word("c", 2_800, 2_900),
            ]
        );
        assert_eq!(lyrics.lines[1].end_ms, Some(2_900));
        assert!(lyrics.lines[1].translation.is_none());
        // A JSON line with no timed word keeps its text but drops words and
        // derives its end from the next line.
        assert_eq!(lyrics.lines[2].time_ms, 4_000);
        assert!(lyrics.lines[2].words.is_empty());
        assert_eq!(lyrics.lines[2].end_ms, Some(6_000));
        assert_eq!(lyrics.lines[3].end_ms, Some(6_400));
        assert_eq!(lyrics.lines[3].words, vec![word("tail", 6_000, 6_400)]);
    }

    #[test]
    fn online_yrc_lrc_style_requires_zero_third_tag_field() {
        let yrc = "[1000,600](1000,100,0)A (1,2,3) (1200,100,0)B (1,2,4) (1300,100,1)end";
        let lines = parse_yrc(yrc).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "A (1,2,3) B (1,2,4) (1300,100,1)end");
        // Only `(u,u,0)` tags split words; `(1,2,3)`, `(1,2,4)` and the
        // non-zero third field `(1300,100,1)` remain lyric text.
        assert_eq!(
            lines[0].words,
            vec![
                word("A (1,2,3) ", 1_000, 1_100),
                word("B (1,2,4) (1300,100,1)end", 1_200, 1_300),
            ]
        );
        assert_eq!(lines[0].end_ms, Some(1_600));
    }

    #[test]
    fn online_yrc_json_tolerates_loose_scalars_and_skips_only_bad_lines() {
        let yrc = r#"{"t":1000.0,"c":[{"tx":"float ","tr":["0","500"]}]}
{"t":1500,"c":"oops"}
{"t":2000,"c":[{"tx":"null ","tr":null},{"tx":"obj ","tr":{}},{"tx":"short ","tr":[10]},{"tx":"bad ","tr":["-1",200]},{"tx":"ok","tr":["100","200"]}]}
{"t":3000.4,"c":[{"tx":"rounded","tr":[0.4,100.6]}]}
not json at all
{"t":"oops","c":[{"tx":"dropped"}]}
{"t":5000,"c":[{"tx":"after","tr":[0,100]}]}"#;
        let lines = parse_yrc(yrc).unwrap();
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["float ", "null obj short bad ok", "rounded", "after"]
        );
        // 1000.0 -> 1000; string tr values ["0","500"] -> 0..500.
        assert_eq!(lines[0].time_ms, 1_000);
        assert_eq!(lines[0].end_ms, Some(1_500));
        assert_eq!(lines[0].words, vec![word("float ", 1_000, 1_500)]);

        // Loose `tr` variants keep their text at zero length without inventing
        // duration; only the timed word (`tr: ["100","200"]`) sets the end.
        assert_eq!(lines[1].time_ms, 2_000);
        assert_eq!(
            lines[1].words,
            vec![
                word("null ", 2_000, 2_000),
                word("obj ", 2_000, 2_000),
                word("short ", 2_000, 2_000),
                word("bad ", 2_000, 2_000),
                word("ok", 2_100, 2_300),
            ]
        );
        assert_eq!(lines[1].end_ms, Some(2_300));

        // Float t and tr: 3000.4 rounds to 3000; 0.4 -> 0, 100.6 -> 101.
        assert_eq!(lines[2].time_ms, 3_000);
        assert_eq!(lines[2].end_ms, Some(3_101));
        assert_eq!(lines[2].words, vec![word("rounded", 3_000, 3_101)]);

        // The malformed / invalid-t lines were skipped; the following line is
        // still parsed and sorted normally.
        assert_eq!(lines[3].time_ms, 5_000);
        assert_eq!(lines[3].end_ms, Some(5_100));
        assert_eq!(lines[3].words, vec![word("after", 5_000, 5_100)]);
    }

    #[test]
    fn online_translation_prefers_ytlrc_then_falls_back_to_tlyric() {
        let yrc = "[1000,500](1000,500,0)one\n[3000,500](3000,500,0)two\n";
        let tlyric = "[00:01.00]tlyric-one\n[00:03.00]tlyric-two\n";
        let ytlrc = r#"{"t":1000,"c":[{"tx":"逐字一"}]}
[3000,500](3000,500,0)逐字二"#;
        let preferred =
            parse_online_lyrics(Some("[00:09.00]lrc"), Some(yrc), Some(tlyric), Some(ytlrc));
        assert_eq!(texts(&preferred), vec!["one", "two"]);
        assert_eq!(preferred.lines[0].translation.as_deref(), Some("逐字一"));
        assert_eq!(preferred.lines[1].translation.as_deref(), Some("逐字二"));

        // Blank ytlrc is not usable -> tlyric is used.
        let blank_ytlrc =
            parse_online_lyrics(Some("[00:09.00]lrc"), Some(yrc), Some(tlyric), Some("  \n"));
        assert_eq!(
            blank_ytlrc.lines[0].translation.as_deref(),
            Some("tlyric-one")
        );
        assert_eq!(
            blank_ytlrc.lines[1].translation.as_deref(),
            Some("tlyric-two")
        );

        // ytlrc that aligns to no main line counts as unusable -> tlyric.
        let stale_ytlrc = parse_online_lyrics(
            Some("[00:09.00]lrc"),
            Some(yrc),
            Some(tlyric),
            Some("[00:09.00]太远"),
        );
        assert_eq!(
            stale_ytlrc.lines[0].translation.as_deref(),
            Some("tlyric-one")
        );
        assert_eq!(
            stale_ytlrc.lines[1].translation.as_deref(),
            Some("tlyric-two")
        );
    }

    #[test]
    fn online_tlyric_aligns_nearest_within_120ms_and_skips_empty() {
        let lrc = "[00:01.00]one\n[00:03.00]two\n[00:05.00]three\n[00:07.00]four\n[00:09.00]five\n[00:11.00]six";
        let tlyric = "[00:01.12]一\n[00:03.121]二\n[00:04.90]三近\n[00:05.08]三更近\n[00:07.00]   \n[00:09.00]\n[00:11.12]六";
        let lyrics = parse_online_lyrics(Some(lrc), None, Some(tlyric), None);
        assert_eq!(lyrics.lines.len(), 6);
        assert_eq!(lyrics.lines[0].translation.as_deref(), Some("一")); // +120ms boundary
        assert_eq!(lyrics.lines[1].translation, None); // +121ms exceeds tolerance
        assert_eq!(lyrics.lines[2].translation.as_deref(), Some("三更近")); // nearest wins (80ms vs 100ms)
        assert_eq!(lyrics.lines[3].translation, None); // whitespace translation not filled
        assert_eq!(lyrics.lines[4].translation, None); // empty translation not filled
        assert_eq!(lyrics.lines[5].translation.as_deref(), Some("六")); // +120ms boundary
                                                                        // Translation shares the main line's own timestamp; no extra lines.
        assert_eq!(
            lyrics.lines.iter().map(|l| l.time_ms).collect::<Vec<_>>(),
            vec![1_000, 3_000, 5_000, 7_000, 9_000, 11_000]
        );
        assert_eq!(lyrics.source, LyricsSource::Online);
    }

    #[test]
    fn online_translation_accepts_json_and_enhanced_lrc_entries() {
        let lrc = "[00:01.00]one\n[00:02.00]two";
        let tlyric = r#"{"t":1000,"c":[{"tx":"一","tr":[0,500]}]}
[00:02.00]<00:02.00>二<00:02.50>"#;
        let lyrics = parse_online_lyrics(Some(lrc), None, Some(tlyric), None);
        assert_eq!(lyrics.lines[0].translation.as_deref(), Some("一"));
        assert_eq!(lyrics.lines[1].translation.as_deref(), Some("二"));

        // Without yrc, ytlrc is not consulted; translation comes from tlyric.
        let no_ytlrc = parse_online_lyrics(Some(lrc), None, None, Some("[00:01.00]不应使用"));
        assert_eq!(no_ytlrc.lines[0].translation, None);
        assert_eq!(no_ytlrc.lines[1].translation, None);
    }

    #[test]
    fn ordinary_parentheses_survive_lrc_and_enhanced_lrc() {
        let lyrics = parse_online_lyrics(
            Some("[00:01.00]Hello (2026)\n[00:03.00](intro) 你好 (2026)"),
            None,
            None,
            None,
        );
        assert_eq!(texts(&lyrics), vec!["Hello (2026)", "(intro) 你好 (2026)"]);
        assert!(lyrics.lines[0].words.is_empty());
        assert!(lyrics.lines[1].words.is_empty());
        assert_eq!(lyrics.lines[0].end_ms, Some(3_000));
        assert_eq!(lyrics.lines[1].end_ms, None);

        // Angle brackets that are not valid timestamps stay in the text.
        let enhanced = parse_lrc("[00:01.00]<00:01.00>I (2026) <3 you", 0);
        assert_eq!(texts(&enhanced), vec!["I (2026) <3 you"]);
        assert_eq!(
            enhanced.lines[0].words,
            vec![word("I (2026) <3 you", 1_000, 1_000)]
        );
        assert_eq!(enhanced.lines[0].end_ms, None);
    }

    #[test]
    fn missing_word_times_are_never_given_a_fixed_duration() {
        // Leading text before the first LRC-style YRC tag has no word timing:
        // kept as a zero-length word, not dropped and not given a fake length.
        let leading = parse_yrc("[1000,2000]lead (1100,100,0)x").unwrap();
        assert_eq!(leading.len(), 1);
        assert_eq!(leading[0].text, "lead x");
        assert_eq!(
            leading[0].words,
            vec![word("lead ", 1_000, 1_000), word("x", 1_100, 1_200)]
        );
        assert_eq!(leading[0].end_ms, Some(3_000));

        // Enhanced LRC: an open final word only gets an end from the next
        // line; on the last line it stays zero-length with end_ms = None.
        let open_last = parse_lrc("[00:01.00]<00:01.00>word", 0);
        assert_eq!(open_last.lines[0].words, vec![word("word", 1_000, 1_000)]);
        assert_eq!(open_last.lines[0].end_ms, None);
        assert_eq!(open_last.line_end_ms(0), None);

        let bounded = parse_lrc(
            "[00:01.00]<00:01.00>Hello <00:01.50>world\n[00:04.00]next",
            0,
        );
        assert_eq!(bounded.lines[0].text, "Hello world");
        assert_eq!(
            bounded.lines[0].words,
            vec![word("Hello ", 1_000, 1_500), word("world", 1_500, 4_000)]
        );
        assert_eq!(bounded.lines[0].end_ms, Some(4_000));
        assert_eq!(bounded.lines[1].end_ms, None);

        // A JSON line with no timed words keeps text, clears words, and its
        // end comes from the following line only.
        let json = parse_yrc(
            r#"{"t":1000,"c":[{"tx":"plain"}]}
{"t":2500,"c":[{"tx":"b","tr":[0,100]}]}"#,
        )
        .unwrap();
        assert_eq!(json[0].text, "plain");
        assert!(json[0].words.is_empty());
        assert_eq!(json[0].end_ms, Some(2_500));
    }

    #[test]
    fn enhanced_lrc_parses_word_timestamps_and_trailing_end_tag() {
        let lyrics = parse_lrc(
            "[00:01.00]<00:01.00>Hello <00:01.50>world<00:02.00>\n[00:03.00]plain",
            0,
        );
        assert_eq!(lyrics.lines[0].time_ms, 1_000);
        assert_eq!(lyrics.lines[0].text, "Hello world");
        assert_eq!(
            lyrics.lines[0].words,
            vec![word("Hello ", 1_000, 1_500), word("world", 1_500, 2_000)]
        );
        assert_eq!(lyrics.lines[0].end_ms, Some(2_000));
        assert_eq!(lyrics.line_end_ms(0), Some(2_000));
        assert!(lyrics.lines[1].words.is_empty());
        assert_eq!(lyrics.lines[1].end_ms, None);

        // Enhanced LRC is the word source when no yrc is present.
        let online = parse_online_lyrics(
            Some("[00:01.00]<00:01.00>Hello <00:01.50>world<00:02.00>"),
            None,
            Some("[00:01.00]你好世界"),
            None,
        );
        assert_eq!(online.lines[0].words.len(), 2);
        assert_eq!(online.lines[0].translation.as_deref(), Some("你好世界"));
        assert_eq!(online.source, LyricsSource::Online);
    }

    #[test]
    fn online_offsets_follow_file_plus_user_semantics() {
        let yrc = "[offset:200]\n[1000,500](1000,100,0)x";
        let mut lyrics = parse_online_lyrics(None, Some(yrc), None, None);
        assert_eq!(lyrics.file_offset_ms, 200);
        assert_eq!(lyrics.user_offset_ms, 0);
        assert_eq!(lyrics.effective_offset_ms(), 200);
        assert_eq!(lyrics.current_index(799), None);
        assert_eq!(lyrics.current_index(800), Some(0));
        lyrics.user_offset_ms = -300;
        assert_eq!(lyrics.effective_offset_ms(), -100);
        assert_eq!(lyrics.current_index(1_099), None);
        assert_eq!(lyrics.current_index(1_100), Some(0));

        // yrc without its own offset inherits the lrc [offset:] value...
        let inherited = parse_online_lyrics(
            Some("[offset:300]\n[00:09.00]lrc"),
            Some("[1000,500](1000,100,0)x"),
            None,
            None,
        );
        assert_eq!(inherited.file_offset_ms, 300);
        // ...but an explicit yrc [offset:] (including 0) wins.
        let explicit = parse_online_lyrics(
            Some("[offset:300]\n[00:09.00]lrc"),
            Some("[offset:0]\n[1000,500](1000,100,0)x"),
            None,
            None,
        );
        assert_eq!(explicit.file_offset_ms, 0);

        // lrc path applies [offset:] and supports the configured user offset.
        let from_lrc = parse_online_lyrics(
            Some("[offset:500]\n[00:01.00]a\n[00:03.00]b"),
            None,
            None,
            None,
        )
        .with_user_offset(-200);
        assert_eq!(from_lrc.file_offset_ms, 500);
        assert_eq!(from_lrc.user_offset_ms, -200);
        assert_eq!(from_lrc.effective_offset_ms(), 300);
        assert_eq!(from_lrc.current_index(699), None);
        assert_eq!(from_lrc.current_index(700), Some(0));
    }

    #[test]
    fn online_plain_fallback_empty_input_and_sorting() {
        let plain = parse_online_lyrics(
            Some("first line\nsecond line"),
            None,
            Some("[00:01.00]ignored"),
            None,
        );
        assert!(plain.lines.is_empty());
        assert_eq!(plain.plain, vec!["first line", "second line"]);
        assert_eq!(plain.source, LyricsSource::Online);
        assert!(!plain.is_empty());
        assert!(!plain.is_timed());
        let view = plain.view(1_000, 4);
        assert!(view.plain);

        let empty = parse_online_lyrics(None, None, None, None);
        assert!(empty.is_empty());
        assert_eq!(empty.source, LyricsSource::None);
        assert_eq!(empty.user_offset_ms, 0);
        for lyrics in [
            parse_online_lyrics(Some("  \n\t"), Some(""), None, Some("")),
            parse_online_lyrics(None, Some("not yrc at all"), None, None),
        ] {
            assert!(lyrics.is_empty());
            assert_eq!(lyrics.source, LyricsSource::None);
            assert_eq!(lyrics.user_offset_ms, 0);
        }

        // Lines are sorted by timestamp (both encodings), and translations
        // are aligned after sorting.
        let yrc = r#"{"t":3000,"c":[{"tx":"third","tr":[0,100]}]}
{"t":1000,"c":[{"tx":"first","tr":[0,100]}]}
{"t":2000,"c":[{"tx":"second"}]}"#;
        let sorted = parse_online_lyrics(None, Some(yrc), Some("[00:02.00]第二"), None);
        assert_eq!(texts(&sorted), vec!["first", "second", "third"]);
        assert_eq!(sorted.lines[0].time_ms, 1_000);
        assert_eq!(sorted.lines[0].end_ms, Some(1_100));
        assert_eq!(sorted.lines[1].time_ms, 2_000);
        assert_eq!(sorted.lines[1].translation.as_deref(), Some("第二"));
        assert_eq!(sorted.lines[1].end_ms, Some(3_000));
        assert_eq!(sorted.lines[2].time_ms, 3_000);
        assert_eq!(sorted.lines[2].end_ms, Some(3_100));

        let yrc_style = "[3000,200](3000,100,0)later\n[1000,200](1000,100,0)earlier";
        let sorted_style = parse_online_lyrics(None, Some(yrc_style), None, None);
        assert_eq!(texts(&sorted_style), vec!["earlier", "later"]);
        assert_eq!(sorted_style.lines[0].end_ms, Some(1_200));
        assert_eq!(sorted_style.lines[1].end_ms, Some(3_200));
    }

    #[test]
    fn ui_helpers_apply_offsets_and_report_line_and_word_progress() {
        let yrc = r#"{"t":1000,"c":[{"tx":"ab","tr":[0,1000]},{"tx":"cd","tr":[1000,1000]}]}
{"t":4000,"c":[{"tx":"last","tr":[0,1000]}]}"#;
        let mut lyrics = parse_online_lyrics(None, Some(yrc), None, None);
        assert_eq!(lyrics.effective_position_ms(500), 500);
        lyrics.user_offset_ms = 250;
        assert_eq!(lyrics.effective_position_ms(500), 750);
        assert_eq!(lyrics.line_start_ms(0), Some(1_000));
        assert_eq!(lyrics.line_start_ms(9), None);
        assert_eq!(lyrics.line_end_ms(0), Some(3_000));
        assert_eq!(lyrics.line_end_ms(1), Some(5_000));
        assert_eq!(lyrics.line_end_ms(9), None);

        // Line 0 spans 1000..3000: raw position + 250 offset.
        assert_eq!(lyrics.line_progress(0, 749), 0.0); // effective 999
        assert!((lyrics.line_progress(0, 750) - 0.0).abs() < 1e-6); // effective 1000
        assert!((lyrics.line_progress(0, 1_250) - 0.25).abs() < 1e-6); // effective 1500
        assert!((lyrics.line_progress(0, 2_750) - 1.0).abs() < 1e-6); // effective 3000
        assert_eq!(lyrics.line_progress(0, 9_999), 1.0);
        assert_eq!(lyrics.line_progress(9, 0), 0.0);

        // Words: ab 1000..2000, cd 2000..3000.
        assert_eq!(lyrics.word_progress(0, 0, 749), 0.0);
        assert!((lyrics.word_progress(0, 0, 1_250) - 0.5).abs() < 1e-6); // effective 1500
        assert_eq!(lyrics.word_progress(0, 0, 1_750), 1.0); // effective 2000
        assert!((lyrics.word_progress(0, 1, 2_250) - 0.5).abs() < 1e-6); // effective 2500
        assert_eq!(lyrics.word_progress(0, 9, 0), 0.0);
        assert_eq!(lyrics.word_progress(9, 0, 0), 0.0);

        assert_eq!(lyrics.current_word_index(0, 0), None); // effective 250
        assert_eq!(lyrics.current_word_index(0, 750), Some(0)); // effective 1000
        assert_eq!(lyrics.current_word_index(0, 1_749), Some(0)); // effective 1999
        assert_eq!(lyrics.current_word_index(0, 1_750), Some(1)); // effective 2000
        assert_eq!(lyrics.current_word_index(9, 0), None);
        assert_eq!(lyrics.current_index(750), Some(0));
        assert_eq!(lyrics.current_index(3_750), Some(1)); // effective 4000
    }

    #[test]
    fn last_lrc_line_without_end_stays_none_and_uses_documented_progress_fallback() {
        let lyrics = parse_lrc("[00:01.00]a\n[00:03.00]b", 0);
        assert_eq!(lyrics.lines[0].end_ms, Some(3_000));
        assert_eq!(lyrics.lines[1].end_ms, None);
        assert_eq!(lyrics.line_end_ms(1), None);
        assert_eq!(lyrics.line_progress(1, 2_999), 0.0);
        assert_eq!(lyrics.line_progress(1, 3_000), 0.0);
        assert!((lyrics.line_progress(1, 5_500) - 0.5).abs() < 1e-6);
        assert_eq!(lyrics.line_progress(1, 8_000), 1.0);
        assert_eq!(lyrics.line_progress(1, 600_000), 1.0);
    }
}
