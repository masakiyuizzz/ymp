//! Audio URL parsing: actual quality, downgrade detection, format checks.
//!
//! The service requests a tier exactly as chosen by the caller and treats the
//! response as authoritative: `data[0].level/type/br/size` are parsed verbatim,
//! a lower actual tier is reported as `downgraded` (the request preference is
//! never rewritten), and unknown/encrypted types are rejected.
//!
//! No membership level is hard-coded to any tier: VIP/SVIP entitlements are
//! decided by the per-track URL response only.

use serde_json::Value;

use super::parse;
use super::types::*;

/// Plain audio container/codec types the service accepts for caching/download.
/// Anything else (including `ncm` and other DRM/encrypted formats) is rejected.
pub const SUPPORTED_FORMATS: [&str; 7] = ["mp3", "flac", "m4a", "aac", "wav", "ogg", "opus"];

/// Best-effort tier inference for legacy responses that omit `level`.
/// Only used when the response has no level string at all; higher bitrates
/// (above 320 kbps, e.g. FLAC) stay `None` because the tier is ambiguous.
pub fn infer_quality_from_br(br: u64) -> Option<Quality> {
    match br {
        0 => None,
        1..=128_000 => Some(Quality::Standard),
        128_001..=192_000 => Some(Quality::Higher),
        192_001..=320_000 => Some(Quality::Exhigh),
        _ => None,
    }
}

/// Bitrate parameter for the legacy `song_url` fallback.
pub const fn legacy_br_for(quality: Quality) -> &'static str {
    match quality {
        Quality::Standard => "128000",
        Quality::Higher => "192000",
        Quality::Exhigh => "320000",
        Quality::Lossless
        | Quality::Hires
        | Quality::Jyeffect
        | Quality::Vivid
        | Quality::Sky
        | Quality::Dolby
        | Quality::Jymaster => "999000",
    }
}

/// Normalize and validate a response `type` string.
///
/// Keeps the actual type (never coerces unknown types to mp3). Rejects empty,
/// unknown and encrypted/DRM format names with [`ProviderError::UnsupportedFormat`].
pub fn normalize_file_type(raw: &str) -> Result<String, ProviderError> {
    let cleaned: String = raw
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '_'))
        .take(24)
        .collect();
    if cleaned.is_empty() {
        return Err(ProviderError::UnsupportedFormat {
            format: "unknown".to_string(),
        });
    }
    if SUPPORTED_FORMATS.contains(&cleaned.as_str()) {
        Ok(cleaned)
    } else {
        Err(ProviderError::UnsupportedFormat { format: cleaned })
    }
}

/// True when the format name looks like an encrypted/DRM container.
pub fn is_encrypted_format_name(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "ncm" | "kgm" | "kgma" | "qmc" | "mflac" | "mgg" | "enc" | "drm"
    )
}

/// Number of leading bytes inspected when sniffing a media body.
pub const MAGIC_SNIFF_BYTES: usize = 64;

/// Sniff a plain audio container/codec family from its leading bytes.
///
/// Returns the canonical lower-case family name (`mp3`, `flac`, `m4a`,
/// `wav`, `ogg`, `aac`) or `None` when the bytes do not look like supported
/// audio. Used to reject error pages / empty or unrelated payloads even when
/// the HTTP content type lies.
pub(super) fn sniff_audio_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"fLaC") {
        return Some("flac");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return Some("ogg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("wav");
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("m4a");
    }
    if bytes.starts_with(b"ID3") {
        return Some("mp3");
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF {
        let second = bytes[1];
        // ADTS AAC: 12-bit sync word `0xFFF` with layer bits `00`.
        if (second & 0xF6) == 0xF0 {
            return Some("aac");
        }
        // MPEG audio frame sync (MP3 family): 11-bit sync word, layer != 00.
        if (second & 0xE0) == 0xE0 && (second & 0x06) != 0 {
            return Some("mp3");
        }
    }
    None
}

/// Whether a body head looks like text / markup (HTML, XML, JSON, an error
/// message) rather than binary media.
fn looks_like_text(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index >= bytes.len() {
        return true;
    }
    if matches!(bytes[index], b'<' | b'{' | b'[') {
        return true;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_graphic() || byte.is_ascii_whitespace())
}

/// Validate the leading bytes of a downloaded audio body.
///
/// Rejects empty bodies, HTML/XML/JSON/plain-text error pages, and payloads
/// whose magic bytes match no supported plain audio container (for example an
/// encrypted container or unrelated binary data).
pub(super) fn validate_audio_head(head: &[u8]) -> Result<&'static str, ProviderError> {
    if head.is_empty() {
        return Err(ProviderError::ProtocolError {
            code: None,
            detail: "media response was empty".to_string(),
        });
    }
    if looks_like_text(head) {
        return Err(ProviderError::ProtocolError {
            code: None,
            detail: "media response is not audio".to_string(),
        });
    }
    sniff_audio_format(head).ok_or_else(|| ProviderError::UnsupportedFormat {
        format: "unknown".to_string(),
    })
}

/// Validate that a stream URL is a plain http(s) URL without control characters.
pub fn validate_stream_url(url: &str) -> Result<(), ProviderError> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.len() > 8192
        || !(trimmed.starts_with("https://") || trimmed.starts_with("http://"))
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ProviderError::ProtocolError {
            code: None,
            detail: "invalid media url".to_string(),
        });
    }
    Ok(())
}

fn infer_type_from_url(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or(path);
    let (_, ext) = last.rsplit_once('.')?;
    let normalized = normalize_file_type(ext).ok()?;
    Some(normalized)
}

