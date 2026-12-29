//! Pure response parsing and redaction helpers.
//!
//! Every function here takes `serde_json::Value` (or plain strings) and has no
//! network or filesystem side effects, which keeps them directly unit-testable
//! against synthetic fixtures.

use std::time::{SystemTime, UNIX_EPOCH};

use cria::{ApiResponse, NcmError};
use serde_json::Value;

use super::types::*;

/// Current wall-clock time in milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Collision-resistant suffix for temporary files (`.part.<pid>.<n>.<rand>`).
pub fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{:x}{:08x}", seq, nanos)
}

// ---------------------------------------------------------------------------
// Generic JSON helpers
// ---------------------------------------------------------------------------

/// Numeric or decimal-string integer conversion.
pub fn value_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().and_then(|v| i64::try_from(v).ok())),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Non-negative integer conversion (numbers or decimal strings).
pub fn value_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_i64().and_then(|v| u64::try_from(v).ok())),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// Trimmed non-empty string value.
pub fn value_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// First trimmed non-empty string among direct object keys.
fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(found) = value_str(value.get(*key)) {
            return Some(found);
        }
    }
    None
}

/// First trimmed non-empty string among JSON pointers.
fn ptr_str<'a>(value: &'a Value, pointers: &[&str]) -> Option<&'a str> {
    for pointer in pointers {
        if let Some(found) = value_str(value.pointer(*pointer)) {
            return Some(found);
        }
    }
    None
}

fn boolish(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|v| v != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Top-level business code (`body.code`), supporting integer or decimal string.
pub fn body_code(body: &Value) -> Option<i64> {
    value_i64(body.get("code"))
}

/// First sanitized server message from common locations.
pub fn body_message(body: &Value) -> String {
    let raw = ptr_str(body, &["/msg", "/message", "/data/msg", "/data/message"]).unwrap_or("");
    sanitize_remote_message(raw)
}

// ---------------------------------------------------------------------------
// Redaction / sanitization
// ---------------------------------------------------------------------------

/// Redact a URL: keep scheme, host and path; drop userinfo, query and fragment.
pub fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some(scheme_end) = trimmed.find("://") else {
        return "[redacted-url]".to_string();
    };
    let scheme = &trimmed[..scheme_end];
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return "[redacted-url]".to_string();
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let after = &rest[authority_end..];
    // Strip userinfo if present (everything up to the last '@').
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let path_end = after.find(['?', '#']).unwrap_or(after.len());
    let path = &after[..path_end];
    let has_sensitive_tail = path_end < after.len();
    let mut out = String::with_capacity(scheme.len() + 3 + host.len() + path.len() + 12);
    out.push_str(scheme);
    out.push_str("://");
    out.push_str(host);
    out.push_str(path);
    if has_sensitive_tail {
        out.push_str("?[redacted]");
    }
    out
}

