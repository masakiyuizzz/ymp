//! Local lyrics: sidecar .lrc lookup, embedded tag lyrics and LRC parsing
//! (docs/ymp.md section 4.4, YMP-OPS-07).
//!
//! - Sources: same-folder same-stem .lrc first, then embedded lyrics read via
//!   lofty (ID3 USLT / Vorbis LYRICS / MP4 copyright-lyr all map to
//!   ItemKey::Lyrics). No network access.
//! - Parser: [mm:ss], [mm:ss.xx], [mm:ss.xxx], multiple timestamps per line,
//!   [offset:+/-ms], CRLF, untimed text lines (plain view), metadata tags such
//!   as [ti:...] ignored, non-UTF-8 input decoded lossily.
//! - Offset semantics: the combined offset is file [offset:] + [lyrics]
//!   offset_ms. A line becomes active when
//!   time_ms <= position_ms + effective_offset_ms (positive offset makes lyrics
//!   appear earlier). Seek/pause just re-evaluate the playback position.

use std::fs;
use std::path::{Path, PathBuf};

use lofty::config::ParseOptions;
use lofty::prelude::*;
use lofty::probe::Probe;

use crate::config::LyricsConfig;
use crate::core::track::Track;

/// Where the loaded lyrics came from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LyricsSource {
    #[default]
    None,
    Sidecar(PathBuf),
    Embedded,
}

/// One timed lyric line. time_ms is the raw timestamp from the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricLine {
    pub time_ms: i64,
    pub text: String,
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

    /// Index of the active timed line at position_ms (last line whose
    /// timestamp is <= position + effective offset). None before the first line.
    pub fn current_index(&self, position_ms: u64) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        let threshold = (position_ms.min(i64::MAX as u64) as i64)
            .saturating_add(self.effective_offset_ms() as i64);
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
    !key.is_empty()
        && key.len() <= 16
        && key.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Parse LRC text. user_offset_ms is [lyrics] offset_ms and is added to the
/// file's own [offset:...] value.
pub fn parse_lrc(content: &str, user_offset_ms: i32) -> Lyrics {
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut timed: Vec<LyricLine> = Vec::new();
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
                timed.push(LyricLine {
                    time_ms: ts,
                    text: text.to_string(),
                });
            }
        } else if tag_only {
            // Metadata / offset lines ([ti:...], [offset:...]) are not lyrics.
            continue;
        } else if !text.is_empty() {
            plain.push(text.to_string());
        }
    }

    timed.sort_by_key(|line| line.time_ms);
    Lyrics {
        lines: timed,
        plain,
        file_offset_ms,
        user_offset_ms,
        source: LyricsSource::None,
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
                LyricLine { time_ms: 1_000, text: "line one".into() },
                LyricLine { time_ms: 2_500, text: "chorus".into() },
                LyricLine { time_ms: 5_250, text: "chorus".into() },
                LyricLine { time_ms: 10_000, text: "ten seconds".into() },
                LyricLine { time_ms: 12_123, text: "extra digits".into() },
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
        let weird = parse_lrc("[aa:bb] tag ignored\n[0a:bb] nope\n[00:xx.00] nope2\n[00:05.00] ok", 0);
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
        assert_eq!(lyrics.source, LyricsSource::Sidecar(dir.path().join("song.lrc")));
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
}