/// Select the first audio entry from `/data/0` (array) or `/data` (object).
pub fn select_audio_entry(body: &Value) -> Option<&Value> {
    match body.get("data")? {
        Value::Array(items) => items.first().filter(|v| v.is_object()),
        Value::Object(_) => body.get("data"),
        _ => None,
    }
}

/// Classify why an audio entry has no URL (best effort from response hints).
pub fn classify_unavailable(body: &Value, entry: Option<&Value>) -> AudioUnavailableReason {
    let body_code = parse::body_code(body);
    let entry_code = entry.and_then(|e| parse::value_i64(e.get("code")));
    let fee = entry.and_then(|e| parse::value_i64(e.get("fee")));

    if body_code == Some(301) || entry_code == Some(301) || entry_code == Some(-110) {
        return AudioUnavailableReason::LoginRequired;
    }
    if entry_code == Some(404) {
        return AudioUnavailableReason::CopyrightRestricted;
    }
    if let Some(fee) = fee {
        match fee {
            1 | 8 => return AudioUnavailableReason::VipRequired,
            4 => return AudioUnavailableReason::CopyrightRestricted,
            _ => {}
        }
    }
    AudioUnavailableReason::Unknown
}

/// When no specific hint is available, an anonymous session is nudged toward
/// "sign in" while a logged-in session keeps the generic `Unknown` reason.
pub const fn refine_unavailable_reason(
    reason: AudioUnavailableReason,
    logged_in: bool,
) -> AudioUnavailableReason {
    match reason {
        AudioUnavailableReason::Unknown if !logged_in => AudioUnavailableReason::LoginRequired,
        other => other,
    }
}

const fn reason_priority(reason: AudioUnavailableReason) -> u8 {
    match reason {
        AudioUnavailableReason::Unknown => 0,
        AudioUnavailableReason::LoginRequired => 1,
        AudioUnavailableReason::RegionRestricted => 2,
        AudioUnavailableReason::VipRequired => 3,
        AudioUnavailableReason::CopyrightRestricted => 4,
    }
}

/// Pick the more specific of two unavailable reasons.
pub const fn choose_reason(
    current: AudioUnavailableReason,
    candidate: AudioUnavailableReason,
) -> AudioUnavailableReason {
    if reason_priority(candidate) > reason_priority(current) {
        candidate
    } else {
        current
    }
}

/// Result of parsing one audio URL response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioLookup {
    /// A usable stream with actual type/level/bitrate/size.
    Ready(AudioSource),
    /// The endpoint returned no URL; the reason is a best-effort hint.
    Unavailable(AudioUnavailableReason),
}

/// Parse an audio URL response body (`song_url_v1`, `song_download_url_v1`,
/// `song_url`) into an [`AudioSource`] or an unavailable hint.
///
/// Business errors other than empty URLs become `Err`:
/// - `301` → `NotAuthenticated`
/// - `503`/`-460`/`405` → `RateLimited`
/// - other non-200 codes → `ProtocolError` (message sanitized)
///
/// A non-empty URL with an unknown/unsupported/encrypted `type` is rejected
/// with `UnsupportedFormat`.
pub fn parse_audio_body(
    body: &Value,
    track_id: i64,
    requested: Quality,
    endpoint: AudioEndpoint,
) -> Result<AudioLookup, ProviderError> {
    match parse::body_code(body) {
        Some(200) | None => {}
        Some(301) => return Err(ProviderError::NotAuthenticated),
        Some(code) => {
            if matches!(code, 503 | -460 | 405) {
                return Err(ProviderError::RateLimited {
                    retry_after_ms: None,
                });
            }
            let detail = parse::body_message(body);
            return Err(ProviderError::ProtocolError {
                code: Some(code),
                detail: if detail.is_empty() {
                    "audio url request failed".to_string()
                } else {
                    detail
                },
            });
        }
    }

    let Some(entry) = select_audio_entry(body) else {
        return Ok(AudioLookup::Unavailable(classify_unavailable(body, None)));
    };

    let url = entry
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if url.is_empty() {
        return Ok(AudioLookup::Unavailable(classify_unavailable(body, Some(entry))));
    }
    validate_stream_url(url)?;

    let raw_type = entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let file_type = if raw_type.is_empty() {
        infer_type_from_url(url).ok_or_else(|| ProviderError::UnsupportedFormat {
            format: "unknown".to_string(),
        })?
    } else {
        normalize_file_type(&raw_type)?
    };

    let br = parse::value_u64(entry.get("br")).unwrap_or(0);
    let raw_level = entry
        .get("level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let actual_quality = match raw_level.as_deref() {
        Some(level) => Quality::parse_from_str(level),
        // Legacy `/song/url` responses sometimes omit `level`; infer the tier
        // from the bitrate so downgrades are still reported honestly.
        None => infer_quality_from_br(br),
    };
    // Never echo the requested tier as the actual level when the response did
    // not tell us: a legacy response without `level` and an ambiguous bitrate
    // (unknown or above 320 kbps) stays explicitly `"unknown"`.
    let level = raw_level
        .clone()
        .or_else(|| actual_quality.map(|q| q.as_str().to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    // Conservative: only claim a downgrade when a lower actual tier was
    // positively inferred; an unknown actual tier does not assert one.
    let downgraded = actual_quality.is_some_and(|actual| actual.is_lower_than(requested));
    let size = parse::value_u64(entry.get("size")).unwrap_or(0);
    let trial = match entry.get("freeTrialInfo") {
        None | Some(Value::Null) => false,
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    };

    Ok(AudioLookup::Ready(AudioSource {
        track_id,
        url: url.to_string(),
        file_type,
        level,
        actual_quality,
        requested,
        br,
        size,
        trial,
        downgraded,
        endpoint,
    }))
}