/// Sanitize a remote message before it can reach an error or a UI string.
///
/// - keeps only the first line;
/// - replaces any `http(s)://...` token with `[url]`;
/// - removes control characters and collapses whitespace;
/// - truncates to 160 characters.
pub fn sanitize_remote_message(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or("");
    let mut cleaned = String::with_capacity(first_line.len().min(256));
    let mut rest = first_line;
    loop {
        let lower = rest.to_ascii_lowercase();
        let found = lower.find("http://").into_iter().chain(lower.find("https://")).min();
        match found {
            Some(start) => {
                cleaned.push_str(&rest[..start]);
                let tail = &rest[start..];
                let end = tail
                    .char_indices()
                    .find(|(idx, c)| {
                        *idx > 0
                            && (c.is_whitespace() || matches!(c, ',' | ';' | ')' | '\u{ff0c}' | '\u{3002}' | '\u{ff1b}' | '\u{ff09}'))
                    })
                    .map(|(idx, _)| idx)
                    .unwrap_or(tail.len());
                cleaned.push_str("[url]");
                rest = &tail[end..];
            }
            None => {
                cleaned.push_str(rest);
                break;
            }
        }
    }
    let collapsed: String = cleaned
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out: String = collapsed.chars().take(160).collect();
    if collapsed.chars().count() > 160 {
        out.push('\u{2026}');
    }
    out
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

/// Map a business code (`body.code`) to a structured provider error.
pub fn map_business_code(code: i64, raw_msg: &str) -> ProviderError {
    let detail = sanitize_remote_message(raw_msg);
    let detail = if detail.is_empty() {
        "request failed".to_string()
    } else {
        detail
    };
    match code {
        301 | 302 => ProviderError::NotAuthenticated,
        503 | -460 | 405 => ProviderError::RateLimited {
            retry_after_ms: None,
        },
        400 => ProviderError::InvalidInput {
            field: "request",
            detail,
        },
        _ => ProviderError::ProtocolError {
            code: Some(code),
            detail,
        },
    }
}

/// Map login-specific rejection codes (502 wrong password, 503 captcha...).
pub fn map_login_code(code: i64, raw_msg: &str) -> ProviderError {
    let detail = sanitize_remote_message(raw_msg);
    match code {
        301 => ProviderError::NotAuthenticated,
        501 => ProviderError::LoginRejected {
            code: Some(501),
            reason: "account not found".to_string(),
        },
        502 => ProviderError::BadCredentials { code: Some(502) },
        503 => ProviderError::LoginRejected {
            code: Some(503),
            reason: if detail.is_empty() {
                "incorrect captcha".to_string()
            } else {
                detail
            },
        },
        504 => ProviderError::LoginRejected {
            code: Some(504),
            reason: if detail.is_empty() {
                "captcha expired".to_string()
            } else {
                detail
            },
        },
        509 => ProviderError::LoginRejected {
            code: Some(509),
            reason: "too many failed attempts".to_string(),
        },
        400 => ProviderError::InvalidInput {
            field: "login",
            detail: if detail.is_empty() {
                "invalid login request".to_string()
            } else {
                detail
            },
        },
        _ => {
            let detail = if detail.is_empty() {
                "login failed".to_string()
            } else {
                detail
            };
            ProviderError::LoginRejected {
                code: Some(code),
                reason: detail,
            }
        }
    }
}

/// Map a CRIA transport/API error to a structured provider error.
pub fn map_ncm_error(err: NcmError) -> ProviderError {
    match err {
        NcmError::Timeout { .. } => ProviderError::Timeout,
        NcmError::RateLimited(_) => ProviderError::RateLimited {
            retry_after_ms: None,
        },
        NcmError::AuthRequired(_) => ProviderError::NotAuthenticated,
        NcmError::InvalidParam(msg) => ProviderError::InvalidInput {
            field: "request",
            detail: sanitize_remote_message(&msg),
        },
        NcmError::Api { code, msg } => map_business_code(code, &msg),
        NcmError::Http(http_err) => match http_err {
            cyper::Error::Timeout => ProviderError::Timeout,
            _ => ProviderError::Offline,
        },
        NcmError::Crypto(_) => ProviderError::ProtocolError {
            code: None,
            detail: "request encryption failed".to_string(),
        },
        NcmError::Json(_) | NcmError::ResponseDecode { .. } => ProviderError::ProtocolError {
            code: None,
            detail: "invalid response payload".to_string(),
        },
        NcmError::Unknown(_) => ProviderError::Internal {
            detail: "client request failed".to_string(),
        },
    }
}

/// Require a successful business response and return its `body`.
///
/// `Ok(response)` alone is not success: `body.code` must be `200` (or absent
/// with compatible status `200`).
pub fn check_success_body(response: ApiResponse) -> Result<Value, ProviderError> {
    let code = response.business_code().or_else(|| body_code(&response.body));
    let message = body_message(&response.body);
    match code {
        Some(200) => Ok(response.body),
        Some(code) => Err(map_business_code(code, &message)),
        None => {
            if response.status == 200 {
                Ok(response.body)
            } else {
                Err(ProviderError::ProtocolError {
                    code: Some(response.status),
                    detail: "request failed".to_string(),
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Auth / account / VIP helpers
// ---------------------------------------------------------------------------

/// Map a QR check code to [`QrPollState`].
pub fn parse_qr_state(code: i64) -> QrPollState {
    match code {
        800 => QrPollState::Expired,
        801 => QrPollState::WaitingScan,
        802 => QrPollState::WaitingConfirm,
        803 => QrPollState::Authorized,
        other => QrPollState::Unknown(other),
    }
}

/// True when a cookie header contains a non-empty login session token.
///
/// Only `MUSIC_U` proves a signed-in session; `MUSIC_A` is the anonymous
/// visitor token and must never be treated as a login.
pub fn cookie_has_login(cookie: &str) -> bool {
    cookie.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        name.trim() == "MUSIC_U" && !value.trim().is_empty()
    })
}

/// Validate and normalize a cookie string pasted by the user.
///
/// Accepts an optional `Cookie:` prefix, rejects control characters and empty
/// or malformed input. Error details never echo the cookie value.
pub fn sanitize_cookie_input(raw: &str) -> Result<String, ProviderError> {
    let trimmed = raw.trim();
    let lowered_prefix = trimmed
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("cookie:"))
        .map(|_| &trimmed[7..])
        .unwrap_or(trimmed)
        .trim();
    if lowered_prefix.is_empty() {
        return Err(ProviderError::InvalidInput {
            field: "cookie",
            detail: "cookie must not be empty".to_string(),
        });
    }
    if lowered_prefix
        .chars()
        .any(|c| c.is_control() || c == '\r' || c == '\n')
    {
        return Err(ProviderError::InvalidInput {
            field: "cookie",
            detail: "cookie must not contain control characters".to_string(),
        });
    }
    let parts: Vec<&str> = lowered_prefix
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || parts.iter().all(|part| !part.contains('=')) {
        return Err(ProviderError::InvalidInput {
            field: "cookie",
            detail: "cookie must contain name=value pairs".to_string(),
        });
    }
    let joined = parts.join("; ");
    if joined.len() > 16 * 1024 {
        return Err(ProviderError::InvalidInput {
            field: "cookie",
            detail: "cookie is too long".to_string(),
        });
    }
    Ok(joined)
}

/// Extract a non-sensitive account summary from `login_status`, `user_account`
/// or `login` responses (top-level or under `data`).
pub fn extract_account(body: &Value) -> Option<AccountSummary> {
    let profile = ["/profile", "/data/profile"]
        .into_iter()
        .find_map(|ptr| body.pointer(ptr))
        .filter(|v| v.is_object());
    let account = ["/account", "/data/account"]
        .into_iter()
        .find_map(|ptr| body.pointer(ptr))
        .filter(|v| v.is_object());
    let uid = profile
        .and_then(|p| value_i64(p.get("userId")))
        .or_else(|| account.and_then(|a| value_i64(a.get("id"))))
        .filter(|id| *id > 0);
    let nickname = profile
        .and_then(|p| str_field(p, &["nickname"]))
        .or_else(|| account.and_then(|a| str_field(a, &["userName", "nickname"])))
        .map(str::to_string);
    let avatar_url = profile
        .and_then(|p| str_field(p, &["avatarUrl", "avatarDetail"]))
        .map(str::to_string);
    if uid.is_none() && nickname.is_none() {
        return None;
    }
    Some(AccountSummary {
        uid,
        nickname,
        avatar_url,
        vip: None,
    })
}

/// Parse VIP hints from `vip_info_v2` / `vip_info` responses.
///
/// Handles both `{ data: { ... } }` and top-level shapes; missing fields stay
/// `None`. This is a display hint only.
pub fn parse_vip_hint(body: &Value) -> VipInfoHint {
    let root = body
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(body);
    let package = root.get("musicPackage").filter(|v| v.is_object());
    let associator = root.get("associator").filter(|v| v.is_object());

    let int_at = |v: Option<&Value>, key: &str| value_i64(v.and_then(|obj| obj.get(key)));

    let red_vip_level = int_at(Some(root), "redVipLevel");
    let redplus_level = int_at(Some(root), "redplusLevel");
    let vip_code = int_at(Some(root), "vipCode")
        .or_else(|| int_at(package, "vipCode"))
        .or_else(|| int_at(associator, "vipCode"));
    let is_sign = boolish(root.get("isSign"))
        .or_else(|| boolish(package.and_then(|p| p.get("isSign"))))
        .or_else(|| boolish(associator.and_then(|a| a.get("isSign"))));
    let expire_time_ms = int_at(Some(root), "expireTime")
        .or_else(|| int_at(package, "expireTime"))
        .or_else(|| int_at(associator, "expireTime"));
    let music_package_vip_code = int_at(package, "vipCode");
    let music_package_is_sign = boolish(package.and_then(|p| p.get("isSign")));
    let music_package_expire_time_ms = int_at(package, "expireTime");
    let associator_vip_code = int_at(associator, "vipCode");
    let associator_is_sign = boolish(associator.and_then(|a| a.get("isSign")));
    let associator_expire_time_ms = int_at(associator, "expireTime");

    let positive = |v: Option<i64>| v.is_some_and(|n| n > 0);
    let active_hint = positive(red_vip_level)
        || positive(redplus_level)
        || positive(vip_code)
        || positive(music_package_vip_code)
        || positive(associator_vip_code)
        || is_sign == Some(true)
        || music_package_is_sign == Some(true)
        || associator_is_sign == Some(true);

    VipInfoHint {
        vip_code,
        is_sign,
        expire_time_ms,
        red_vip_level,
        redplus_level,
        music_package_vip_code,
        music_package_is_sign,
        music_package_expire_time_ms,
        associator_vip_code,
        associator_is_sign,
        associator_expire_time_ms,
        active_hint,
    }
}

// ---------------------------------------------------------------------------
// Lyrics
// ---------------------------------------------------------------------------

fn lyric_field(body: &Value, key: &str) -> Option<String> {
    let value = body.get(key)?;
    let text = match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map
            .get("lyric")
            .and_then(Value::as_str)
            .or_else(|| map.get(key).and_then(Value::as_str)),
        _ => None,
    }?;
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Parse `lyric_new` response body into raw lyric strings.
///
/// Accepts `{"lyric": "..."}` objects as well as bare strings, and tolerates
/// missing fields. Text is kept verbatim (no parsing or trimming).
pub fn parse_lyric_payload(body: &Value) -> LyricPayload {
    LyricPayload {
        lrc: lyric_field(body, "lrc"),
        yrc: lyric_field(body, "yrc"),
        tlyric: lyric_field(body, "tlyric"),
        ytlrc: lyric_field(body, "ytlrc"),
    }
}

// ---------------------------------------------------------------------------
// Catalog parsing
// ---------------------------------------------------------------------------

fn parse_artist_ref(item: &Value) -> Option<OnlineArtist> {
    let name = str_field(item, &["name"])?;
    Some(OnlineArtist {
        id: value_i64(item.get("id")).unwrap_or(0),
        name: name.to_string(),
        avatar_url: str_field(item, &["picUrl", "img1v1Url", "avatarUrl"]).map(str::to_string),
    })
}

/// Parse a single song object (search, playlist, album, artist hot songs...).
pub fn parse_track(item: &Value) -> Option<OnlineTrack> {
    let id = value_i64(item.get("id"))?;
    if id <= 0 {
        return None;
    }
    let title = str_field(item, &["name"])?.to_string();

    let mut artists = Vec::new();
    if let Some(list) = item
        .get("ar")
        .or_else(|| item.get("artists"))
        .and_then(Value::as_array)
    {
        for artist in list {
            if let Some(parsed) = parse_artist_ref(artist) {
                artists.push(parsed);
            }
        }
    }
    if artists.is_empty() {
        if let Some(single) = item.get("artist").filter(|v| v.is_object()) {
            if let Some(parsed) = parse_artist_ref(single) {
                artists.push(parsed);
            }
        }
    }

    let album = item
        .get("al")
        .or_else(|| item.get("album"))
        .filter(|v| v.is_object())
        .and_then(|al| {
            let name = str_field(al, &["name"])?.to_string();
            Some(OnlineAlbumRef {
                id: value_i64(al.get("id")).unwrap_or(0),
                name,
                cover_url: str_field(al, &["picUrl", "blurPicUrl"]).map(str::to_string),
            })
        });

    let cover_url = album
        .as_ref()
        .and_then(|a| a.cover_url.clone())
        .or_else(|| str_field(item, &["picUrl", "coverImgUrl"]).map(str::to_string));

    let duration_ms = value_u64(item.get("dt"))
        .or_else(|| value_u64(item.get("duration")))
        .unwrap_or(0);
    let track_no = value_u64(item.get("no")).map(|n| n.min(u32::MAX as u64) as u32);
    let disc_no = value_u64(item.get("cd")).map(|n| n.min(u32::MAX as u64) as u32);
    let play_count = value_u64(item.get("pop")).or_else(|| value_u64(item.get("playCount")));
    let fee = value_i64(item.get("fee"));
    let mut alias = string_list(item.get("alia"));
    if alias.is_empty() {
        alias = string_list(item.get("alias"));
    }
    if alias.is_empty() {
        alias = string_list(item.get("tns"));
    }
    let publish_time_ms = value_i64(item.get("publishTime"));

    Some(OnlineTrack {
        id,
        title,
        artists,
        album,
        duration_ms,
        cover_url,
        track_no,
        disc_no,
        play_count,
        fee,
        alias,
        publish_time_ms,
    })
}

fn parse_track_list(value: Option<&Value>) -> Vec<OnlineTrack> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_track).collect())
        .unwrap_or_default()
}

/// Parse an album summary object.
pub fn parse_album_summary(item: &Value) -> Option<OnlineAlbumSummary> {
    let id = value_i64(item.get("id"))?;
    if id <= 0 {
        return None;
    }
    let name = str_field(item, &["name"])?.to_string();
    let cover_url = str_field(item, &["picUrl", "blurPicUrl", "coverImgUrl"]).map(str::to_string);
    let mut artist_names: Vec<String> = item
        .get("artists")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|artist| str_field(artist, &["name"]).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if artist_names.is_empty() {
        if let Some(name) = value_str(item.pointer("/artist/name")) {
            artist_names.push(name.to_string());
        }
    }
    let track_count = value_u64(item.get("size"))
        .or_else(|| value_u64(item.get("trackCount")))
        .map(|n| n.min(u32::MAX as u64) as u32);
    let publish_time_ms = value_i64(item.get("publishTime"));
    Some(OnlineAlbumSummary {
        id,
        name,
        cover_url,
        artist_names,
        track_count,
        publish_time_ms,
    })
}

/// Parse an artist summary object.
pub fn parse_artist_summary(item: &Value) -> Option<OnlineArtistSummary> {
    let id = value_i64(item.get("id"))?;
    if id <= 0 {
        return None;
    }
    let name = str_field(item, &["name"])?.to_string();
    let avatar_url = str_field(item, &["picUrl", "img1v1Url", "avatarUrl"]).map(str::to_string);
    let album_count = value_u64(item.get("albumSize")).map(|n| n.min(u32::MAX as u64) as u32);
    let song_count = value_u64(item.get("musicSize")).or_else(|| value_u64(item.get("songSize")));
    Some(OnlineArtistSummary {
        id,
        name,
        avatar_url,
        album_count,
        song_count,
    })
}

/// Parse a playlist summary object.
pub fn parse_playlist(item: &Value) -> Option<OnlinePlaylist> {
    let id = value_i64(item.get("id"))?;
    if id <= 0 {
        return None;
    }
    let name = str_field(item, &["name"])?.to_string();
    let cover_url = str_field(item, &["coverImgUrl", "picUrl", "blurPicUrl"]).map(str::to_string);
    let creator = ptr_str(item, &["/creator/nickname"]).map(str::to_string);
    let creator_id = value_i64(item.pointer("/creator/userId")).or_else(|| value_i64(item.get("userId")));
    let track_count = value_u64(item.get("trackCount"))
        .map(|n| n.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let play_count = value_u64(item.get("playCount"));
    let subscribed = item.get("subscribed").and_then(Value::as_bool);
    let description = str_field(item, &["description", "desc"]).map(str::to_string);
    let updated_at_ms = value_i64(item.get("updateTime"))
        .or_else(|| value_i64(item.get("trackUpdateTime")));
    Some(OnlinePlaylist {
        id,
        name,
        cover_url,
        creator,
        creator_id,
        track_count,
        play_count,
        subscribed,
        description,
        updated_at_ms,
    })
}

fn build_page<T>(items: Vec<T>, total: Option<u64>, limit: u32, offset: u32, has_more: bool) -> Page<T> {
    Page {
        items,
        total,
        limit,
        offset,
        has_more,
    }
}

fn total_based_has_more(items_len: usize, total: Option<u64>, limit: u32, offset: u32) -> bool {
    match total {
        Some(total) => (offset as u64).saturating_add(items_len as u64) < total,
        None => limit > 0 && items_len as u32 >= limit,
    }
}

/// Parse `cloudsearch` song results.
pub fn parse_search_songs(body: &Value, limit: u32, offset: u32) -> Page<OnlineTrack> {
    let result = body.get("result").unwrap_or(body);
    let items = parse_track_list(result.get("songs"));
    let total = value_u64(result.get("songCount"));
    let has_more = total_based_has_more(items.len(), total, limit, offset);
    build_page(items, total, limit, offset, has_more)
}

/// Parse `cloudsearch` album results.
pub fn parse_search_albums(body: &Value, limit: u32, offset: u32) -> Page<OnlineAlbumSummary> {
    let result = body.get("result").unwrap_or(body);
    let items: Vec<OnlineAlbumSummary> = result
        .get("albums")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_album_summary).collect())
        .unwrap_or_default();
    let total = value_u64(result.get("albumCount"));
    let has_more = total_based_has_more(items.len(), total, limit, offset);
    build_page(items, total, limit, offset, has_more)
}

