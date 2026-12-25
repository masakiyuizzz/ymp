//! ReplayGain tag reading through lofty (ID3 TXXX, Vorbis comments, MP4 freeform, APE).
//!
//! The audio engine only calls this from the decode worker (never the engine
//! loop) and only when `playback.replaygain != "off"`.

use std::path::Path;

use lofty::prelude::*;

use crate::audio::dsp::ReplayGainTags;

/// Parse a ReplayGain value such as `"-6.50 dB"`, `"-6.5dB"` or `"0.988"`.
pub fn parse_gain_value(text: &str) -> Option<f32> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    // Take the first whitespace-separated token, trimming a trailing "dB".
    let token = t.split_whitespace().next().unwrap_or(t);
    let token = token
        .strip_suffix("dB")
        .or_else(|| token.strip_suffix("db"))
        .or_else(|| token.strip_suffix("DB"))
        .unwrap_or(token)
        .trim();
    let v: f32 = token.parse().ok()?;
    if v.is_finite() {
        Some(v)
    } else {
        None
    }
}

/// Read ReplayGain tags from a file. Missing or unreadable tags yield the
/// default (all `None`), never an error.
pub fn read_replaygain_tags(path: &Path) -> ReplayGainTags {
    let mut out = ReplayGainTags::default();
    let Ok(tagged) = lofty::read_from_path(path) else {
        return out;
    };
    for tag in tagged.tags() {
        for (key, slot) in [
            (ItemKey::ReplayGainTrackGain, 0u8),
            (ItemKey::ReplayGainTrackPeak, 1),
            (ItemKey::ReplayGainAlbumGain, 2),
            (ItemKey::ReplayGainAlbumPeak, 3),
        ] {
            if let Some(raw) = tag.get_string(&key) {
                if let Some(v) = parse_gain_value(raw) {
                    match slot {
                        0 if out.track_gain_db.is_none() => out.track_gain_db = Some(v),
                        1 if out.track_peak.is_none() => out.track_peak = Some(v),
                        2 if out.album_gain_db.is_none() => out.album_gain_db = Some(v),
                        3 if out.album_peak.is_none() => out.album_peak = Some(v),
                        _ => {}
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::config::WriteOptions;
    use lofty::file::TaggedFileExt;
    use lofty::tag::{Tag, TagType};

    #[test]
    fn parses_gain_and_peak_strings() {
        assert_eq!(parse_gain_value("-6.50 dB"), Some(-6.5));
        assert_eq!(parse_gain_value("  +3.0 dB "), Some(3.0));
        assert_eq!(parse_gain_value("-7.2dB"), Some(-7.2));
        assert_eq!(parse_gain_value("0.988"), Some(0.988));
        assert_eq!(parse_gain_value(""), None);
        assert_eq!(parse_gain_value("dB"), None);
        assert_eq!(parse_gain_value("NaN"), None);
        assert_eq!(parse_gain_value("inf"), None);
    }

    #[test]
    fn missing_or_garbage_file_yields_empty_tags() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.flac");
        assert_eq!(read_replaygain_tags(&missing), ReplayGainTags::default());
        let garbage = dir.path().join("garbage.flac");
        std::fs::write(&garbage, b"not a flac file at all").unwrap();
        assert_eq!(read_replaygain_tags(&garbage), ReplayGainTags::default());
    }

    #[test]
    fn reads_replaygain_from_id3_tags() {
        let dir = tempfile::tempdir().unwrap();
        let mp3 = dir.path().join("rg.mp3");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-y", "-f", "lavfi", "-i",
                "sine=frequency=440:duration=0.1", "-c:a", "libmp3lame", "-b:a", "64k",
            ])
            .arg(&mp3)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skipping replaygain tag round-trip: ffmpeg unavailable or failed");
            return;
        }
        let mut tagged = lofty::read_from_path(&mp3).unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.insert_text(ItemKey::ReplayGainTrackGain, "-6.50 dB".to_string());
        tag.insert_text(ItemKey::ReplayGainTrackPeak, "0.988".to_string());
        tag.insert_text(ItemKey::ReplayGainAlbumGain, "-5.00 dB".to_string());
        tag.insert_text(ItemKey::ReplayGainAlbumPeak, "1.010".to_string());
        tagged.insert_tag(tag);
        let id3 = tagged.primary_tag_mut().unwrap();
        let _ = id3;
        // Save through the TagExt API on the inserted tag.
        let saved = tagged.save_to_path(&mp3, WriteOptions::default());
        if saved.is_err() {
            // Retry by writing the tag directly on a fresh read.
            let mut again = lofty::read_from_path(&mp3).unwrap();
            again.insert_tag(Tag::new(TagType::Id3v2));
            let t = again.primary_tag_mut().unwrap();
            t.insert_text(ItemKey::ReplayGainTrackGain, "-6.50 dB".to_string());
            t.insert_text(ItemKey::ReplayGainTrackPeak, "0.988".to_string());
            t.insert_text(ItemKey::ReplayGainAlbumGain, "-5.00 dB".to_string());
            t.insert_text(ItemKey::ReplayGainAlbumPeak, "1.010".to_string());
            again.save_to_path(&mp3, WriteOptions::default()).unwrap();
        }
        let tags = read_replaygain_tags(&mp3);
        assert_eq!(tags.track_gain_db, Some(-6.5), "tags: {tags:?}");
        assert_eq!(tags.track_peak, Some(0.988));
        assert_eq!(tags.album_gain_db, Some(-5.0));
        assert_eq!(tags.album_peak, Some(1.01));
    }
}