/// Parse `cloudsearch` artist results.
pub fn parse_search_artists(body: &Value, limit: u32, offset: u32) -> Page<OnlineArtistSummary> {
    let result = body.get("result").unwrap_or(body);
    let items: Vec<OnlineArtistSummary> = result
        .get("artists")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_artist_summary).collect())
        .unwrap_or_default();
    let total = value_u64(result.get("artistCount"));
    let has_more = total_based_has_more(items.len(), total, limit, offset);
    build_page(items, total, limit, offset, has_more)
}

/// Parse `cloudsearch` playlist results.
pub fn parse_search_playlists(body: &Value, limit: u32, offset: u32) -> Page<OnlinePlaylist> {
    let result = body.get("result").unwrap_or(body);
    let items: Vec<OnlinePlaylist> = result
        .get("playlists")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_playlist).collect())
        .unwrap_or_default();
    let total = value_u64(result.get("playlistCount"));
    let has_more = total_based_has_more(items.len(), total, limit, offset);
    build_page(items, total, limit, offset, has_more)
}

/// Parse `user_playlist` (created + subscribed) response into a page.
pub fn parse_user_playlists(body: &Value, limit: u32, offset: u32) -> Page<OnlinePlaylist> {
    let items: Vec<OnlinePlaylist> = body
        .get("playlist")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_playlist).collect())
        .unwrap_or_default();
    let more = body.get("more").and_then(Value::as_bool);
    let has_more = more.unwrap_or_else(|| limit > 0 && items.len() as u32 >= limit);
    build_page(items, None, limit, offset, has_more)
}

/// Parse `playlist_detail` response.
pub fn parse_playlist_detail(body: &Value) -> OnlinePlaylistDetail {
    let playlist_value = body
        .get("playlist")
        .or_else(|| body.pointer("/data/playlist"))
        .filter(|v| v.is_object());
    let Some(playlist_value) = playlist_value else {
        return OnlinePlaylistDetail::default();
    };
    let playlist = parse_playlist(playlist_value).unwrap_or_default();
    let tracks = parse_track_list(playlist_value.get("tracks"));
    let track_ids: Vec<i64> = playlist_value
        .get("trackIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| value_i64(entry.get("id")).or_else(|| value_i64(Some(entry))))
                .filter(|id| *id > 0)
                .collect()
        })
        .unwrap_or_default();
    OnlinePlaylistDetail {
        playlist,
        tracks,
        track_ids,
    }
}

/// Parse a bare `songs` array response (`playlist_track_all` / `playlist_tracks_page`).
pub fn parse_songs_list(body: &Value) -> Vec<OnlineTrack> {
    parse_track_list(body.get("songs"))
}

/// Parse `album` response into an album with songs.
pub fn parse_album(body: &Value) -> OnlineAlbum {
    let album_value = body.get("album").filter(|v| v.is_object()).unwrap_or(body);
    let id = value_i64(album_value.get("id")).unwrap_or(0);
    let name = str_field(album_value, &["name"]).unwrap_or("").to_string();
    if id <= 0 || name.is_empty() {
        return OnlineAlbum::default();
    }
    let cover_url = str_field(album_value, &["picUrl", "blurPicUrl", "coverImgUrl"]).map(str::to_string);
    let mut artists: Vec<OnlineArtist> = album_value
        .get("artists")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_artist_ref).collect())
        .unwrap_or_default();
    if artists.is_empty() {
        if let Some(single) = album_value.get("artist").filter(|v| v.is_object()) {
            if let Some(parsed) = parse_artist_ref(single) {
                artists.push(parsed);
            }
        }
    }
    let publish_time_ms = value_i64(album_value.get("publishTime"));
    let description = str_field(album_value, &["description"]).map(str::to_string);
    let track_count = value_u64(album_value.get("size"))
        .map(|n| n.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let mut songs = parse_track_list(body.get("songs"));
    if songs.is_empty() {
        songs = parse_track_list(album_value.get("songs"));
    }
    let album_ref = OnlineAlbumRef {
        id,
        name: name.clone(),
        cover_url: cover_url.clone(),
    };
    for song in &mut songs {
        if song.album.is_none() {
            song.album = Some(album_ref.clone());
        }
        if song.cover_url.is_none() {
            song.cover_url = cover_url.clone();
        }
        if song.artists.is_empty() {
            song.artists = artists.clone();
        }
    }
    OnlineAlbum {
        id,
        name,
        cover_url,
        artists,
        publish_time_ms,
        description,
        track_count,
        songs,
    }
}

/// Parse `artists` response into artist detail with hot songs.
pub fn parse_artist_detail(body: &Value) -> OnlineArtistDetail {
    let artist_value = body.get("artist").filter(|v| v.is_object()).unwrap_or(&Value::Null);
    let id = value_i64(artist_value.get("id")).unwrap_or(0);
    let name = str_field(artist_value, &["name"]).unwrap_or("").to_string();
    if id <= 0 && name.is_empty() {
        return OnlineArtistDetail::default();
    }
    let avatar_url = str_field(artist_value, &["picUrl", "img1v1Url", "avatarUrl"]).map(str::to_string);
    let alias = string_list(artist_value.get("alias"));
    let brief_desc = str_field(artist_value, &["briefDesc"]).map(str::to_string);
    let album_count = value_u64(artist_value.get("albumSize")).map(|n| n.min(u32::MAX as u64) as u32);
    let song_count = value_u64(artist_value.get("musicSize")).or_else(|| value_u64(artist_value.get("songSize")));
    let hot_songs = parse_track_list(body.get("hotSongs"));
    OnlineArtistDetail {
        artist: OnlineArtist {
            id,
            name,
            avatar_url,
        },
        alias,
        brief_desc,
        album_count,
        song_count,
        hot_songs,
    }
}

/// Parse `artist_songs` response into a page of tracks.
pub fn parse_artist_songs(body: &Value, limit: u32, offset: u32) -> Page<OnlineTrack> {
    let items = parse_songs_list(body);
    let total = value_u64(body.get("total")).or_else(|| value_u64(body.get("songCount")));
    let more = body.get("more").and_then(Value::as_bool);
    let has_more = more.unwrap_or_else(|| {
        if total.is_some() {
            total_based_has_more(items.len(), total, limit, offset)
        } else {
            limit > 0 && items.len() as u32 >= limit
        }
    });
    build_page(items, total, limit, offset, has_more)
}

// ---------------------------------------------------------------------------
// Recommendations / daily songs / personal FM
// ---------------------------------------------------------------------------

/// Parse the first non-empty track array found at one of the JSON pointers.
fn parse_track_array_at(body: &Value, pointers: &[&str]) -> Vec<OnlineTrack> {
    for pointer in pointers {
        if let Some(array) = body.pointer(*pointer).and_then(Value::as_array) {
            let tracks: Vec<OnlineTrack> = array.iter().filter_map(parse_track).collect();
            if !tracks.is_empty() {
                return tracks;
            }
        }
    }
    Vec::new()
}

/// Parse `personalized` recommended playlists into a page.
///
/// Accepts `result`, `playlists`, `data`, `data.playlists` (array) and
/// `result.playlists`; entries without a positive id or non-empty name are
/// dropped. `limit > 0` truncates the parsed list to at most `limit` items;
/// `limit == 0` keeps everything. `total` is unknown (`None`), `offset` is 0
/// and `has_more` is false because this endpoint returns one fixed-size list.
pub fn parse_recommended_playlists(body: &Value, limit: u32) -> Page<OnlinePlaylist> {
    let mut items: Vec<OnlinePlaylist> = Vec::new();
    for pointer in [
        "/result",
        "/result/playlists",
        "/playlists",
        "/data",
        "/data/playlists",
    ] {
        if let Some(array) = body.pointer(pointer).and_then(Value::as_array) {
            let parsed: Vec<OnlinePlaylist> = array.iter().filter_map(parse_playlist).collect();
            if !parsed.is_empty() {
                items = parsed;
                break;
            }
        }
    }
    if limit > 0 && items.len() > limit as usize {
        items.truncate(limit as usize);
    }
    build_page(items, None, limit, 0, false)
}

/// Parse daily recommended songs (`recommend_songs_v1` / `recommend_songs`).
///
/// Accepts `data.dailySongs`, `dailySongs`, `data.songs`, `data.recommend`,
/// `recommend`, `songs`, or `data` itself as an array; the first path that
/// yields parsed tracks wins. Missing/empty/non-array values yield an empty
/// list.
pub fn parse_daily_songs(body: &Value) -> Vec<OnlineTrack> {
    parse_track_array_at(
        body,
        &[
            "/data/dailySongs",
            "/dailySongs",
            "/data/songs",
            "/data/recommend",
            "/recommend",
            "/songs",
            "/data",
        ],
    )
}

/// Parse personal FM tracks (`personal_fm`, `/api/v1/radio/get`).
///
/// NetEase commonly returns `{ "data": [songs...] }`; `data.songs`,
/// `songs`, `recommend` and `result` wrappers are also accepted. Empty,
/// missing or non-array values yield an empty list.
pub fn parse_personal_fm(body: &Value) -> Vec<OnlineTrack> {
    parse_track_array_at(
        body,
        &[
            "/data",
            "/data/songs",
            "/data/recommend",
            "/songs",
            "/recommend",
            "/result",
        ],
    )
}

/// Parse a liked-song id list (`likelist` / `/api/song/like/get`).
///
/// Accepts `{ids:[...]}`, `{data:{ids:[...]}}` and `{data:[...]}` (plus a
/// bare array). Elements may be JSON integers or decimal strings; non-positive
/// or unparsable entries are skipped, duplicates removed and the result sorted
/// ascending so the UI state is deterministic.
pub fn parse_liked_ids(body: &Value) -> Vec<i64> {
    let items = body
        .get("ids")
        .and_then(Value::as_array)
        .or_else(|| body.pointer("/data/ids").and_then(Value::as_array))
        .or_else(|| body.get("data").and_then(Value::as_array))
        .or_else(|| body.as_array());
    let mut ids: Vec<i64> = items
        .map(|values| {
            values
                .iter()
                .filter_map(|item| value_i64(Some(item)))
                .filter(|id| *id > 0)
                .collect()
        })
        .unwrap_or_default();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Parse `artist_album` response into a page of album summaries.
pub fn parse_artist_albums(body: &Value, limit: u32, offset: u32) -> Page<OnlineAlbumSummary> {
    let items: Vec<OnlineAlbumSummary> = body
        .get("hotAlbums")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_album_summary).collect())
        .unwrap_or_default();
    let total = value_u64(body.get("total")).or_else(|| value_u64(body.pointer("/artist/albumSize")));
    let more = body.get("more").and_then(Value::as_bool);
    let has_more = more.unwrap_or_else(|| {
        if total.is_some() {
            total_based_has_more(items.len(), total, limit, offset)
        } else {
            limit > 0 && items.len() as u32 >= limit
        }
    });
    build_page(items, total, limit, offset, has_more)
}
