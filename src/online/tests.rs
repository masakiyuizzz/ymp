//! Unit tests for the online provider module. No test touches the network:
//! responses are synthetic JSON fixtures and worker tests only exercise local
//! commands (auth state, validation, cleanup, shutdown).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use tempfile::tempdir;

use super::auth;
use super::cache::{self, CacheLayout, DownloadLayout, PartFile};
use super::client;
use super::parse;
use super::quality::{self, AudioLookup};
use super::*;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn set_mtime(path: &Path, time: SystemTime) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

fn days_ago(days: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(days * 24 * 3600)
}

fn test_paths(root: &Path) -> OnlinePaths {
    OnlinePaths {
        auth_path: root.join("state/providers/netease/auth.json"),
        cache_dir: root.join("cache"),
        download_dir: root.join("downloads"),
    }
}

fn local_settings(enabled: bool) -> OnlineSettings {
    OnlineSettings {
        enabled,
        quality: Quality::Exhigh,
        cache_max_mb: 64,
        cache_max_age_days: 30,
        download_transcode: DownloadTranscode::Original,
        timeout_secs: 2,
        clean_on_startup: false,
    }
}

/// Synthetic audio body with a real FLAC magic header (for validation tests).
fn flac_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len.max(4)];
    bytes[..4].copy_from_slice(b"fLaC");
    bytes
}

/// Synthetic audio body with a real MP3 frame-sync header.
fn mp3_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len.max(4)];
    bytes[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    bytes
}

fn collect_until_response(service: &OnlineService, wanted: u64, label: &str) -> Vec<Event> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {label} response");
        let event = service
            .recv_timeout(remaining)
            .unwrap_or_else(|err| panic!("recv failed while waiting for {label}: {err:?}"));
        let done = matches!(&event, Event::Response { request_id, .. } if *request_id == wanted);
        seen.push(event);
        if done {
            return seen;
        }
    }
}

fn response_of(events: &[Event], wanted: u64) -> &Result<Response, ProviderError> {
    events
        .iter()
        .find_map(|event| match event {
            Event::Response { request_id, result } if *request_id == wanted => Some(result),
            _ => None,
        })
        .expect("response missing")
}

// ---------------------------------------------------------------------------
// Quality / settings / types
// ---------------------------------------------------------------------------

#[test]
fn quality_tiers_cover_basics_and_specials() {
    assert_eq!(Quality::ALL.len(), 10);
    assert_eq!(Quality::BASIC.len(), 5);
    assert_eq!(BASIC_QUALITIES, Quality::BASIC);
    assert_eq!(
        BASIC_QUALITIES,
        [
            Quality::Standard,
            Quality::Higher,
            Quality::Exhigh,
            Quality::Lossless,
            Quality::Hires,
        ]
    );
    for (index, tier) in Quality::ALL.iter().enumerate() {
        assert_eq!(Quality::parse_from_str(tier.as_str()), Some(*tier));
        assert_eq!(
            Quality::parse_from_str(&format!("  {}  ", tier.as_str().to_uppercase())),
            Some(*tier)
        );
        assert_eq!(tier.as_api_level(), tier.as_str());
        assert_eq!(tier.rank() as usize, index);
        assert_eq!(tier.to_string(), tier.as_str());
        let json = serde_json::to_string(tier).unwrap();
        assert_eq!(json, format!("\"{}\"", tier.as_str()));
        let back: Quality = serde_json::from_str(&json).unwrap();
        assert_eq!(back, *tier);
    }
    assert!(Quality::parse_from_str("ultra").is_none());
    assert!(Quality::parse_from_str("").is_none());
    assert!(!Quality::Standard.is_special());
    assert!(Quality::Standard.is_base());
    for special in [
        Quality::Jyeffect,
        Quality::Vivid,
        Quality::Sky,
        Quality::Dolby,
        Quality::Jymaster,
    ] {
        assert!(special.is_special());
        assert!(!special.is_base());
    }
    assert!(Quality::Lossless.is_lower_than(Quality::Hires));
    assert!(Quality::Exhigh.is_lower_than(Quality::Lossless));
    assert!(!Quality::Lossless.is_lower_than(Quality::Lossless));
    assert!(!Quality::Hires.is_lower_than(Quality::Lossless));
    assert_eq!(Quality::default(), Quality::Hires);
    assert_eq!("lossless".parse::<Quality>().unwrap(), Quality::Lossless);
}

#[test]
fn default_settings_match_v003_defaults() {
    let settings = OnlineSettings::default();
    assert!(!settings.enabled);
    assert_eq!(settings.quality, Quality::Hires);
    assert_eq!(settings.cache_max_mb, 2048);
    assert_eq!(settings.cache_max_age_days, 30);
    assert_eq!(settings.download_transcode, DownloadTranscode::Original);
    assert_eq!(settings.timeout_secs, 15);
    assert!(settings.clean_on_startup);
    assert_eq!(settings.effective_timeout_secs(), 15);
    let mut zero = settings.clone();
    zero.timeout_secs = 0;
    assert_eq!(zero.effective_timeout_secs(), 1);
    assert_eq!(DownloadTranscode::parse_from_str("AAC"), Some(DownloadTranscode::Aac));
    assert_eq!(DownloadTranscode::default().as_str(), "original");
    assert_eq!(DownloadTranscode::Aac.as_str(), "aac");
}

#[test]
fn online_paths_follow_documented_layout() {
    let paths = OnlinePaths::from_home(Path::new("/Users/example"));
    assert_eq!(
        paths.auth_path,
        PathBuf::from("/Users/example/.config/ym/ymp/providers/netease/auth.json")
    );
    assert_eq!(paths.cache_dir, PathBuf::from("/Users/example/Music/ymp/cache"));
    assert_eq!(paths.download_dir, PathBuf::from("/Users/example/Music/ymp/downloads"));
    assert_eq!(paths.netease_cache_root(), PathBuf::from("/Users/example/Music/ymp/cache/netease"));
    assert_eq!(
        paths.netease_download_root(),
        PathBuf::from("/Users/example/Music/ymp/downloads/netease")
    );
    assert_eq!(
        paths.cache_tmp_dir(),
        PathBuf::from("/Users/example/Music/ymp/cache/netease/tmp")
    );

    // Config-root overrides follow the app path priority:
    // absolute YM_CONFIG_DIR > absolute $XDG_CONFIG_HOME/ym > $HOME/.config/ym.
    let home = Path::new("/Users/example");
    let xdg = Path::new("/xdg");
    let ym = Path::new("/custom/ym");
    let with_xdg = OnlinePaths::from_home_with_config_env(home, Some(xdg), None);
    assert_eq!(
        with_xdg.auth_path,
        PathBuf::from("/xdg/ym/ymp/providers/netease/auth.json")
    );
    assert_eq!(with_xdg.cache_dir, PathBuf::from("/Users/example/Music/ymp/cache"));
    assert_eq!(
        with_xdg.download_dir,
        PathBuf::from("/Users/example/Music/ymp/downloads")
    );
    let with_ym = OnlinePaths::from_home_with_config_env(home, Some(xdg), Some(ym));
    assert_eq!(
        with_ym.auth_path,
        PathBuf::from("/custom/ym/ymp/providers/netease/auth.json")
    );
    // Relative overrides are ignored, exactly like the app config paths.
    let with_relative = OnlinePaths::from_home_with_config_env(
        home,
        Some(Path::new("relative-xdg")),
        Some(Path::new("relative-ym")),
    );
    assert_eq!(
        with_relative.auth_path,
        PathBuf::from("/Users/example/.config/ym/ymp/providers/netease/auth.json")
    );
}

// ---------------------------------------------------------------------------
// Redaction / error mapping
// ---------------------------------------------------------------------------

#[test]
fn redact_url_hides_query_userinfo_and_fragment() {
    assert_eq!(
        parse::redact_url("https://m7.music.126.net/2026/abc.flac?auth=SECRET&token=XYZ"),
        "https://m7.music.126.net/2026/abc.flac?[redacted]"
    );
    assert_eq!(
        parse::redact_url("https://user:pass@m8.music.126.net/x.mp3#frag"),
        "https://m8.music.126.net/x.mp3?[redacted]"
    );
    assert_eq!(
        parse::redact_url("http://m7.music.126.net/song.mp3"),
        "http://m7.music.126.net/song.mp3"
    );
    assert_eq!(parse::redact_url(""), "");
    assert_eq!(parse::redact_url("not a url"), "[redacted-url]");
}

#[test]
fn remote_message_sanitization_strips_urls_and_controls() {
    let cleaned = parse::sanitize_remote_message(
        "播放失败 https://m7.music.126.net/a.mp3?auth=TOPSECRET\nsecond line ignored",
    );
    assert!(!cleaned.contains("TOPSECRET"));
    assert!(!cleaned.contains("second line"));
    assert!(cleaned.contains("[url]"));
    assert!(cleaned.starts_with("播放失败"));

    let long = "x".repeat(400);
    let truncated = parse::sanitize_remote_message(&long);
    assert!(truncated.chars().count() <= 161);

    let chinese_url = "请访问https://example.com/a?b=secret，然后重试";
    let cleaned = parse::sanitize_remote_message(chinese_url);
    assert!(!cleaned.contains("secret"));
    assert!(cleaned.contains("[url]"));
    assert!(cleaned.ends_with("然后重试"));
}

#[test]
fn provider_error_display_and_codes_never_leak_secrets() {
    let err = ProviderError::EmptyUrl {
        track_id: 42,
        requested: Quality::Hires,
        reason: AudioUnavailableReason::VipRequired,
    };
    let text = err.to_string();
    assert!(text.contains("track 42"));
    assert!(text.contains("hires"));
    assert!(text.contains("VIP"));
    assert_eq!(err.code(), "empty_url");
    assert!(!err.is_retryable());
    assert!(!err.needs_login());

    assert_eq!(ProviderError::NotEnabled.code(), "not_enabled");
    assert_eq!(ProviderError::LoginExpired.code(), "login_expired");
    assert!(ProviderError::LoginExpired.needs_login());
    assert!(ProviderError::Timeout.is_retryable());
    assert!(ProviderError::Offline.is_retryable());
    assert!(ProviderError::RateLimited { retry_after_ms: None }.is_retryable());
    assert!(!ProviderError::NotImplemented { feature: "AAC transcoding" }.is_retryable());

    let rejected = ProviderError::LoginRejected {
        code: Some(503),
        reason: parse::sanitize_remote_message(
            "bad request https://music.163.com/x?token=COOKIESECRET MUSIC_U=LEAK",
        ),
    };
    let text = format!("{rejected} {rejected:?}");
    assert!(!text.contains("COOKIESECRET"));
    // The sanitizer removes URL query strings; the URL itself becomes [url].
    assert!(!text.contains("https://"));
}

#[test]
fn error_code_mapping_is_structured() {
    assert_eq!(
        parse::map_login_code(502, "账号或密码错误"),
        ProviderError::BadCredentials { code: Some(502) }
    );
    match parse::map_login_code(503, "验证码错误") {
        ProviderError::LoginRejected { code: Some(503), reason } => assert!(reason.contains("验证码")),
        other => panic!("unexpected: {other:?}"),
    }
    match parse::map_login_code(501, "") {
        ProviderError::LoginRejected { code: Some(501), .. } => {}
        other => panic!("unexpected: {other:?}"),
    }
    assert_eq!(parse::map_business_code(301, ""), ProviderError::NotAuthenticated);
    assert!(matches!(
        parse::map_business_code(503, ""),
        ProviderError::RateLimited { .. }
    ));
    assert!(matches!(
        parse::map_business_code(400, "bad"),
        ProviderError::InvalidInput { .. }
    ));
    assert!(matches!(
        parse::map_business_code(250, "weird"),
        ProviderError::ProtocolError { code: Some(250), .. }
    ));
    assert_eq!(
        parse::map_ncm_error(cria::NcmError::Timeout {
            timeout: Duration::from_secs(1)
        }),
        ProviderError::Timeout
    );
    assert_eq!(
        parse::map_ncm_error(cria::NcmError::AuthRequired("x".into())),
        ProviderError::NotAuthenticated
    );
    assert!(matches!(
        parse::map_ncm_error(cria::NcmError::RateLimited("x".into())),
        ProviderError::RateLimited { .. }
    ));
    assert!(matches!(
        parse::map_ncm_error(cria::NcmError::InvalidParam("x".into())),
        ProviderError::InvalidInput { .. }
    ));
    assert!(matches!(
        parse::map_ncm_error(cria::NcmError::Api { code: 42, msg: "m".into() }),
        ProviderError::ProtocolError { code: Some(42), .. }
    ));
    let json_err = serde_json::from_str::<i64>("not-json").unwrap_err();
    assert!(matches!(
        parse::map_ncm_error(cria::NcmError::Json(json_err)),
        ProviderError::ProtocolError { code: None, .. }
    ));
}

// ---------------------------------------------------------------------------
// Auth / account / VIP parsing
// ---------------------------------------------------------------------------

#[test]
fn account_extraction_handles_login_shapes() {
    let nested = json!({
        "data": {
            "code": 200,
            "account": {"id": 1001, "userName": "fallback@example.com"},
            "profile": {
                "userId": 1001,
                "nickname": "Yui",
                "avatarUrl": "https://p1.music.126.net/avatar.jpg"
            }
        }
    });
    let account = parse::extract_account(&nested).unwrap();
    assert_eq!(account.uid, Some(1001));
    assert_eq!(account.nickname.as_deref(), Some("Yui"));
    assert_eq!(
        account.avatar_url.as_deref(),
        Some("https://p1.music.126.net/avatar.jpg")
    );

    let top = json!({
        "account": {"id": 7, "userName": "fallback"},
        "profile": {"userId": 7, "nickname": "Seven"}
    });
    let account = parse::extract_account(&top).unwrap();
    assert_eq!(account.uid, Some(7));
    assert_eq!(account.nickname.as_deref(), Some("Seven"));

    let account_only = json!({"account": {"id": 9, "userName": "acc"}});
    let account = parse::extract_account(&account_only).unwrap();
    assert_eq!(account.uid, Some(9));
    assert_eq!(account.nickname.as_deref(), Some("acc"));

    assert!(parse::extract_account(&json!({"data": {"code": 200, "account": null, "profile": null}})).is_none());
    assert!(parse::extract_account(&json!({})).is_none());
}

#[test]
fn vip_hint_parses_v2_and_fallback_shapes() {
    let v2 = json!({
        "code": 200,
        "data": {
            "redVipLevel": 11,
            "redplusLevel": 0,
            "vipCode": 100,
            "isSign": true,
            "expireTime": 111,
            "musicPackage": {"vipCode": 100, "isSign": true, "expireTime": 1700000000000i64},
            "associator": {"vipCode": 0, "isSign": false, "expireTime": 0}
        }
    });
    let hint = parse::parse_vip_hint(&v2);
    assert_eq!(hint.red_vip_level, Some(11));
    assert_eq!(hint.redplus_level, Some(0));
    assert_eq!(hint.vip_code, Some(100));
    assert_eq!(hint.is_sign, Some(true));
    assert_eq!(hint.expire_time_ms, Some(111));
    assert_eq!(hint.music_package_vip_code, Some(100));
    assert_eq!(hint.music_package_is_sign, Some(true));
    assert_eq!(hint.music_package_expire_time_ms, Some(1700000000000));
    assert_eq!(hint.associator_vip_code, Some(0));
    assert_eq!(hint.associator_is_sign, Some(false));
    assert!(hint.active_hint);
    assert_eq!(hint.latest_expire_ms(), Some(1700000000000));
    assert!(!hint.is_empty());

    // Older `vip_info` shape: fields at the top level.
    let v1 = json!({
        "code": 200,
        "redVipLevel": 7,
        "musicPackage": {"vipCode": 100, "isSign": false, "expireTime": 123},
        "associator": {"vipCode": 0, "isSign": false, "expireTime": 0}
    });
    let hint = parse::parse_vip_hint(&v1);
    assert_eq!(hint.red_vip_level, Some(7));
    assert_eq!(hint.vip_code, Some(100));
    assert_eq!(hint.is_sign, Some(false));
    assert_eq!(hint.expire_time_ms, Some(123));
    assert_eq!(hint.associator_vip_code, Some(0));
    assert!(hint.active_hint);

    let inactive = json!({
        "data": {"redVipLevel": 0, "musicPackage": {"vipCode": 0, "isSign": false}, "associator": {"vipCode": 0, "isSign": false}}
    });
    assert!(!parse::parse_vip_hint(&inactive).active_hint);

    let empty = parse::parse_vip_hint(&json!({"data": {}}));
    assert!(empty.is_empty());
    assert!(!empty.active_hint);
}

#[test]
fn cookie_helpers_validate_and_normalize() {
    assert!(parse::cookie_has_login("MUSIC_U=abc; __csrf=1"));
    assert!(parse::cookie_has_login("MUSIC_A=zz; MUSIC_U=abc"));
    // MUSIC_A is the anonymous visitor token, never a signed-in session.
    assert!(!parse::cookie_has_login("a=1; MUSIC_A=zz"));
    assert!(!parse::cookie_has_login("MUSIC_A=zz; __csrf=1"));
    assert!(!parse::cookie_has_login("MUSIC_U=; __csrf=1"));
    assert!(!parse::cookie_has_login("__csrf=1"));
    assert!(!parse::cookie_has_login(""));

    assert_eq!(
        parse::sanitize_cookie_input(" Cookie: MUSIC_U=abc ;  __csrf=1 ").unwrap(),
        "MUSIC_U=abc; __csrf=1"
    );
    assert_eq!(parse::sanitize_cookie_input("a=1;b=2").unwrap(), "a=1; b=2");

    for bad in ["", "   ", "MUSIC_U=abc\nMUSIC_A=def", "no-equals"] {
        let err = parse::sanitize_cookie_input(bad).unwrap_err();
        assert!(matches!(err, ProviderError::InvalidInput { field: "cookie", .. }));
    }
    let err = parse::sanitize_cookie_input("MUSIC_U=super-secret-value\nnext");
    let text = err.unwrap_err().to_string();
    assert!(!text.contains("super-secret-value"));
}

#[test]
fn qr_state_codes_map_to_states() {
    assert_eq!(parse::parse_qr_state(800), QrPollState::Expired);
    assert_eq!(parse::parse_qr_state(801), QrPollState::WaitingScan);
    assert_eq!(parse::parse_qr_state(802), QrPollState::WaitingConfirm);
    assert_eq!(parse::parse_qr_state(803), QrPollState::Authorized);
    assert_eq!(parse::parse_qr_state(999), QrPollState::Unknown(999));
    for state in [
        QrPollState::Expired,
        QrPollState::WaitingScan,
        QrPollState::WaitingConfirm,
        QrPollState::Authorized,
    ] {
        assert_eq!(parse::parse_qr_state(state.code()), state);
    }
}

// ---------------------------------------------------------------------------
// Lyrics
// ---------------------------------------------------------------------------

#[test]
fn lyric_payload_parsing_tolerates_shapes_and_missing_fields() {
    let body = json!({
        "code": 200,
        "lrc": {"version": 1, "lyric": "[00:01.00]hello"},
        "yrc": {"version": 1, "lyric": "[1000,500](0,500,0)hello"},
        "tlyric": {"lyric": "[00:01.00]你好"},
        "ytlrc": {"lyric": "[1000,500](0,500,0)你好"},
        "romalrc": {"lyric": "ignored"}
    });
    let payload = parse::parse_lyric_payload(&body);
    assert_eq!(payload.lrc.as_deref(), Some("[00:01.00]hello"));
    assert_eq!(payload.yrc.as_deref(), Some("[1000,500](0,500,0)hello"));
    assert_eq!(payload.tlyric.as_deref(), Some("[00:01.00]你好"));
    assert_eq!(payload.ytlrc.as_deref(), Some("[1000,500](0,500,0)你好"));
    assert!(!payload.is_empty());
    assert!(payload.has_word_lyrics());
    assert_eq!(payload.sidecar_text(), Some("[00:01.00]hello"));

    let strings = json!({"yrc": "[1000,500](0,500,0)hi", "lrc": "", "tlyric": null});
    let payload = parse::parse_lyric_payload(&strings);
    assert_eq!(payload.lrc, None);
    assert_eq!(payload.yrc.as_deref(), Some("[1000,500](0,500,0)hi"));
    assert_eq!(payload.tlyric, None);
    assert_eq!(payload.sidecar_text(), Some("[1000,500](0,500,0)hi"));

    let empty = parse::parse_lyric_payload(&json!({"code": 200}));
    assert!(empty.is_empty());
    assert!(!empty.has_word_lyrics());
    assert_eq!(empty.sidecar_text(), None);
}

// ---------------------------------------------------------------------------
// Catalog parsing
// ---------------------------------------------------------------------------

fn song_fixture(id: i64, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "ar": [
            {"id": 11, "name": "Artist A", "picUrl": "https://p1.music.126.net/a.jpg"},
            {"id": 12, "name": "Artist B"}
        ],
        "al": {"id": 21, "name": "Album X", "picUrl": "https://p1.music.126.net/cover.jpg"},
        "dt": 245000,
        "no": 3,
        "cd": 1,
        "pop": 98,
        "fee": 1,
        "alia": ["Alias One"],
        "publishTime": 1600000000000i64
    })
}

#[test]
fn catalog_search_songs_parses_fields_and_paging() {
    let body = json!({
        "code": 200,
        "result": {
            "songCount": 42,
            "songs": [
                song_fixture(100, "First Song"),
                {"name": "Missing id"},
                {"id": 101, "name": "Second", "ar": [], "al": {"id": 0, "name": ""}}
            ]
        }
    });
    let page = parse::parse_search_songs(&body, 20, 0);
    assert_eq!(page.total, Some(42));
    assert_eq!(page.limit, 20);
    assert_eq!(page.offset, 0);
    assert!(page.has_more);
    assert_eq!(page.items.len(), 2);
    let first = &page.items[0];
    assert_eq!(first.id, 100);
    assert_eq!(first.title, "First Song");
    assert_eq!(first.artist_names(), vec!["Artist A", "Artist B"]);
    assert_eq!(first.artist_display(), "Artist A / Artist B");
    assert_eq!(first.album.as_ref().unwrap().id, 21);
    assert_eq!(first.album_display(), "Album X");
    assert_eq!(first.duration_ms, 245_000);
    assert_eq!(
        first.cover_url.as_deref(),
        Some("https://p1.music.126.net/cover.jpg")
    );
    assert_eq!(first.track_no, Some(3));
    assert_eq!(first.disc_no, Some(1));
    assert_eq!(first.play_count, Some(98));
    assert_eq!(first.fee, Some(1));
    assert_eq!(first.alias, vec!["Alias One"]);
    assert_eq!(first.publish_time_ms, Some(1_600_000_000_000));

    let second = &page.items[1];
    assert_eq!(second.artist_display(), "Unknown Artist");
    assert_eq!(second.album_display(), "Unknown Album");
    assert!(second.album.is_none());

    let last = parse::parse_search_songs(&body, 20, 40);
    assert!(!last.has_more);

    let missing = parse::parse_search_songs(&json!({"code": 200}), 20, 0);
    assert!(missing.items.is_empty());
    assert_eq!(missing.total, None);
    assert!(!missing.has_more);
}

#[test]
fn catalog_search_albums_artists_playlists() {
    let albums = json!({
        "result": {
            "albumCount": 2,
            "albums": [{
                "id": 300, "name": "Album X", "picUrl": "https://p1.music.126.net/al.jpg",
                "artist": {"id": 11, "name": "Artist A"}, "size": 10, "publishTime": 1600000000000i64
            }]
        }
    });
    let page = parse::parse_search_albums(&albums, 30, 0);
    assert_eq!(page.total, Some(2));
    assert!(page.has_more);
    let album = &page.items[0];
    assert_eq!(album.id, 300);
    assert_eq!(album.name, "Album X");
    assert_eq!(album.artist_names, vec!["Artist A"]);
    assert_eq!(album.track_count, Some(10));
    assert_eq!(album.cover_url.as_deref(), Some("https://p1.music.126.net/al.jpg"));

    let artists = json!({
        "result": {
            "artistCount": 1,
            "artists": [{"id": 11, "name": "Artist A", "img1v1Url": "https://p1.music.126.net/ar.jpg", "albumSize": 4, "musicSize": 55}]
        }
    });
    let page = parse::parse_search_artists(&artists, 30, 0);
    assert_eq!(page.total, Some(1));
    assert!(!page.has_more);
    assert_eq!(page.items[0].album_count, Some(4));
    assert_eq!(page.items[0].song_count, Some(55));
    assert_eq!(
        page.items[0].avatar_url.as_deref(),
        Some("https://p1.music.126.net/ar.jpg")
    );

    let playlists = json!({
        "result": {
            "playlistCount": 5,
            "playlists": [{
                "id": 400, "name": "My List", "coverImgUrl": "https://p1.music.126.net/pl.jpg",
                "creator": {"userId": 77, "nickname": "Maker"}, "trackCount": 12, "playCount": 1234,
                "subscribed": false, "description": "desc", "updateTime": 1700000000000i64
            }]
        }
    });
    let page = parse::parse_search_playlists(&playlists, 30, 0);
    assert_eq!(page.total, Some(5));
    let playlist = &page.items[0];
    assert_eq!(playlist.id, 400);
    assert_eq!(playlist.creator.as_deref(), Some("Maker"));
    assert_eq!(playlist.creator_id, Some(77));
    assert_eq!(playlist.track_count, 12);
    assert_eq!(playlist.play_count, Some(1234));
    assert_eq!(playlist.subscribed, Some(false));
    assert_eq!(playlist.description.as_deref(), Some("desc"));
    assert_eq!(playlist.updated_at_ms, Some(1_700_000_000_000));
}

#[test]
fn catalog_user_playlists_and_playlist_detail() {
    let body = json!({
        "code": 200,
        "more": true,
        "playlist": [
            {"id": 400, "name": "Created", "trackCount": 2, "creator": {"userId": 5, "nickname": "me"}, "subscribed": false},
            {"id": 401, "name": "Collected", "trackCount": 9, "subscribed": true}
        ]
    });
    let page = parse::parse_user_playlists(&body, 30, 0);
    assert_eq!(page.items.len(), 2);
    assert!(page.has_more);
    assert_eq!(page.items[1].subscribed, Some(true));

    let detail_body = json!({
        "code": 200,
        "playlist": {
            "id": 400,
            "name": "Created",
            "coverImgUrl": "https://p1.music.126.net/cover.jpg",
            "trackCount": 3,
            "creator": {"userId": 5, "nickname": "me"},
            "tracks": [song_fixture(100, "First Song")],
            "trackIds": [{"id": 100}, {"id": "101"}, {"id": 102}]
        }
    });
    let detail = parse::parse_playlist_detail(&detail_body);
    assert_eq!(detail.playlist.id, 400);
    assert_eq!(detail.playlist.track_count, 3);
    assert_eq!(detail.tracks.len(), 1);
    assert_eq!(detail.track_ids, vec![100, 101, 102]);

    let empty = parse::parse_playlist_detail(&json!({"code": 200}));
    assert_eq!(empty.playlist.id, 0);
    assert!(empty.track_ids.is_empty());

    let page_body = json!({"code": 200, "songs": [song_fixture(101, "Second")], "privileges": []});
    let songs = parse::parse_songs_list(&page_body);
    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].id, 101);
}

#[test]
fn catalog_album_and_artist_parsing() {
    let album_body = json!({
        "code": 200,
        "album": {
            "id": 300, "name": "Album X", "picUrl": "https://p1.music.126.net/al.jpg",
            "artist": {"id": 11, "name": "Artist A", "picUrl": "https://p1.music.126.net/a.jpg"},
            "publishTime": 1600000000000i64, "description": "album desc", "size": 2
        },
        "songs": [
            {"id": 501, "name": "Track One", "ar": [], "dt": 1000, "no": 1, "cd": 1},
            {"id": 502, "name": "Track Two", "ar": [{"id": 11, "name": "Artist A"}], "dt": 2000, "no": 2, "cd": 1}
        ]
    });
    let album = parse::parse_album(&album_body);
    assert_eq!(album.id, 300);
    assert_eq!(album.name, "Album X");
    assert_eq!(album.artists.len(), 1);
    assert_eq!(album.artists[0].name, "Artist A");
    assert_eq!(album.track_count, 2);
    assert_eq!(album.description.as_deref(), Some("album desc"));
    assert_eq!(album.songs.len(), 2);
    assert_eq!(album.songs[0].album.as_ref().unwrap().id, 300);
    assert_eq!(album.songs[0].album.as_ref().unwrap().name, "Album X");
    assert_eq!(album.songs[0].cover_url.as_deref(), Some("https://p1.music.126.net/al.jpg"));
    assert_eq!(album.songs[0].artists[0].name, "Artist A");
    assert_eq!(album.songs[1].artists.len(), 1);
    assert!(parse::parse_album(&json!({"code": 200})).id == 0);

    let artist_body = json!({
        "code": 200,
        "artist": {
            "id": 11, "name": "Artist A", "picUrl": "https://p1.music.126.net/ar.jpg",
            "alias": ["A", "AA"], "briefDesc": "bio", "albumSize": 4, "musicSize": 55
        },
        "hotSongs": [song_fixture(100, "First Song")]
    });
    let detail = parse::parse_artist_detail(&artist_body);
    assert_eq!(detail.artist.id, 11);
    assert_eq!(detail.artist.name, "Artist A");
    assert_eq!(detail.alias, vec!["A", "AA"]);
    assert_eq!(detail.brief_desc.as_deref(), Some("bio"));
    assert_eq!(detail.album_count, Some(4));
    assert_eq!(detail.song_count, Some(55));
    assert_eq!(detail.hot_songs.len(), 1);
    assert_eq!(detail.hot_songs[0].id, 100);

    let artist_songs = json!({
        "code": 200, "total": 30, "more": true,
        "songs": [song_fixture(100, "First Song")]
    });
    let page = parse::parse_artist_songs(&artist_songs, 20, 0);
    assert_eq!(page.total, Some(30));
    assert!(page.has_more);
    assert_eq!(page.items.len(), 1);
    // Explicit `more` wins; without it the total drives `has_more`.
    let tail = parse::parse_artist_songs(&artist_songs, 20, 20);
    assert!(tail.has_more);
    let no_more = json!({"code": 200, "total": 21, "songs": [song_fixture(100, "First Song")]});
    assert!(!parse::parse_artist_songs(&no_more, 20, 20).has_more);

    let artist_albums = json!({
        "code": 200, "more": false,
        "artist": {"albumSize": 2},
        "hotAlbums": [
            {"id": 300, "name": "Album X", "picUrl": "https://p1.music.126.net/al.jpg", "artist": {"name": "Artist A"}, "size": 10},
            {"id": 301, "name": "Album Y", "picUrl": "https://p1.music.126.net/al2.jpg", "artists": [{"name": "Artist A"}], "size": 8}
        ]
    });
    let page = parse::parse_artist_albums(&artist_albums, 30, 0);
    assert_eq!(page.total, Some(2));
    assert!(!page.has_more);
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[1].name, "Album Y");
    assert_eq!(page.items[1].artist_names, vec!["Artist A"]);
}

// ---------------------------------------------------------------------------
// Audio URL quality parsing
// ---------------------------------------------------------------------------

#[test]
fn audio_body_parses_actual_level_and_downgrade() {
    let body = json!({
        "code": 200,
        "data": [{
            "id": 100,
            "url": "https://m7.music.126.net/2026/abc.flac?auth=TOPSECRET&uid=1",
            "type": "flac",
            "level": "lossless",
            "br": 999000,
            "size": 123456,
            "code": 200
        }]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&body, 100, Quality::Hires, AudioEndpoint::PlayV1).unwrap()
    else {
        panic!("expected a ready source");
    };
    assert_eq!(source.track_id, 100);
    assert_eq!(source.file_type, "flac");
    assert_eq!(source.level, "lossless");
    assert_eq!(source.actual_quality, Some(Quality::Lossless));
    assert_eq!(source.requested, Quality::Hires);
    assert_eq!(source.br, 999000);
    assert_eq!(source.size, 123456);
    assert!(source.downgraded);
    assert!(!source.trial);
    assert_eq!(source.endpoint, AudioEndpoint::PlayV1);
    let debug = format!("{source:?}");
    assert!(!debug.contains("TOPSECRET"));
    assert!(debug.contains("[redacted]"));
    assert_eq!(
        source.redacted_url(),
        "https://m7.music.126.net/2026/abc.flac?[redacted]"
    );

    // Same tier requested and returned: no downgrade.
    let same = quality::parse_audio_body(&body, 100, Quality::Lossless, AudioEndpoint::PlayV1).unwrap();
    let AudioLookup::Ready(source) = same else { panic!("ready") };
    assert!(!source.downgraded);

    // Requesting a higher special tier than returned is a downgrade too.
    let special = quality::parse_audio_body(&body, 100, Quality::Jymaster, AudioEndpoint::DownloadV1).unwrap();
    let AudioLookup::Ready(source) = special else { panic!("ready") };
    assert_eq!(source.endpoint, AudioEndpoint::DownloadV1);
    assert!(source.downgraded);

    // Object-shaped `data` (song_download_url_v1 variant).
    let object_body = json!({
        "code": 200,
        "data": {"url": "https://m8.music.126.net/x.mp3?auth=S", "type": "mp3", "level": "exhigh", "br": 320000, "size": 10}
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&object_body, 100, Quality::Exhigh, AudioEndpoint::PlayV1).unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(source.file_type, "mp3");
    assert_eq!(source.actual_quality, Some(Quality::Exhigh));
    assert!(!source.downgraded);

    // Preview clips are flagged.
    let trial_body = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/t.mp3", "type": "mp3", "level": "standard", "freeTrialInfo": {"start": 0, "end": 30}}]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&trial_body, 100, Quality::Standard, AudioEndpoint::PlayV1).unwrap()
    else {
        panic!("ready");
    };
    assert!(source.trial);
}

#[test]
fn audio_body_empty_urls_map_to_reasons() {
    let vip = json!({"code": 200, "data": [{"url": "", "code": 200, "fee": 1}]});
    assert_eq!(
        quality::parse_audio_body(&vip, 1, Quality::Exhigh, AudioEndpoint::PlayV1).unwrap(),
        AudioLookup::Unavailable(AudioUnavailableReason::VipRequired)
    );
    let fee8 = json!({"code": 200, "data": [{"url": null, "fee": 8}]});
    assert_eq!(
        quality::parse_audio_body(&fee8, 1, Quality::Hires, AudioEndpoint::PlayV1).unwrap(),
        AudioLookup::Unavailable(AudioUnavailableReason::VipRequired)
    );
    let copyright = json!({"code": 200, "data": [{"url": "", "fee": 4}]});
    assert_eq!(
        quality::parse_audio_body(&copyright, 1, Quality::Exhigh, AudioEndpoint::PlayV1).unwrap(),
        AudioLookup::Unavailable(AudioUnavailableReason::CopyrightRestricted)
    );
    let not_found = json!({"code": 200, "data": [{"url": "", "code": 404, "fee": 0}]});
    assert_eq!(
        quality::parse_audio_body(&not_found, 1, Quality::Exhigh, AudioEndpoint::PlayV1).unwrap(),
        AudioLookup::Unavailable(AudioUnavailableReason::CopyrightRestricted)
    );
    let unknown = json!({"code": 200, "data": [{"url": "", "fee": 0}]});
    assert_eq!(
        quality::parse_audio_body(&unknown, 1, Quality::Exhigh, AudioEndpoint::PlayV1).unwrap(),
        AudioLookup::Unavailable(AudioUnavailableReason::Unknown)
    );
    let missing = json!({"code": 200, "data": []});
    assert_eq!(
        quality::parse_audio_body(&missing, 1, Quality::Exhigh, AudioEndpoint::PlayV1).unwrap(),
        AudioLookup::Unavailable(AudioUnavailableReason::Unknown)
    );
    // Business auth error is a structured error, not an empty-url hint.
    assert_eq!(
        quality::parse_audio_body(&json!({"code": 301}), 1, Quality::Exhigh, AudioEndpoint::PlayV1),
        Err(ProviderError::NotAuthenticated)
    );
    assert!(matches!(
        quality::parse_audio_body(&json!({"code": 503}), 1, Quality::Exhigh, AudioEndpoint::PlayV1),
        Err(ProviderError::RateLimited { .. })
    ));
}

#[test]
fn audio_body_rejects_unknown_and_encrypted_types() {
    let encrypted = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/a.ncm?auth=x", "type": "ncm", "level": "jymaster"}]
    });
    assert_eq!(
        quality::parse_audio_body(&encrypted, 1, Quality::Jymaster, AudioEndpoint::PlayV1),
        Err(ProviderError::UnsupportedFormat { format: "ncm".to_string() })
    );
    let weird = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/a.xyz", "type": "xyz", "level": "exhigh"}]
    });
    assert_eq!(
        quality::parse_audio_body(&weird, 1, Quality::Exhigh, AudioEndpoint::PlayV1),
        Err(ProviderError::UnsupportedFormat { format: "xyz".to_string() })
    );
    // Missing type: inferred from a URL path extension when possible.
    let inferred = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/a.flac?auth=x", "level": "hires"}]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&inferred, 1, Quality::Hires, AudioEndpoint::PlayV1).unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(source.file_type, "flac");
    let no_type = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/blob", "level": "hires"}]
    });
    assert_eq!(
        quality::parse_audio_body(&no_type, 1, Quality::Hires, AudioEndpoint::PlayV1),
        Err(ProviderError::UnsupportedFormat { format: "unknown".to_string() })
    );
    let bad_url = json!({"code": 200, "data": [{"url": "ftp://example.com/a.mp3", "type": "mp3"}]});
    assert!(matches!(
        quality::parse_audio_body(&bad_url, 1, Quality::Exhigh, AudioEndpoint::PlayV1),
        Err(ProviderError::ProtocolError { .. })
    ));
    assert!(quality::is_encrypted_format_name("NCM"));
    assert!(quality::is_encrypted_format_name("mflac"));
    assert!(!quality::is_encrypted_format_name("flac"));
    assert_eq!(quality::normalize_file_type(" .FLAC ").unwrap(), "flac");
    assert_eq!(quality::normalize_file_type("m4a").unwrap(), "m4a");
}

#[test]
fn legacy_body_without_level_infers_tier_from_bitrate() {
    let body = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/legacy.mp3?auth=S", "type": "mp3", "br": 320000, "size": 0}]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&body, 7, Quality::Hires, AudioEndpoint::Legacy).unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(source.actual_quality, Some(Quality::Exhigh));
    assert_eq!(source.level, "exhigh");
    assert!(source.downgraded);

    // A FLAC-sized bitrate without a level string stays explicitly unknown:
    // it must not fall back to the requested tier, nor claim a downgrade.
    let flac = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/legacy.flac?auth=S", "type": "flac", "br": 900000}]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&flac, 7, Quality::Lossless, AudioEndpoint::Legacy).unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(source.actual_quality, None);
    assert!(!source.downgraded);
    assert_eq!(source.level, "unknown");
    assert_ne!(source.level, source.requested.as_str());

    // Missing level and missing/zero bitrate are unknown too.
    let unknown = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/legacy.mp3?auth=S", "type": "mp3", "br": 0}]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&unknown, 7, Quality::Hires, AudioEndpoint::Legacy).unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(source.actual_quality, None);
    assert_eq!(source.level, "unknown");
    assert!(!source.downgraded);

    // A reported level string is still kept verbatim (even an unrecognized one).
    let reported = json!({
        "code": 200,
        "data": [{"url": "https://m7.music.126.net/legacy.mp3?auth=S", "type": "mp3", "level": "future_tier", "br": 0}]
    });
    let AudioLookup::Ready(source) =
        quality::parse_audio_body(&reported, 7, Quality::Hires, AudioEndpoint::Legacy).unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(source.actual_quality, None);
    assert_eq!(source.level, "future_tier");
    assert!(!source.downgraded);
}

#[test]
fn unavailable_reason_refinement_and_choice() {
    assert_eq!(
        quality::refine_unavailable_reason(AudioUnavailableReason::Unknown, false),
        AudioUnavailableReason::LoginRequired
    );
    assert_eq!(
        quality::refine_unavailable_reason(AudioUnavailableReason::Unknown, true),
        AudioUnavailableReason::Unknown
    );
    assert_eq!(
        quality::refine_unavailable_reason(AudioUnavailableReason::VipRequired, false),
        AudioUnavailableReason::VipRequired
    );
    assert_eq!(
        quality::choose_reason(AudioUnavailableReason::LoginRequired, AudioUnavailableReason::VipRequired),
        AudioUnavailableReason::VipRequired
    );
    assert_eq!(
        quality::choose_reason(AudioUnavailableReason::VipRequired, AudioUnavailableReason::Unknown),
        AudioUnavailableReason::VipRequired
    );
    assert_eq!(quality::infer_quality_from_br(0), None);
    assert_eq!(quality::infer_quality_from_br(128_000), Some(Quality::Standard));
    assert_eq!(quality::infer_quality_from_br(192_000), Some(Quality::Higher));
    assert_eq!(quality::infer_quality_from_br(320_000), Some(Quality::Exhigh));
    assert_eq!(quality::infer_quality_from_br(999_000), None);
    assert_eq!(quality::legacy_br_for(Quality::Standard), "128000");
    assert_eq!(quality::legacy_br_for(Quality::Higher), "192000");
    assert_eq!(quality::legacy_br_for(Quality::Exhigh), "320000");
    assert_eq!(quality::legacy_br_for(Quality::Lossless), "999000");
    assert_eq!(quality::legacy_br_for(Quality::Jymaster), "999000");
}

#[test]
fn netease_host_gating_and_cookie_scope() {
    assert!(client::is_netease_host("https://m7.music.126.net/a.mp3?x=1"));
    assert!(client::is_netease_host("https://p1.music.126.net/cover.jpg"));
    assert!(client::is_netease_host("http://126.net/a"));
    assert!(client::is_netease_host("https://music.163.com/x"));
    assert!(!client::is_netease_host("https://music.126.net.evil.example/a.mp3"));
    assert!(!client::is_netease_host("https://evil.example/a.mp3"));
    assert!(!client::is_netease_host("not a url"));

    // Session cookie is attached only over HTTPS to NetEase hosts.
    let session = Some("MUSIC_U=abc; __csrf=1".to_string());
    assert_eq!(
        client::media_cookie_for_url("https://m7.music.126.net/a.mp3?x=1", session.clone()),
        session
    );
    assert_eq!(
        client::media_cookie_for_url("https://music.163.com/x", session.clone()),
        session
    );
    assert_eq!(
        client::media_cookie_for_url("http://m7.music.126.net/a.mp3?x=1", session.clone()),
        None,
        "plain HTTP must never receive the session cookie"
    );
    assert_eq!(
        client::media_cookie_for_url("http://126.net/a", session.clone()),
        None
    );
    assert_eq!(
        client::media_cookie_for_url("https://evil.example/a.mp3", session.clone()),
        None
    );
    assert_eq!(
        client::media_cookie_for_url("https://music.126.net.evil.example/a.mp3", session.clone()),
        None
    );
    // Anonymous-only MUSIC_A token is not a session and is not attached.
    assert_eq!(
        client::media_cookie_for_url("https://m7.music.126.net/a.mp3", Some("MUSIC_A=anon".into())),
        None
    );
    assert_eq!(client::media_cookie_for_url("https://m7.music.126.net/a.mp3", None), None);
}

// ---------------------------------------------------------------------------
// Cache / downloads
// ---------------------------------------------------------------------------

#[test]
fn cache_layout_and_download_naming_rules() {
    let cache = CacheLayout::new(Path::new("/tmp/ymp-cache"));
    assert_eq!(cache.root(), Path::new("/tmp/ymp-cache/netease"));
    assert_eq!(cache.audio_dir(100), PathBuf::from("/tmp/ymp-cache/netease/audio/100"));
    assert_eq!(
        cache.audio_path(100, Quality::Hires, "flac"),
        PathBuf::from("/tmp/ymp-cache/netease/audio/100/hires.flac")
    );
    assert_eq!(
        cache.audio_meta_path(100),
        PathBuf::from("/tmp/ymp-cache/netease/audio/100/meta.json")
    );
    assert_eq!(
        cache.cover_path(100, "JPG"),
        PathBuf::from("/tmp/ymp-cache/netease/covers/100.jpg")
    );
    assert_eq!(
        cache.lyric_path(100),
        PathBuf::from("/tmp/ymp-cache/netease/lyrics/100.json")
    );
    assert_eq!(cache.tmp_dir(), PathBuf::from("/tmp/ymp-cache/netease/tmp"));
    assert_eq!(cache.legacy_tmp_dir(), Some(PathBuf::from("/tmp/ymp-cache/tmp")));

    assert_eq!(cache::sanitize_component("AC/DC", "Unknown Artist"), "AC_DC");
    assert_eq!(
        cache::sanitize_component("A:B*C?D\"E<F>G|H\\I", "fallback"),
        "A_B_C_D_E_F_G_H_I"
    );
    assert_eq!(cache::sanitize_component("  ..  ", "Unknown Album"), "Unknown Album");
    assert_eq!(cache::sanitize_component("", "Unknown Title"), "Unknown Title");
    assert_eq!(cache::sanitize_component("a\u{0}b\nc", "x"), "a_b_c");
    let long = "歌".repeat(150);
    assert_eq!(cache::sanitize_component(&long, "x").chars().count(), 100);

    let downloads = DownloadLayout::new(Path::new("/tmp/ymp-dl"));
    assert_eq!(downloads.root(), Path::new("/tmp/ymp-dl/netease"));
    assert_eq!(downloads.tmp_dir(), PathBuf::from("/tmp/ymp-dl/netease/.tmp"));
    assert_eq!(
        downloads.album_dir("AC/DC", "Back: In Black"),
        PathBuf::from("/tmp/ymp-dl/netease/AC_DC/Back_ In Black")
    );
    assert_eq!(
        downloads.album_dir("", ""),
        PathBuf::from("/tmp/ymp-dl/netease/Unknown Artist/Unknown Album")
    );
    assert_eq!(
        downloads.track_file_stem(Some(1), Some(3), "Song/Title"),
        "01-03 Song_Title"
    );
    assert_eq!(downloads.track_file_stem(None, None, ""), "01-00 Unknown Title");
    assert_eq!(
        downloads.track_path("Artist", "Album", Some(2), Some(10), "Title", "FLAC"),
        PathBuf::from("/tmp/ymp-dl/netease/Artist/Album/02-10 Title.flac")
    );
    assert_eq!(
        DownloadLayout::lyric_sidecar_path(Path::new("/d/01-03 Song.flac")),
        PathBuf::from("/d/01-03 Song.lrc")
    );
    assert_eq!(
        DownloadLayout::cover_sidecar_path(Path::new("/d"), "jpeg"),
        PathBuf::from("/d/cover.jpeg")
    );
}

#[test]
fn duplicate_track_names_get_numbered_suffixes() {
    let dir = tempdir().unwrap();
    let downloads = DownloadLayout::new(dir.path());
    let album_dir = downloads.album_dir("Artist", "Album");
    fs::create_dir_all(&album_dir).unwrap();
    let first = downloads.track_path("Artist", "Album", Some(1), Some(1), "Song", "mp3");
    assert!(first.ends_with("01-01 Song.mp3"));
    fs::write(&first, b"one").unwrap();
    let second = downloads.track_path("Artist", "Album", Some(1), Some(1), "Song", "mp3");
    assert!(second.ends_with("01-01 Song (2).mp3"));
    fs::write(&second, b"two").unwrap();
    let third = downloads.track_path("Artist", "Album", Some(1), Some(1), "Song", "mp3");
    assert!(third.ends_with("01-01 Song (3).mp3"));
}

#[test]
fn part_file_is_atomic_and_cleans_up_on_failure() {
    let dir = tempdir().unwrap();
    let tmp = dir.path().join("tmp");
    let final_path = dir.path().join("out/file.bin");

    // Success: temp file is renamed to the final path.
    let mut part = PartFile::create_in(&tmp).unwrap();
    let part_path = part.path().to_path_buf();
    assert!(part_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(&format!(".part.{}.{}", std::process::id(), "")));
    part.write_all(b"hello ").unwrap();
    part.write_all(b"world").unwrap();
    let written = part.finish(&final_path, Some(11)).unwrap();
    assert_eq!(written, 11);
    assert!(!part_path.exists());
    assert_eq!(fs::read(&final_path).unwrap(), b"hello world");

    // Dropping an unfinished part removes it and never creates the destination.
    let dest2 = dir.path().join("out/second.bin");
    {
        let mut part = PartFile::create_in(&tmp).unwrap();
        part.write_all(b"partial").unwrap();
    }
    assert!(!dest2.exists());
    let leftovers: Vec<_> = fs::read_dir(&tmp)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".part."))
        .collect();
    assert!(leftovers.is_empty());

    // Size mismatch: error, temp removed, destination untouched.
    let mut part = PartFile::create_in(&tmp).unwrap();
    part.write_all(b"abc").unwrap();
    let err = part.finish(&final_path, Some(10)).unwrap_err();
    assert!(matches!(err, ProviderError::Storage { .. }));
    assert_eq!(fs::read(&final_path).unwrap(), b"hello world");
    let leftovers: Vec<_> = fs::read_dir(&tmp)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".part."))
        .collect();
    assert!(leftovers.is_empty());

    // Empty files are refused.
    let part = PartFile::create_in(&tmp).unwrap();
    let err = part.finish(&dir.path().join("out/empty.bin"), None).unwrap_err();
    assert!(matches!(err, ProviderError::Storage { .. }));
    assert!(!dir.path().join("out/empty.bin").exists());

    // Explicit abandon removes the temp file.
    let mut part = PartFile::create_in(&tmp).unwrap();
    let path = part.path().to_path_buf();
    part.write_all(b"x").unwrap();
    part.abandon();
    assert!(!path.exists());
}

fn sample_source(requested: Quality) -> AudioSource {
    let body = json!({
        "code": 200,
        "data": [{
            "url": "https://m7.music.126.net/2026/abc.flac?auth=SECRET",
            "type": "flac", "level": "lossless", "br": 999000, "size": 1234
        }]
    });
    match quality::parse_audio_body(&body, 100, requested, AudioEndpoint::PlayV1).unwrap() {
        AudioLookup::Ready(source) => source,
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn cache_meta_lookup_roundtrip_never_stores_signed_url() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    let source = sample_source(Quality::Hires);
    let audio_path = cache.audio_path(100, Quality::Hires, &source.file_type);
    // Real FLAC magic header + padding, matching the advertised 1234 bytes.
    cache::write_atomic(&audio_path, &flac_bytes(1234), None).unwrap();
    let track = OnlineTrack {
        id: 100,
        title: "First Song".to_string(),
        artists: vec![OnlineArtist { id: 1, name: "A".into(), avatar_url: None }],
        album: Some(OnlineAlbumRef { id: 2, name: "X".into(), cover_url: None }),
        duration_ms: 1000,
        cover_url: Some("https://p1.music.126.net/c.jpg".into()),
        track_no: Some(1),
        disc_no: Some(1),
        play_count: None,
        fee: None,
        alias: vec![],
        publish_time_ms: None,
    };
    let meta = cache::build_audio_meta(100, &source, Some(track));
    cache::write_audio_meta(&cache, &meta).unwrap();

    let meta_raw = fs::read_to_string(cache.audio_meta_path(100)).unwrap();
    assert!(!meta_raw.contains("SECRET"));
    assert!(!meta_raw.contains("http://"));
    assert!(!meta_raw.contains("https://m7"));
    assert!(meta_raw.contains("https://p1.music.126.net/c.jpg"));
    assert!(!meta_raw.to_lowercase().contains("cookie"));

    // No stray temp files remain.
    let tmp_entries = fs::read_dir(cache.tmp_dir()).map(|it| it.count()).unwrap_or(0);
    assert_eq!(tmp_entries, 0);

    let hit = cache::lookup_audio(&cache, 100, Quality::Hires).unwrap();
    assert!(hit.cache_hit);
    assert_eq!(hit.requested, Quality::Hires);
    assert_eq!(hit.file_type, "flac");
    assert_eq!(hit.actual_quality, Some(Quality::Lossless));
    assert_eq!(hit.level, "lossless");
    assert!(hit.downgraded);
    assert_eq!(hit.size, 1234);
    assert_eq!(hit.path, audio_path);

    // Other requested qualities miss.
    assert!(cache::lookup_audio(&cache, 100, Quality::Lossless).is_none());
    assert!(cache::lookup_audio(&cache, 999, Quality::Hires).is_none());

    // Missing metadata falls back to scanning <quality>.<ext>.
    fs::remove_file(cache.audio_meta_path(100)).unwrap();
    let fallback = cache::lookup_audio(&cache, 100, Quality::Hires).unwrap();
    assert!(fallback.cache_hit);
    assert_eq!(fallback.file_type, "flac");
    assert_eq!(fallback.path, audio_path);

    // Truncated/empty files are ignored.
    fs::write(&audio_path, b"").unwrap();
    assert!(cache::lookup_audio(&cache, 100, Quality::Hires).is_none());
}

#[test]
fn lyric_cache_roundtrip_and_cover_store() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    assert!(cache::load_cached_lyrics(&cache, 100).is_none());
    let payload = LyricPayload {
        lrc: Some("[00:01.00]hi".into()),
        yrc: Some("[1000,500](0,500,0)hi".into()),
        tlyric: Some("[00:01.00]你好".into()),
        ytlrc: None,
    };
    cache::write_cached_lyrics(&cache, 100, &payload).unwrap();
    assert_eq!(cache::load_cached_lyrics(&cache, 100), Some(payload.clone()));
    let raw: Value = serde_json::from_str(&fs::read_to_string(cache.lyric_path(100)).unwrap()).unwrap();
    assert_eq!(raw["version"], 1);
    assert_eq!(raw["track_id"], 100);
    assert!(raw["fetched_at_ms"].as_i64().unwrap() > 0);
    assert_eq!(raw["payload"]["lrc"], "[00:01.00]hi");
    // Wrong version is treated as a miss.
    let mut broken = raw.clone();
    broken["version"] = json!(99);
    fs::write(cache.lyric_path(100), broken.to_string()).unwrap();
    assert!(cache::load_cached_lyrics(&cache, 100).is_none());

    // Cover storage + sniffing + cache lookup.
    let jpeg = b"\xFF\xD8\xFF\xE0rest-of-jpeg";
    assert_eq!(cache::sniff_image_ext(jpeg), Some("jpg"));
    assert_eq!(cache::sniff_image_ext(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
    assert_eq!(cache::sniff_image_ext(b"GIF89a"), Some("gif"));
    assert_eq!(cache::sniff_image_ext(b"RIFFxxxxWEBP"), Some("webp"));
    assert_eq!(cache::sniff_image_ext(b"not an image"), None);
    let (path, size) = cache::store_cover(&cache, 100, "jpg", jpeg).unwrap();
    assert_eq!(path, cache.cover_path(100, "jpg"));
    assert_eq!(size, jpeg.len() as u64);
    let (found_path, found_ext) = cache.find_cover(100).unwrap();
    assert_eq!(found_path, path);
    assert_eq!(found_ext, "jpg");
    assert_eq!(cache.find_cover(999), None);
    assert!(matches!(
        cache::store_cover(&cache, 100, "jpg", b""),
        Err(ProviderError::Storage { .. })
    ));
}

#[test]
fn orphan_part_detection_uses_pid_liveness() {
    assert_eq!(cache::part_file_pid(".part.123.abc"), Some(123));
    assert_eq!(cache::part_file_pid("other"), None);
    let now = SystemTime::now();
    let live = format!(".part.{}.abc", std::process::id());
    assert!(!cache::is_orphan_part(&live, None, now));
    // A pid far above any realistic maximum is not alive on Unix.
    assert!(cache::is_orphan_part(".part.3000000.abc", None, now));
    // Unparseable pid: only removed when older than one hour.
    assert!(!cache::is_orphan_part(".part.abc", Some(now), now));
    assert!(cache::is_orphan_part(
        ".part.abc",
        Some(now - Duration::from_secs(7200)),
        now
    ));
    assert!(!cache::is_orphan_part("meta.json", None, now));
}

#[test]
fn cleanup_evicts_by_age_and_removes_orphan_parts() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    let old = days_ago(40);

    // Track 1: old audio + meta.
    let p1 = cache.audio_path(1, Quality::Exhigh, "mp3");
    cache::write_atomic(&p1, &vec![1u8; 100], None).unwrap();
    cache::write_atomic(&cache.audio_meta_path(1), b"{}", None).unwrap();
    set_mtime(&p1, old);
    // Track 2: fresh audio.
    let p2 = cache.audio_path(2, Quality::Exhigh, "mp3");
    cache::write_atomic(&p2, &vec![2u8; 200], None).unwrap();
    // Covers and lyrics: old 1, fresh 2.
    let c1 = cache.cover_path(1, "jpg");
    cache::write_atomic(&c1, b"old-cover", None).unwrap();
    set_mtime(&c1, old);
    let c2 = cache.cover_path(2, "jpg");
    cache::write_atomic(&c2, b"new-cover", None).unwrap();
    cache::write_cached_lyrics(&cache, 1, &LyricPayload::default()).unwrap();
    set_mtime(&cache.lyric_path(1), old);
    cache::write_cached_lyrics(&cache, 2, &LyricPayload::default()).unwrap();
    // Orphan part (dead pid) and live part (current pid).
    let orphan = cache.tmp_dir().join(".part.3000000.dead");
    cache::write_atomic(&orphan, b"dead-part", None).unwrap();
    let live = cache.tmp_dir().join(format!(".part.{}.live", std::process::id()));
    cache::write_atomic(&live, b"live-part", None).unwrap();

    let settings = OnlineSettings {
        cache_max_mb: 1024,
        cache_max_age_days: 30,
        ..OnlineSettings::default()
    };
    let report = cache::cleanup_cache(&cache, &settings, &HashSet::new(), SystemTime::now()).unwrap();

    assert!(!p1.exists());
    assert!(!cache.audio_meta_path(1).exists());
    assert!(!cache.audio_dir(1).exists(), "empty track dir should be pruned");
    assert!(!c1.exists());
    assert!(!cache.lyric_path(1).exists());
    assert!(!orphan.exists());
    assert!(p2.exists());
    assert!(c2.exists());
    assert!(cache.lyric_path(2).exists());
    assert!(live.exists(), "live .part must not be removed");
    assert_eq!(report.removed_files, 5);
    assert!(report.removed_bytes > 0);
    assert_eq!(report.skipped_active_files, 1);
    assert_eq!(report.remaining_bytes, cache::cache_usage_bytes(&cache));
}

#[test]
fn cleanup_evicts_oldest_by_size_but_keeps_protected() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    let size = 600 * 1024usize;
    let mut paths = Vec::new();
    for (track_id, age_secs) in [(12i64, 3000u64), (10, 2000), (11, 1000)] {
        let path = cache.audio_path(track_id, Quality::Exhigh, "mp3");
        cache::write_atomic(&path, &vec![0u8; size], None).unwrap();
        set_mtime(&path, SystemTime::now() - Duration::from_secs(age_secs));
        paths.push((track_id, path));
    }
    let settings = OnlineSettings {
        cache_max_mb: 1,
        cache_max_age_days: 0,
        ..OnlineSettings::default()
    };
    let protected: HashSet<i64> = [12].into_iter().collect();
    let report = cache::cleanup_cache(&cache, &settings, &protected, SystemTime::now()).unwrap();

    let exists = |track_id: i64| -> bool { paths.iter().find(|(id, _)| *id == track_id).unwrap().1.exists() };
    assert!(exists(12), "protected track must survive even when oldest");
    assert!(!exists(10), "second oldest unprotected track evicted first");
    assert!(!exists(11), "budget still exceeded, newest unprotected evicted too");
    assert!(report.skipped_active_files >= 1);
    assert!(report.remaining_bytes <= 1024 * 1024);
    assert!(report.remaining_bytes >= size as u64);
    assert!(report.removed_files >= 2);
}

#[test]
fn clear_cache_spares_downloads_and_active_tracks() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());
    let cache = CacheLayout::new(&paths.cache_dir);
    let downloads = DownloadLayout::new(&paths.download_dir);

    let t1 = cache.audio_path(1, Quality::Exhigh, "mp3");
    let t2 = cache.audio_path(2, Quality::Exhigh, "flac");
    cache::write_atomic(&t1, b"track-one", None).unwrap();
    cache::write_atomic(&t2, b"track-two", None).unwrap();
    cache::write_atomic(&cache.cover_path(1, "jpg"), b"c1", None).unwrap();
    cache::write_atomic(&cache.cover_path(2, "jpg"), b"c2", None).unwrap();

    let album_dir = downloads.album_dir("Artist", "Album");
    let downloaded = downloads.track_path("Artist", "Album", Some(1), Some(1), "Song", "mp3");
    cache::write_atomic(&downloaded, b"downloaded-audio", None).unwrap();
    let downloaded_cover = DownloadLayout::cover_sidecar_path(&album_dir, "jpg");
    cache::write_atomic(&downloaded_cover, b"cover-sidecar", None).unwrap();

    let protected: HashSet<i64> = [2].into_iter().collect();
    let report = cache::clear_cache(&cache, &protected, SystemTime::now());
    assert!(!t1.exists());
    assert!(!cache.cover_path(1, "jpg").exists());
    assert!(t2.exists(), "active track kept");
    assert!(cache.cover_path(2, "jpg").exists());
    assert!(report.removed_files >= 2);
    assert!(report.skipped_active_files >= 2);
    assert!(report.remaining_bytes > 0);
    // Clearing the cache never touches downloads.
    assert!(downloaded.exists());
    assert!(downloaded_cover.exists());

    // clear_downloads protects album dirs of active downloads.
    let others = downloads.track_path("Other", "Album", Some(1), Some(1), "Other Song", "flac");
    cache::write_atomic(&others, b"other-download", None).unwrap();
    let report = cache::clear_downloads(downloads.root(), &[album_dir.clone()], SystemTime::now());
    assert!(downloaded.exists());
    assert!(downloaded_cover.exists());
    assert!(!others.exists());
    assert!(!others.parent().unwrap().exists(), "empty album dir pruned");
    assert!(report.skipped_active_files >= 2);
    assert!(report.removed_files >= 1);

    // Without protection everything under downloads/netease goes away.
    let report = cache::clear_downloads(downloads.root(), &[], SystemTime::now());
    assert!(!downloaded.exists());
    assert!(!downloaded_cover.exists());
    assert!(!album_dir.exists());
    assert_eq!(report.remaining_bytes, 0);
    // Cache is untouched by clearing downloads.
    assert!(t2.exists());
}

// ---------------------------------------------------------------------------
// Auth file permissions / redaction
// ---------------------------------------------------------------------------

#[test]
fn auth_file_is_private_atomic_and_roundtrips() {
    let dir = tempdir().unwrap();
    let auth_path = dir.path().join("providers/netease/auth.json");
    let account = AccountSummary {
        uid: Some(1001),
        nickname: Some("Yui".to_string()),
        avatar_url: Some("https://p1.music.126.net/a.jpg".to_string()),
        vip: Some(VipInfoHint { active_hint: true, ..VipInfoHint::default() }),
    };
    let file = auth::AuthFile::new("MUSIC_U=super-secret-cookie; __csrf=1", "device-abc", account.clone());
    auth::save_auth(&auth_path, &file).unwrap();

    #[cfg(unix)]
    {
        assert!(auth::auth_file_is_private(&auth_path));
        assert!(auth::auth_dir_is_private(&auth_path));
    }

    // Only the auth file exists in the directory (no leftover temp files).
    let names: Vec<String> = fs::read_dir(auth_path.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["auth.json".to_string()]);

    let loaded = auth::load_auth(&auth_path).unwrap().unwrap();
    assert_eq!(loaded.cookie, file.cookie);
    assert_eq!(loaded.device_id, "device-abc");
    assert_eq!(loaded.account, account);
    assert_eq!(loaded.version, auth::AUTH_FILE_VERSION);

    // Debug output never prints the cookie or device id.
    let debug = format!("{file:?}");
    assert!(!debug.contains("super-secret-cookie"));
    assert!(!debug.contains("device-abc"));
    assert!(debug.contains("<redacted>"));

    // Overwrite keeps 0600 and leaves no temp files.
    let file2 = auth::AuthFile::new("MUSIC_U=second", "device-abc", AccountSummary::default());
    auth::save_auth(&auth_path, &file2).unwrap();
    #[cfg(unix)]
    assert!(auth::auth_file_is_private(&auth_path));
    assert_eq!(auth::load_auth(&auth_path).unwrap().unwrap().cookie, "MUSIC_U=second");
    assert_eq!(fs::read_dir(auth_path.parent().unwrap()).unwrap().count(), 1);

    // Delete is idempotent.
    auth::delete_auth(&auth_path).unwrap();
    assert!(auth::load_auth(&auth_path).unwrap().is_none());
    auth::delete_auth(&auth_path).unwrap();
}

#[test]
fn auth_json_parser_rejects_bad_records_without_echoing_content() {
    let err = auth::parse_auth_json("not json MUSIC_U=leak").unwrap_err();
    assert!(matches!(err, ProviderError::Storage { .. }));
    assert!(!err.to_string().contains("MUSIC_U"));

    let wrong_version = auth::serialize_auth(&auth::AuthFile::new("MUSIC_U=x", "d", AccountSummary::default()))
        .unwrap()
        .replace("\"version\": 1", "\"version\": 9");
    assert!(matches!(
        auth::parse_auth_json(&wrong_version),
        Err(ProviderError::Storage { .. })
    ));

    let empty_cookie = r#"{"version":1,"cookie":"  ","device_id":"d","account":{},"updated_at_ms":1}"#;
    assert!(matches!(
        auth::parse_auth_json(empty_cookie),
        Err(ProviderError::Storage { .. })
    ));
}

#[test]
fn command_debug_redacts_credentials() {
    let email = Command::LoginEmail {
        email: "user@example.com".to_string(),
        password: "hunter2-password".to_string(),
    };
    let text = format!("{email:?}");
    assert!(!text.contains("hunter2-password"));
    assert!(!text.contains("user@example.com"));
    assert!(text.contains("<redacted>"));

    let cookie = Command::LoginCookie { cookie: "MUSIC_U=cookie-secret".to_string() };
    let text = format!("{cookie:?}");
    assert!(!text.contains("cookie-secret"));

    let phone = Command::LoginPhoneSubmit {
        phone: "13800000000".to_string(),
        captcha: "123456".to_string(),
        country_code: "86".to_string(),
    };
    let text = format!("{phone:?}");
    assert!(!text.contains("123456"));
    assert!(!text.contains("13800000000"));

    let qr = Command::LoginQrPoll { key: "qr-key-secret".to_string() };
    assert!(!format!("{qr:?}").contains("qr-key-secret"));
    let qr_cancel = Command::LoginQrCancel { key: Some("qr-key-secret".to_string()) };
    assert!(!format!("{qr_cancel:?}").contains("qr-key-secret"));

    let qr_start = QrLoginStart {
        key: "qr-key-secret".to_string(),
        url: "https://music.163.com/login?codekey=qr-key-secret".to_string(),
        matrix: QrMatrix { width: 1, height: 1, modules: vec![true] },
    };
    let text = format!("{qr_start:?}");
    assert!(!text.contains("qr-key-secret"));
    assert!(text.contains("<redacted>"));
    assert!(qr_start.matrix.is_dark(0, 0));
    assert!(!qr_start.matrix.is_dark(1, 0));

    let request = OnlineRequest::new(5, 2, cookie);
    assert!(!format!("{request:?}").contains("cookie-secret"));

    let fetch_cover = Command::FetchCover {
        track_id: 1,
        url: Some("https://p1.music.126.net/c.jpg?auth=SECRET".to_string()),
        refresh: false,
    };
    let text = format!("{fetch_cover:?}");
    assert!(!text.contains("SECRET"));
    assert!(text.contains("[redacted]"));
}

// ---------------------------------------------------------------------------
// Worker smoke tests (local only, no network)
// ---------------------------------------------------------------------------

#[test]
fn worker_smoke_local_commands_cancel_generation_and_shutdown() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());
    let mut service = OnlineService::start(paths.clone(), local_settings(true)).expect("worker starts");
    assert!(service.is_running());

    // 1. AuthState answers from memory (enabled, logged out).
    let id = service.send(Command::AuthState).unwrap();
    assert_eq!(id, 1);
    let events = collect_until_response(&service, id, "AuthState");
    match response_of(&events, id) {
        Ok(Response::Auth(snapshot)) => {
            assert!(snapshot.enabled);
            assert_eq!(snapshot.state, AuthState::LoggedOut);
        }
        other => panic!("unexpected AuthState response: {other:?}"),
    }
    assert_eq!(service.generation(), 0);

    // 2. SetSettings → Ack (no network).
    let id = service.send(Command::SetSettings { settings: local_settings(true) }).unwrap();
    let events = collect_until_response(&service, id, "SetSettings");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));

    // 3. Validation errors are returned locally.
    let id = service
        .send(Command::Search {
            query: "   ".to_string(),
            kind: SearchKind::Song,
            limit: 10,
            offset: 0,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "empty search");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::InvalidInput { field: "query", .. })
    ));

    let id = service.send(Command::LoginQrPoll { key: "missing-key".to_string() }).unwrap();
    let events = collect_until_response(&service, id, "qr poll");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::NotFound { what: "QR login session" })
    ));

    let id = service
        .send(Command::LoginPhoneSendCode { phone: "12".to_string(), country_code: String::new() })
        .unwrap();
    let events = collect_until_response(&service, id, "phone code");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::InvalidInput { field: "phone", .. })
    ));

    let id = service.send(Command::LoginCookie { cookie: "  ".to_string() }).unwrap();
    let events = collect_until_response(&service, id, "cookie import");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::InvalidInput { field: "cookie", .. })
    ));

    let id = service.send(Command::LoginQrCancel { key: None }).unwrap();
    let events = collect_until_response(&service, id, "qr cancel");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));

    // 4. Cache cleanup works locally and returns a report.
    let cache = CacheLayout::new(&paths.cache_dir);
    cache::write_atomic(&cache.audio_path(1, Quality::Exhigh, "mp3"), b"cached", None).unwrap();
    let id = service
        .send(Command::CleanupCache {
            protected_tracks: Default::default(),
        })
        .unwrap();
    let events = collect_until_response(&service, id, "cleanup");
    match response_of(&events, id) {
        Ok(Response::CacheReport(report)) => {
            assert_eq!(report.remaining_bytes, cache::cache_usage_bytes(&cache));
        }
        other => panic!("unexpected cleanup response: {other:?}"),
    }

    // 5. Generation bump: stale scoped requests are dropped without a response.
    service.set_generation(5);
    assert_eq!(service.generation(), 5);
    let stale = OnlineRequest::new(900, 4, Command::Search {
        query: "stale".to_string(),
        kind: SearchKind::Song,
        limit: 10,
        offset: 0,
    });
    service.submit(stale).unwrap();
    let id = service.send(Command::AuthState).unwrap();
    assert!(id > 8, "auto request ids must keep incrementing");
    let events = collect_until_response(&service, id, "AuthState after stale");
    for event in &events {
        if let Event::Response { request_id, .. } = event {
            assert_ne!(*request_id, 900, "stale generation must not answer");
        }
    }

    // 6. Explicit request ids via send_with.
    let id = service.send_with(42, Command::AuthState).unwrap();
    assert_eq!(id, 42);
    let events = collect_until_response(&service, id, "send_with");
    assert!(matches!(response_of(&events, id), Ok(Response::Auth(_))));
    let next = service.send(Command::AuthState).unwrap();
    assert_eq!(next, 43);
    let events = collect_until_response(&service, next, "auto id after send_with");
    assert!(matches!(response_of(&events, next), Ok(Response::Auth(_))));

    // 7. Shutdown: Ack then Closed, worker thread ends.
    let id = service.send(Command::Shutdown).unwrap();
    let mut saw_ack = false;
    let mut saw_closed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(saw_ack && saw_closed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "shutdown timed out");
        match service.recv_timeout(remaining).unwrap() {
            Event::Response { request_id, result } if request_id == id => {
                assert!(matches!(result, Ok(Response::Ack)));
                saw_ack = true;
            }
            Event::Closed => saw_closed = true,
            _ => {}
        }
    }
    service.shutdown();
    assert!(!service.is_running());
    // Sending after shutdown fails cleanly.
    assert!(matches!(
        service.send(Command::AuthState),
        Err(ProviderError::WorkerUnavailable)
    ));
}

#[test]
fn worker_disabled_and_transcode_guards_avoid_network() {
    let dir = tempdir().unwrap();
    let mut service = OnlineService::start(test_paths(dir.path()), local_settings(false)).unwrap();

    let id = service.send(Command::ResolveAudio { track_id: 100, quality: Quality::Exhigh }).unwrap();
    let events = collect_until_response(&service, id, "disabled resolve");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    let id = service
        .send(Command::Search { query: "song".into(), kind: SearchKind::Song, limit: 10, offset: 0 })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled search");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    // Login commands are allowed while disabled, but input validation fires first.
    let id = service
        .send(Command::LoginEmail { email: "bad".into(), password: String::new() })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled login validation");
    assert!(matches!(response_of(&events, id), Err(ProviderError::InvalidInput { .. })));

    // Logout while disabled is local-only and succeeds.
    let id = service.send(Command::Logout).unwrap();
    let events = collect_until_response(&service, id, "logout");
    assert!(matches!(response_of(&events, id), Ok(Response::Auth(_))));

    // Enabled + transcode=aac → explicit NotImplemented before any network access.
    let id = service.send(Command::SetEnabled { enabled: true }).unwrap();
    let events = collect_until_response(&service, id, "enable");
    assert!(matches!(response_of(&events, id), Ok(Response::Auth(_))));
    let mut settings = local_settings(true);
    settings.download_transcode = DownloadTranscode::Aac;
    let id = service.send(Command::SetSettings { settings }).unwrap();
    let events = collect_until_response(&service, id, "settings");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));

    let track = OnlineTrack { id: 100, title: "Title".into(), ..OnlineTrack::default() };
    let id = service
        .send(Command::DownloadAudio {
            track,
            quality: Quality::Exhigh,
            include_cover: false,
            include_lyrics: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "aac download");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::NotImplemented { .. })
    ));

    // Disable again through SetEnabled; AuthChanged + Auth response reflect it.
    let id = service.send(Command::SetEnabled { enabled: false }).unwrap();
    let events = collect_until_response(&service, id, "disable");
    match response_of(&events, id) {
        Ok(Response::Auth(snapshot)) => assert!(!snapshot.enabled),
        other => panic!("unexpected: {other:?}"),
    }
    service.shutdown();
}

#[test]
fn qr_cancel_stops_force_started_worker_only_when_disabled() {
    // Disabled provider: a worker forced for an explicit login exits on its
    // own once the last pending QR login is cancelled (no leaked thread).
    let dir = tempdir().unwrap();
    let mut disabled = OnlineService::start(test_paths(dir.path()), local_settings(false)).unwrap();
    assert!(disabled.is_running());
    let id = disabled.send(Command::LoginQrCancel { key: None }).unwrap();
    let mut saw_ack = false;
    let mut saw_closed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(saw_ack && saw_closed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "qr cancel shutdown timed out");
        match disabled.recv_timeout(remaining).unwrap() {
            Event::Response { request_id, result } if request_id == id => {
                assert!(matches!(result, Ok(Response::Ack)));
                saw_ack = true;
            }
            Event::Closed => saw_closed = true,
            _ => {}
        }
    }
    // Closed is emitted just before the thread returns; wait for it to exit.
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    while disabled.is_running() && Instant::now() < exit_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!disabled.is_running());
    disabled.shutdown();

    // Enabled provider: cancelling login must NOT stop the worker.
    let dir = tempdir().unwrap();
    let mut enabled = OnlineService::start(test_paths(dir.path()), local_settings(true)).unwrap();
    let id = enabled.send(Command::LoginQrCancel { key: None }).unwrap();
    let events = collect_until_response(&enabled, id, "enabled qr cancel");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        enabled.is_running(),
        "enabled worker must keep running after QR cancel"
    );
    assert!(
        !matches!(enabled.try_recv(), Some(Event::Closed)),
        "enabled worker must not emit Closed after QR cancel"
    );
    enabled.shutdown();
}

#[test]
fn worker_loads_auth_file_and_reloads_external_changes() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());
    let account = AccountSummary {
        uid: Some(1001),
        nickname: Some("Yui".into()),
        avatar_url: None,
        vip: None,
    };
    let file = auth::AuthFile::new("MUSIC_U=stored-session", "device-xyz", account.clone());
    auth::save_auth(&paths.auth_path, &file).unwrap();

    let mut service = OnlineService::start(paths.clone(), local_settings(true)).unwrap();
    let id = service.send(Command::AuthState).unwrap();
    let events = collect_until_response(&service, id, "initial auth");
    match response_of(&events, id) {
        Ok(Response::Auth(snapshot)) => {
            assert!(snapshot.enabled);
            assert_eq!(snapshot.state, AuthState::LoggedIn(account));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Another process removes the credential file → next command notices and
    // reports LoggedOut + AuthChanged without any network request.
    auth::delete_auth(&paths.auth_path).unwrap();
    let id = service.send(Command::AuthState).unwrap();
    let events = collect_until_response(&service, id, "auth after delete");
    let mut saw_changed = false;
    for event in &events {
        if let Event::AuthChanged { auth } = event {
            assert_eq!(auth.state, AuthState::LoggedOut);
            saw_changed = true;
        }
    }
    assert!(saw_changed, "expected AuthChanged after external delete");
    match response_of(&events, id) {
        Ok(Response::Auth(snapshot)) => assert_eq!(snapshot.state, AuthState::LoggedOut),
        other => panic!("unexpected: {other:?}"),
    }
    service.shutdown();
}

// ---------------------------------------------------------------------------
// W9b review fixes: media validation, settings contract, cancel race, cache,
// symlink safety
// ---------------------------------------------------------------------------

#[test]
fn audio_magic_sniffing_rejects_non_audio_payloads() {
    // Known container/codec magic bytes.
    assert_eq!(
        quality::sniff_audio_format(b"ID3\x04\x00\x00\x00\x00\x00\x00\xff\xfb"),
        Some("mp3")
    );
    assert_eq!(quality::sniff_audio_format(&[0xFF, 0xFB, 0x90, 0x00]), Some("mp3"));
    assert_eq!(quality::sniff_audio_format(b"fLaC\x00\x00\x00\x22"), Some("flac"));
    assert_eq!(
        quality::sniff_audio_format(b"\x00\x00\x00\x20ftypM4A \x00"),
        Some("m4a")
    );
    assert_eq!(
        quality::sniff_audio_format(b"RIFF\x24\x00\x00\x00WAVEfmt "),
        Some("wav")
    );
    assert_eq!(quality::sniff_audio_format(b"OggS\x00\x02\x00\x00"), Some("ogg"));
    assert_eq!(
        quality::sniff_audio_format(&[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F]),
        Some("aac")
    );
    assert_eq!(
        quality::sniff_audio_format(b"<html><body>error</body></html>"),
        None
    );

    let valid: [&[u8]; 7] = [
        b"ID3\x04\x00\x00\x00\x00\x00\x00\xff\xfb\x90\x00",
        &[0xFF, 0xFB, 0x90, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        b"fLaC\x00\x00\x00\x22\x00\x00\x00\x00",
        b"\x00\x00\x00\x20ftypM4A \x00\x00\x00\x00",
        b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00",
        b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        &[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    for head in valid {
        assert!(
            quality::validate_audio_head(head).is_ok(),
            "valid audio magic rejected: {head:?}"
        );
    }

    // Empty / HTML / XML / JSON / plain text are rejected as protocol errors.
    let markup: [&[u8]; 6] = [
        b"",
        b"<html><body>403 forbidden</body></html>",
        b"<!DOCTYPE html><html></html>",
        b"{\"code\":500,\"msg\":\"error\"}",
        b"[1,2,3]",
        b"  <?xml version=\"1.0\"?><error/>",
    ];
    for head in markup {
        let err = quality::validate_audio_head(head).unwrap_err();
        assert!(
            matches!(err, ProviderError::ProtocolError { .. }),
            "expected protocol error for {head:?}, got {err:?}"
        );
    }
    let err = quality::validate_audio_head(b"plain text error page").unwrap_err();
    assert!(matches!(err, ProviderError::ProtocolError { .. }));

    // Unknown / encrypted binary magic is unsupported, never silently stored.
    let err = quality::validate_audio_head(&[0u8, 1, 2, 3, 4, 5, 6, 7]).unwrap_err();
    assert!(matches!(err, ProviderError::UnsupportedFormat { .. }));
    let err = quality::validate_audio_head(b"NCM\x00\x01\x02\x03").unwrap_err();
    assert!(matches!(err, ProviderError::UnsupportedFormat { .. }));
}

#[test]
fn finish_fetched_media_uses_content_length_not_api_size() {
    let dir = tempdir().unwrap();
    let tmp = dir.path().join("tmp");
    let bytes = flac_bytes(64);

    // No Content-Length: actual received bytes win; a stale API size is only a
    // hint and must not fail an otherwise complete file.
    let mut part = PartFile::create_in(&tmp).unwrap();
    part.write_all(&bytes).unwrap();
    let fetched = client::FetchedMedia {
        part,
        written: bytes.len() as u64,
        content_length: None,
    };
    let dest = dir.path().join("cache/exhigh.flac");
    let written = client::finish_fetched_media(fetched, &dest, 9_999_999).unwrap();
    assert_eq!(written, 64);
    assert_eq!(fs::read(&dest).unwrap(), bytes);

    // A Content-Length that disagrees with the received bytes fails cleanly
    // and leaves no destination file behind.
    let mut part = PartFile::create_in(&tmp).unwrap();
    part.write_all(&bytes).unwrap();
    let fetched = client::FetchedMedia {
        part,
        written: bytes.len() as u64,
        content_length: Some(10),
    };
    let bad_dest = dir.path().join("cache/short.flac");
    let err = client::finish_fetched_media(fetched, &bad_dest, 64).unwrap_err();
    assert!(matches!(err, ProviderError::Storage { .. }));
    assert!(!bad_dest.exists());

    // Matching Content-Length is accepted even when the API size disagrees.
    let mut part = PartFile::create_in(&tmp).unwrap();
    part.write_all(&bytes).unwrap();
    let fetched = client::FetchedMedia {
        part,
        written: bytes.len() as u64,
        content_length: Some(64),
    };
    let ok_dest = dir.path().join("cache/matched.flac");
    assert_eq!(client::finish_fetched_media(fetched, &ok_dest, 1).unwrap(), 64);
    assert!(ok_dest.exists());
}

#[test]
fn settings_update_preserves_live_enabled_contract() {
    // SetSettings replaces operational fields but never flips enablement.
    let mut current = local_settings(false);
    let mut incoming = local_settings(true);
    incoming.quality = Quality::Lossless;
    incoming.timeout_secs = 9;
    incoming.cache_max_mb = 999;
    client::apply_settings_update(&mut current, incoming);
    assert!(!current.enabled, "stale enabled=true must not re-enable");
    assert_eq!(current.quality, Quality::Lossless);
    assert_eq!(current.timeout_secs, 9);
    assert_eq!(current.cache_max_mb, 999);

    // Login success sets the single boolean; a stale snapshot carrying the
    // old enabled=false (with other field changes) cannot undo it.
    client::mark_logged_in(&mut current);
    let mut stale_off = local_settings(false);
    stale_off.timeout_secs = 11;
    client::apply_settings_update(&mut current, stale_off);
    assert!(
        current.enabled,
        "stale enabled=false must not disable after login"
    );
    assert_eq!(current.timeout_secs, 11);

    // Logout sets it false; a stale snapshot carrying the old enabled=true
    // cannot re-enable it.
    client::mark_logged_out(&mut current);
    client::apply_settings_update(&mut current, local_settings(true));
    assert!(
        !current.enabled,
        "stale enabled=true must not re-enable after logout"
    );
}

#[test]
fn cancel_and_dedup_find_operations_reserved_before_spawn() {
    let op = |flag: Arc<AtomicBool>, key: Option<&str>| client::ActiveOp {
        cancel: flag,
        generation: 0,
        scoped: true,
        track_id: Some(100),
        download_dir: None,
        dedup_key: key.map(str::to_string),
    };

    // Worker loop reserves the ActiveOp synchronously before spawning; a
    // Cancel processed next in the same batch therefore always finds it.
    let mut active: HashMap<u64, client::ActiveOp> = HashMap::new();
    let flag = Arc::new(AtomicBool::new(false));
    assert!(client::reserve_active(
        &mut active,
        7,
        op(flag.clone(), Some("cache:100:exhigh"))
    ));
    client::cancel_active(&active, 7);
    assert!(flag.load(Ordering::SeqCst), "Cancel must reach the pre-registered op");

    // A duplicate queued in the same batch sees the reservation (Busy) and is
    // not inserted.
    let dup_flag = Arc::new(AtomicBool::new(false));
    assert!(!client::reserve_active(
        &mut active,
        8,
        op(dup_flag.clone(), Some("cache:100:exhigh"))
    ));
    assert!(!active.contains_key(&8));
    assert!(!dup_flag.load(Ordering::SeqCst));

    // A different dedup key is independent; unknown cancel targets are a no-op.
    assert!(client::reserve_active(
        &mut active,
        9,
        op(Arc::new(AtomicBool::new(false)), Some("cache:100:lossless"))
    ));
    client::cancel_active(&active, 999);
    assert_eq!(active.len(), 2);

    // Task completion (ActiveGuard::drop) releases both the slot and the key.
    active.remove(&7);
    active.remove(&9);
    assert!(client::reserve_active(
        &mut active,
        10,
        op(Arc::new(AtomicBool::new(false)), Some("cache:100:exhigh"))
    ));

    // Ordering simulation: a task that has not been polled yet still observes
    // a cancel issued by the worker loop right after the spawn.
    let runtime = compio::runtime::RuntimeBuilder::new().build().unwrap();
    runtime.block_on(async {
        let mut active: HashMap<u64, client::ActiveOp> = HashMap::new();
        let flag = Arc::new(AtomicBool::new(false));
        assert!(client::reserve_active(
            &mut active,
            21,
            op(flag.clone(), Some("lyrics:5"))
        ));
        let task_flag = flag.clone();
        let task = compio::runtime::spawn(async move {
            compio::time::sleep(Duration::from_millis(30)).await;
            task_flag.load(Ordering::SeqCst)
        });
        // Main loop handles the next queued command (Cancel) synchronously.
        client::cancel_active(&active, 21);
        assert!(flag.load(Ordering::SeqCst));
        assert!(
            task.await.unwrap(),
            "spawned task must observe a cancel issued before its first poll"
        );
    });
}

#[test]
fn worker_enable_is_single_source_and_ignores_stale_settings() {
    let dir = tempdir().unwrap();
    let mut service = OnlineService::start(test_paths(dir.path()), local_settings(true)).unwrap();

    let auth_enabled = |service: &OnlineService, label: &str| -> bool {
        let id = service.send(Command::AuthState).unwrap();
        let events = collect_until_response(service, id, label);
        match response_of(&events, id) {
            Ok(Response::Auth(snapshot)) => snapshot.enabled,
            other => panic!("unexpected AuthState response: {other:?}"),
        }
    };

    // Stale enabled=false from an old settings snapshot changes other fields
    // only: online stays enabled and no AuthChanged is emitted.
    let mut stale_off = local_settings(false);
    stale_off.quality = Quality::Lossless;
    stale_off.timeout_secs = 7;
    let id = service
        .send(Command::SetSettings { settings: stale_off })
        .unwrap();
    let events = collect_until_response(&service, id, "stale SetSettings(false)");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));
    assert!(!events
        .iter()
        .any(|event| matches!(event, Event::AuthChanged { .. })));
    assert!(
        auth_enabled(&service, "after stale off"),
        "stale enabled=false must not disable"
    );

    // SetEnabled(false) flips the live settings, emits AuthChanged and reports it.
    let id = service.send(Command::SetEnabled { enabled: false }).unwrap();
    let events = collect_until_response(&service, id, "disable");
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::AuthChanged { auth } if !auth.enabled)));
    match response_of(&events, id) {
        Ok(Response::Auth(snapshot)) => assert!(!snapshot.enabled),
        other => panic!("unexpected disable response: {other:?}"),
    }
    assert!(!auth_enabled(&service, "after disable"));

    // A stale enabled=true snapshot cannot re-enable.
    let id = service
        .send(Command::SetSettings {
            settings: local_settings(true),
        })
        .unwrap();
    let events = collect_until_response(&service, id, "stale SetSettings(true)");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));
    assert!(!events
        .iter()
        .any(|event| matches!(event, Event::AuthChanged { .. })));
    assert!(
        !auth_enabled(&service, "after stale on"),
        "stale enabled=true must not re-enable"
    );

    // Logout (no stored session => local only) forces enabled=false; a stale
    // enabled=true snapshot afterwards cannot re-enable either.
    let id = service.send(Command::SetEnabled { enabled: true }).unwrap();
    let _ = collect_until_response(&service, id, "re-enable");
    assert!(auth_enabled(&service, "after re-enable"));
    let id = service.send(Command::Logout).unwrap();
    let events = collect_until_response(&service, id, "logout");
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::AuthChanged { auth } if !auth.enabled)));
    match response_of(&events, id) {
        Ok(Response::Auth(snapshot)) => assert!(!snapshot.enabled),
        other => panic!("unexpected logout response: {other:?}"),
    }
    let id = service
        .send(Command::SetSettings {
            settings: local_settings(true),
        })
        .unwrap();
    let _ = collect_until_response(&service, id, "stale after logout");
    assert!(
        !auth_enabled(&service, "after logout stale on"),
        "stale settings must not undo logout"
    );
    service.shutdown();
}

#[test]
fn empty_lyrics_are_never_cached_or_served_from_cache() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    let payload = LyricPayload {
        lrc: Some("[00:01.00]hi".into()),
        yrc: None,
        tlyric: None,
        ytlrc: None,
    };
    assert!(client::store_lyrics_cache_if_nonempty(&cache, 100, &payload).unwrap());
    assert_eq!(cache::load_cached_lyrics(&cache, 100), Some(payload.clone()));

    // An all-empty payload is not cached at all.
    let empty = LyricPayload::default();
    assert!(!client::store_lyrics_cache_if_nonempty(&cache, 200, &empty).unwrap());
    assert!(!cache.lyric_path(200).exists());

    // A stale empty cache file (written by an older build) is a miss, and is
    // removed when the next successful fetch tries to cache an empty payload.
    cache::write_cached_lyrics(&cache, 100, &empty).unwrap();
    assert!(
        cache::load_cached_lyrics(&cache, 100).is_none(),
        "empty lyric cache must be treated as a miss"
    );
    assert!(!client::store_lyrics_cache_if_nonempty(&cache, 100, &empty).unwrap());
    assert!(
        !cache.lyric_path(100).exists(),
        "stale empty lyric cache file must be removed"
    );

    // Non-empty payload still caches normally afterwards.
    assert!(client::store_lyrics_cache_if_nonempty(&cache, 100, &payload).unwrap());
    assert_eq!(cache::load_cached_lyrics(&cache, 100), Some(payload));
}

#[test]
fn cleanup_keeps_shared_meta_until_last_quality_is_removed() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    let old = days_ago(40);
    let hires = cache.audio_path(1, Quality::Hires, "flac");
    let exhigh = cache.audio_path(1, Quality::Exhigh, "mp3");
    cache::write_atomic(&hires, &flac_bytes(400), None).unwrap();
    cache::write_atomic(&exhigh, &mp3_bytes(300), None).unwrap();
    cache::write_atomic(&cache.audio_meta_path(1), b"{\"version\":1}", None).unwrap();
    set_mtime(&hires, old);

    let settings = OnlineSettings {
        cache_max_mb: 1024,
        cache_max_age_days: 30,
        ..OnlineSettings::default()
    };
    let report = cache::cleanup_cache(&cache, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert!(!hires.exists(), "expired quality is evicted");
    assert!(exhigh.exists(), "fresh quality is kept");
    assert!(
        cache.audio_meta_path(1).exists(),
        "shared meta.json must survive while another quality remains"
    );
    assert_eq!(report.removed_files, 1);

    // Removing the last quality removes meta.json and prunes the empty dir.
    set_mtime(&exhigh, old);
    let report = cache::cleanup_cache(&cache, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert!(!exhigh.exists());
    assert!(!cache.audio_meta_path(1).exists());
    assert!(!cache.audio_dir(1).exists());
    assert_eq!(report.removed_files, 2);
}

#[cfg(unix)]
#[test]
fn clear_cache_does_not_follow_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(&dir.path().join("cache"));
    let external = dir.path().join("external");
    fs::create_dir_all(&external).unwrap();
    let outside_audio = external.join("precious.flac");
    fs::write(&outside_audio, flac_bytes(200)).unwrap();
    let outside_cover = external.join("precious-cover.jpg");
    fs::write(&outside_cover, b"\xFF\xD8\xFF\xE0jpeg").unwrap();

    // Real cached file that should be cleared.
    let real_audio = cache.audio_path(1, Quality::Exhigh, "mp3");
    cache::write_atomic(&real_audio, &mp3_bytes(100), None).unwrap();

    // Symlinked track directory -> external directory.
    symlink(&external, cache.audio_dir(2)).unwrap();
    // Symlinked audio file inside a real track directory -> external file.
    let track3 = cache.audio_dir(3);
    fs::create_dir_all(&track3).unwrap();
    let linked_audio = track3.join("exhigh.flac");
    symlink(&outside_audio, &linked_audio).unwrap();
    // Symlinked cover / lyric entries -> external file.
    fs::create_dir_all(cache.covers_dir()).unwrap();
    fs::create_dir_all(cache.lyrics_dir()).unwrap();
    let linked_cover = cache.cover_path(9, "jpg");
    symlink(&outside_cover, &linked_cover).unwrap();
    let linked_lyric = cache.lyric_path(9);
    symlink(&outside_cover, &linked_lyric).unwrap();

    let report = cache::clear_cache(&cache, &HashSet::new(), SystemTime::now());
    assert!(!real_audio.exists(), "regular cached file is cleared");
    assert_eq!(report.removed_files, 1, "only the regular cached file is removed");
    assert!(outside_audio.exists(), "external file behind a symlinked track dir survives");
    assert_eq!(fs::read(&outside_audio).unwrap(), flac_bytes(200));
    assert!(outside_cover.exists(), "external file behind symlinked entries survives");
    assert!(linked_audio.symlink_metadata().is_ok(), "symlink entry left untouched");
    assert!(cache.audio_dir(2).symlink_metadata().is_ok());
    assert!(linked_cover.symlink_metadata().is_ok());
    assert!(linked_lyric.symlink_metadata().is_ok());

    // A symlinked cache root is never traversed either.
    let linked_base = dir.path().join("linked-cache");
    fs::create_dir_all(&linked_base).unwrap();
    symlink(&external, linked_base.join("netease")).unwrap();
    let linked_cache = CacheLayout::new(&linked_base);
    let report = cache::clear_cache(&linked_cache, &HashSet::new(), SystemTime::now());
    assert_eq!(report.removed_files, 0);
    assert!(outside_audio.exists());
    assert!(outside_cover.exists());
}

#[cfg(unix)]
#[test]
fn cleanup_and_clear_downloads_do_not_follow_symlinks() {
    use std::os::unix::fs::symlink;

    // --- cleanup_cache: symlinked entries in cache are never evicted/followed.
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(&dir.path().join("cache"));
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let outside_audio = outside.join("precious.flac");
    fs::write(&outside_audio, flac_bytes(128)).unwrap();

    let real = cache.audio_path(5, Quality::Exhigh, "mp3");
    cache::write_atomic(&real, &mp3_bytes(64), None).unwrap();
    set_mtime(&real, days_ago(40));
    let track6 = cache.audio_dir(6);
    fs::create_dir_all(&track6).unwrap();
    let linked_audio = track6.join("exhigh.flac");
    symlink(&outside_audio, &linked_audio).unwrap();
    symlink(&outside, cache.audio_dir(7)).unwrap();

    let settings = OnlineSettings {
        cache_max_mb: 1024,
        cache_max_age_days: 30,
        ..OnlineSettings::default()
    };
    let report = cache::cleanup_cache(&cache, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert!(!real.exists(), "expired regular cache file is evicted");
    assert!(outside_audio.exists(), "symlink targets must never be deleted");
    assert_eq!(fs::read(&outside_audio).unwrap(), flac_bytes(128));
    assert!(linked_audio.symlink_metadata().is_ok());
    assert!(cache.audio_dir(7).symlink_metadata().is_ok());
    assert_eq!(report.removed_files, 1);

    // --- clear_downloads: neither symlinked files nor symlinked dirs are followed.
    let downloads_root = dir.path().join("downloads/netease");
    let album_dir = downloads_root.join("Artist/Album");
    fs::create_dir_all(&album_dir).unwrap();
    let real_song = album_dir.join("01-01 Song.mp3");
    fs::write(&real_song, mp3_bytes(96)).unwrap();
    let linked_song = album_dir.join("linked.mp3");
    symlink(&outside_audio, &linked_song).unwrap();
    let external_album = outside.join("external-album");
    fs::create_dir_all(&external_album).unwrap();
    let external_song = external_album.join("song.flac");
    fs::write(&external_song, flac_bytes(77)).unwrap();
    let linked_album = downloads_root.join("LinkedArtist");
    symlink(&external_album, &linked_album).unwrap();
    let linked_root_base = dir.path().join("downloads-link");
    fs::create_dir_all(&linked_root_base).unwrap();
    symlink(&outside, linked_root_base.join("netease")).unwrap();

    let report = cache::clear_downloads(&downloads_root, &[], SystemTime::now());
    assert!(!real_song.exists(), "regular download is removed");
    assert!(outside_audio.exists(), "symlinked download target survives");
    assert_eq!(fs::read(&outside_audio).unwrap(), flac_bytes(128));
    assert!(linked_song.symlink_metadata().is_ok(), "symlink itself is left alone");
    assert_eq!(
        fs::read(&external_song).unwrap(),
        flac_bytes(77),
        "symlinked album dir must not be recursed into"
    );
    assert!(linked_album.symlink_metadata().is_ok());
    assert!(report.removed_files >= 1);

    // Symlinked downloads root itself is never traversed.
    let report = cache::clear_downloads(&linked_root_base.join("netease"), &[], SystemTime::now());
    assert_eq!(report.removed_files, 0);
    assert!(outside_audio.exists());
    assert!(external_song.exists());
}

#[test]
fn worker_serves_cache_hits_while_disabled_and_gates_misses() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());
    let cache = CacheLayout::new(&paths.cache_dir);

    // Cached audio + meta for track 100.
    let audio_path = cache.audio_path(100, Quality::Exhigh, "flac");
    let audio_bytes = flac_bytes(256);
    cache::write_atomic(&audio_path, &audio_bytes, None).unwrap();
    let source = sample_source(Quality::Exhigh);
    let mut meta = cache::build_audio_meta(100, &source, None);
    meta.size = audio_bytes.len() as u64;
    cache::write_audio_meta(&cache, &meta).unwrap();

    // Non-empty cached lyrics for track 200.
    let lyrics = LyricPayload {
        lrc: Some("[00:01.00]hello".into()),
        yrc: None,
        tlyric: None,
        ytlrc: None,
    };
    cache::write_cached_lyrics(&cache, 200, &lyrics).unwrap();
    // Stale empty lyric cache for track 201 (must be a miss, not a hit).
    cache::write_cached_lyrics(&cache, 201, &LyricPayload::default()).unwrap();

    // Cached cover for track 300.
    let jpeg = b"\xFF\xD8\xFF\xE0rest-of-jpeg";
    cache::store_cover(&cache, 300, "jpg", jpeg).unwrap();

    let mut service = OnlineService::start(paths.clone(), local_settings(false)).unwrap();

    // Cache hits are served even while the provider is disabled.
    let id = service
        .send(Command::CacheAudio {
            track_id: 100,
            quality: Quality::Exhigh,
            track: None,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled audio cache hit");
    match response_of(&events, id) {
        Ok(Response::CachedAudio(hit)) => {
            assert!(hit.cache_hit);
            assert_eq!(hit.path, audio_path);
            assert_eq!(hit.size, audio_bytes.len() as u64);
            assert_eq!(hit.file_type, "flac");
        }
        other => panic!("expected cached audio hit, got {other:?}"),
    }

    let id = service
        .send(Command::FetchLyrics {
            track_id: 200,
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled lyrics cache hit");
    match response_of(&events, id) {
        Ok(Response::Lyrics(payload)) => {
            assert_eq!(payload.lrc.as_deref(), Some("[00:01.00]hello"));
        }
        other => panic!("expected cached lyrics, got {other:?}"),
    }

    let id = service
        .send(Command::FetchCover {
            track_id: 300,
            url: None,
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled cover cache hit");
    match response_of(&events, id) {
        Ok(Response::Cover(cover)) => {
            assert!(cover.cache_hit);
            assert_eq!(cover.path, cache.cover_path(300, "jpg"));
            assert_eq!(cover.size, jpeg.len() as u64);
            assert_eq!(cover.file_type, "jpg");
        }
        other => panic!("expected cached cover, got {other:?}"),
    }

    // Misses (and refresh=true) still require enabled before any network use.
    let id = service
        .send(Command::CacheAudio {
            track_id: 101,
            quality: Quality::Exhigh,
            track: None,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled audio cache miss");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    let id = service
        .send(Command::FetchLyrics {
            track_id: 201,
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled empty lyric miss");
    assert!(
        matches!(response_of(&events, id), Err(ProviderError::NotEnabled)),
        "stale empty lyric cache must be a miss, not a hit"
    );

    let id = service
        .send(Command::FetchLyrics {
            track_id: 200,
            refresh: true,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled lyric refresh");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    let id = service
        .send(Command::FetchCover {
            track_id: 301,
            url: Some("https://p1.music.126.net/c.jpg".into()),
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled cover miss");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    let id = service
        .send(Command::FetchCover {
            track_id: 300,
            url: None,
            refresh: true,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled cover refresh");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    service.shutdown();
}

#[test]
fn worker_cache_and_download_sweeps_respect_protected_inputs() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());
    let cache = CacheLayout::new(&paths.cache_dir);
    let mut service = OnlineService::start(paths.clone(), local_settings(false)).unwrap();

    // Two cached tracks (audio + meta) plus an unrelated one.
    for (id, bytes) in [(10, b"ten".as_slice()), (11, b"eleven".as_slice())] {
        fs::create_dir_all(cache.audio_dir(id)).unwrap();
        fs::write(cache.audio_path(id, Quality::Exhigh, "flac"), bytes).unwrap();
        fs::write(cache.audio_meta_path(id), b"meta").unwrap();
    }
    // Caller-protected set from the actor: track 10 survives clear + cleanup;
    // unprotected track 11 is removed (audio + meta).
    let mut protected = HashSet::new();
    protected.insert(10);
    let id = service
        .send(Command::ClearCache {
            protected_tracks: protected.clone(),
        })
        .unwrap();
    let events = collect_until_response(&service, id, "protected clear cache");
    match response_of(&events, id) {
        Ok(Response::CacheReport(report)) => {
            assert_eq!(report.removed_files, 2, "unprotected audio + meta removed");
            assert!(report.skipped_active_files >= 2);
        }
        other => panic!("unexpected clear cache response: {other:?}"),
    }
    assert!(cache.audio_path(10, Quality::Exhigh, "flac").exists());
    assert!(cache.audio_meta_path(10).exists());
    assert!(
        !cache.audio_path(11, Quality::Exhigh, "flac").exists(),
        "unprotected track 11 audio must be cleared"
    );
    assert!(!cache.audio_meta_path(11).exists());

    // Capacity cleanup with a tiny budget: protected 10 survives even though
    // it exceeds the budget; unprotected 12 is evicted.
    fs::create_dir_all(cache.audio_dir(12)).unwrap();
    fs::write(
        cache.audio_path(12, Quality::Exhigh, "flac"),
        vec![0u8; 2 * 1024 * 1024],
    )
    .unwrap();
    let mut tighten = local_settings(false);
    tighten.cache_max_mb = 1;
    let id = service
        .send(Command::SetSettings { settings: tighten })
        .unwrap();
    let events = collect_until_response(&service, id, "tighten cache budget");
    assert!(matches!(response_of(&events, id), Ok(Response::Ack)));
    let id = service
        .send(Command::CleanupCache {
            protected_tracks: protected.clone(),
        })
        .unwrap();
    let events = collect_until_response(&service, id, "protected cleanup cache");
    match response_of(&events, id) {
        Ok(Response::CacheReport(report)) => {
            assert!(report.removed_files >= 1, "{report:?}");
            assert!(report.skipped_active_files >= 1, "{report:?}");
        }
        other => panic!("unexpected cleanup response: {other:?}"),
    }
    assert!(cache.audio_path(10, Quality::Exhigh, "flac").exists());
    assert!(cache.audio_meta_path(10).exists());
    assert!(!cache.audio_path(12, Quality::Exhigh, "flac").exists());

    // Downloads: caller-protected album dir (actor-known active download)
    // survives; unprotected download output is removed.
    let layout = DownloadLayout::new(&paths.download_dir);
    let keep_dir = layout.album_dir("Keep Artist", "Keep Album");
    let drop_dir = layout.album_dir("Drop Artist", "Drop Album");
    fs::create_dir_all(&keep_dir).unwrap();
    fs::create_dir_all(&drop_dir).unwrap();
    fs::write(keep_dir.join("keep.flac"), b"keep").unwrap();
    fs::write(drop_dir.join("drop.flac"), b"drop").unwrap();
    let id = service
        .send(Command::ClearDownloads {
            protected_dirs: vec![keep_dir.clone()],
        })
        .unwrap();
    let events = collect_until_response(&service, id, "protected clear downloads");
    match response_of(&events, id) {
        Ok(Response::DownloadsCleared(report)) => {
            assert_eq!(report.removed_files, 1);
            assert!(report.skipped_active_files >= 1);
        }
        other => panic!("unexpected clear downloads response: {other:?}"),
    }
    assert!(keep_dir.join("keep.flac").exists());
    assert!(!drop_dir.join("drop.flac").exists());

    // Protected inputs are merged with (not substituted for) active ids.
    let merged = client::merge_protected_ids_for_test(&[7, 8], &protected);
    assert!(merged.contains(&7) && merged.contains(&8) && merged.contains(&10));

    service.shutdown();
}

// ---------------------------------------------------------------------------
// Recommended playlists / daily songs / personal FM / playlist covers
// ---------------------------------------------------------------------------

#[test]
fn recommended_playlists_parse_shapes_fields_and_limit() {
    let body = json!({
        "code": 200,
        "result": [
            {
                "id": 101,
                "name": "通勤电波",
                "picUrl": "https://p1.music.126.net/a.jpg?param=200y200",
                "playCount": 123456,
                "trackCount": 30,
                "creator": {"userId": 9, "nickname": "云村"}
            },
            {
                "id": 102,
                "name": "深夜书桌",
                "coverImgUrl": "https://p2.music.126.net/b.jpg",
                "playCount": "4200",
                "trackCount": "12",
                "creator": {"nickname": "夜行"}
            },
            {"id": 0, "name": "无效 id"},
            {"id": 103, "name": "   "},
            {"id": 104},
            {"name": "缺少 id"},
            "garbage"
        ]
    });
    let page = parse::parse_recommended_playlists(&body, 0);
    assert_eq!(page.items.len(), 2, "invalid entries must be filtered out");
    assert_eq!(page.items[0].id, 101);
    assert_eq!(page.items[0].name, "通勤电波");
    assert_eq!(
        page.items[0].cover_url.as_deref(),
        Some("https://p1.music.126.net/a.jpg?param=200y200")
    );
    assert_eq!(page.items[0].play_count, Some(123456));
    assert_eq!(page.items[0].track_count, 30);
    assert_eq!(page.items[0].creator.as_deref(), Some("云村"));
    assert_eq!(page.items[0].creator_id, Some(9));
    assert_eq!(
        page.items[1].cover_url.as_deref(),
        Some("https://p2.music.126.net/b.jpg")
    );
    assert_eq!(page.items[1].play_count, Some(4200));
    assert_eq!(page.items[1].track_count, 12);
    assert_eq!(page.items[1].creator.as_deref(), Some("夜行"));
    assert_eq!(page.total, None);
    assert_eq!(page.limit, 0);
    assert_eq!(page.offset, 0);
    assert!(!page.has_more);

    // limit > 0 truncates; the requested limit is reported back.
    let limited = parse::parse_recommended_playlists(&body, 1);
    assert_eq!(limited.items.len(), 1);
    assert_eq!(limited.items[0].id, 101);
    assert_eq!(limited.limit, 1);
    assert_eq!(limited.offset, 0);
    assert!(!limited.has_more);
    let generous = parse::parse_recommended_playlists(&body, 30);
    assert_eq!(generous.items.len(), 2);
    assert_eq!(generous.limit, 30);

    // Wrapper variants: playlists / data / data.playlists / result.playlists.
    for wrapper in [
        json!({"playlists": [{"id": 1, "name": "A"}]}),
        json!({"data": [{"id": 1, "name": "A"}]}),
        json!({"data": {"playlists": [{"id": 1, "name": "A"}]}}),
        json!({"result": {"playlists": [{"id": 1, "name": "A"}]}}),
    ] {
        let page = parse::parse_recommended_playlists(&wrapper, 30);
        assert_eq!(page.items.len(), 1, "wrapper failed: {wrapper}");
        assert_eq!(page.items[0].id, 1);
    }

    // Empty / malformed payloads are safe.
    for empty in [
        json!({}),
        json!([]),
        json!({"result": null}),
        json!({"result": "no"}),
        json!({"data": {"playlists": "no"}}),
        json!({"result": [{"id": 0, "name": ""}]}),
    ] {
        assert!(parse::parse_recommended_playlists(&empty, 30).items.is_empty());
    }
}

#[test]
fn daily_songs_parse_shapes_and_track_fields() {
    let daily = json!({
        "code": 200,
        "data": {
            "dailySongs": [
                {
                    "id": 1001,
                    "name": "晚风来信",
                    "ar": [{"id": 7, "name": "陈默与潮汐"}],
                    "al": {
                        "id": 20,
                        "name": "沿海公路",
                        "picUrl": "https://p1.music.126.net/al.jpg"
                    },
                    "dt": 198000,
                    "coverImgUrl": "https://p1.music.126.net/fallback.jpg",
                    "pop": 88,
                    "fee": 1
                },
                {
                    "id": 1002,
                    "name": "雨停以前",
                    "artists": [{"id": 8, "name": "F"}],
                    "album": {"id": 21, "name": "专辑"},
                    "duration": 205000,
                    "picUrl": "https://p2.music.126.net/pic.jpg",
                    "playCount": 77
                },
                {"id": 0, "name": "bad"},
                {"name": "missing id"}
            ]
        }
    });
    let tracks = parse::parse_daily_songs(&daily);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].id, 1001);
    assert_eq!(tracks[0].title, "晚风来信");
    assert_eq!(tracks[0].artists.len(), 1);
    assert_eq!(tracks[0].artists[0].id, 7);
    assert_eq!(tracks[0].artists[0].name, "陈默与潮汐");
    let album = tracks[0].album.as_ref().expect("album parsed");
    assert_eq!(album.id, 20);
    assert_eq!(album.name, "沿海公路");
    assert_eq!(
        album.cover_url.as_deref(),
        Some("https://p1.music.126.net/al.jpg")
    );
    assert_eq!(
        tracks[0].cover_url.as_deref(),
        Some("https://p1.music.126.net/al.jpg")
    );
    assert_eq!(tracks[0].duration_ms, 198000);
    assert_eq!(tracks[0].play_count, Some(88));
    assert_eq!(tracks[0].fee, Some(1));

    assert_eq!(tracks[1].id, 1002);
    assert_eq!(tracks[1].title, "雨停以前");
    assert_eq!(tracks[1].artists[0].name, "F");
    assert_eq!(tracks[1].album.as_ref().map(|a| a.name.as_str()), Some("专辑"));
    assert_eq!(
        tracks[1].cover_url.as_deref(),
        Some("https://p2.music.126.net/pic.jpg")
    );
    assert_eq!(tracks[1].duration_ms, 205000);
    assert_eq!(tracks[1].play_count, Some(77));

    let minimal = json!({
        "id": 5,
        "name": "T",
        "ar": [{"id": 1, "name": "A"}],
        "al": {"id": 2, "name": "Al"},
        "dt": 1000
    });
    // Compatibility paths (first non-empty track array wins).
    for body in [
        json!({"dailySongs": [minimal]}),
        json!({"data": {"songs": [minimal]}}),
        json!({"data": {"recommend": [minimal]}}),
        json!({"recommend": [minimal]}),
        json!({"songs": [minimal]}),
        json!({"data": [minimal]}),
    ] {
        let tracks = parse::parse_daily_songs(&body);
        assert_eq!(tracks.len(), 1, "shape failed: {body}");
        assert_eq!(tracks[0].id, 5);
    }

    for empty in [
        json!({}),
        json!([]),
        json!({"data": null}),
        json!({"data": "not-object"}),
        json!({"data": {"dailySongs": null}}),
        json!({"data": {"dailySongs": [{"id": 0, "name": "x"}]}}),
        json!({"songs": [1, 2, 3]}),
    ] {
        assert!(parse::parse_daily_songs(&empty).is_empty(), "{empty}");
    }
}

#[test]
fn personal_fm_parse_data_array_and_wrappers() {
    let fm = json!({
        "code": 200,
        "data": [
            {
                "id": 2001,
                "name": "FM One",
                "ar": [{"id": 1, "name": "A"}],
                "al": {
                    "id": 2,
                    "name": "Al",
                    "picUrl": "https://p1.music.126.net/fm.jpg"
                },
                "dt": 180000,
                "fee": 0
            },
            {
                "id": 2002,
                "name": "FM Two",
                "artists": [{"id": 3, "name": "B"}],
                "album": {"id": 4, "name": "Alb"},
                "duration": 190000,
                "picUrl": "https://p2.music.126.net/fm2.jpg"
            },
            {"id": 0, "name": "bad"}
        ]
    });
    let tracks = parse::parse_personal_fm(&fm);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].id, 2001);
    assert_eq!(tracks[0].title, "FM One");
    assert_eq!(tracks[0].album.as_ref().map(|a| a.name.as_str()), Some("Al"));
    assert_eq!(
        tracks[0].cover_url.as_deref(),
        Some("https://p1.music.126.net/fm.jpg")
    );
    assert_eq!(tracks[0].duration_ms, 180000);
    assert_eq!(tracks[1].id, 2002);
    assert_eq!(tracks[1].artists[0].name, "B");
    assert_eq!(
        tracks[1].cover_url.as_deref(),
        Some("https://p2.music.126.net/fm2.jpg")
    );

    let minimal = json!({
        "id": 6,
        "name": "FM",
        "ar": [{"id": 1, "name": "A"}],
        "al": {"id": 2, "name": "Al"},
        "dt": 1000
    });
    for body in [
        json!({"data": [minimal]}),
        json!({"data": {"songs": [minimal]}}),
        json!({"data": {"recommend": [minimal]}}),
        json!({"songs": [minimal]}),
        json!({"recommend": [minimal]}),
        json!({"result": [minimal]}),
    ] {
        let tracks = parse::parse_personal_fm(&body);
        assert_eq!(tracks.len(), 1, "shape failed: {body}");
        assert_eq!(tracks[0].id, 6);
    }

    for empty in [
        json!({}),
        json!([]),
        json!({"data": null}),
        json!({"data": []}),
        json!({"data": "not-array"}),
        json!({"data": {"songs": null}}),
        json!({"result": [{"id": 0}]}),
    ] {
        assert!(parse::parse_personal_fm(&empty).is_empty(), "{empty}");
    }
}

#[test]
fn new_commands_debug_redacts_url_and_classifies_scoped_and_dedup() {
    let cover = Command::FetchPlaylistCover {
        playlist_id: 77,
        url: Some("https://p1.music.126.net/p.jpg?param=64y64&token=SECRET".to_string()),
        refresh: false,
    };
    let text = format!("{cover:?}");
    assert!(!text.contains("SECRET"), "{text}");
    assert!(!text.contains("token="), "{text}");
    assert!(!text.contains("param=64y64"), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    assert!(text.contains("playlist_id: 77"), "{text}");
    assert!(text.contains("refresh: false"), "{text}");

    assert!(format!("{:?}", Command::RecommendedPlaylists { limit: 20 })
        .contains("RecommendedPlaylists"));
    assert!(format!("{:?}", Command::DailySongs).contains("DailySongs"));
    assert!(format!("{:?}", Command::PersonalFm).contains("PersonalFm"));

    assert!(Command::RecommendedPlaylists { limit: 30 }.is_scoped());
    assert!(Command::DailySongs.is_scoped());
    assert!(Command::PersonalFm.is_scoped());
    assert!(Command::FetchPlaylistCover {
        playlist_id: 1,
        url: None,
        refresh: false
    }
    .is_scoped());

    assert_eq!(
        Command::FetchPlaylistCover {
            playlist_id: 5,
            url: None,
            refresh: false
        }
        .dedup_key()
        .as_deref(),
        Some("playlist_cover:5")
    );
    assert_eq!(
        Command::FetchPlaylistCover {
            playlist_id: 5,
            url: None,
            refresh: true
        }
        .dedup_key(),
        None
    );
    assert_eq!(Command::DailySongs.dedup_key(), None);
    assert_eq!(Command::PersonalFm.dedup_key(), None);
    assert_eq!(Command::RecommendedPlaylists { limit: 30 }.dedup_key(), None);

    // Business code 302 (login required) maps like 301.
    assert_eq!(parse::map_business_code(302, ""), ProviderError::NotAuthenticated);
}

#[test]
fn liked_ids_parse_accepts_common_shapes_and_normalizes() {
    let expected = vec![3, 42, 9001];
    for body in [
        json!({ "ids": [42, 3, 42, 0, -5, "9001"] }),
        json!({ "code": 200, "data": { "ids": [3, 42, "9001", null, 1.5, true] } }),
        json!({ "data": [9001, 3, 42, -1, "0", "bad"] }),
        json!([42, 3, 9001]),
    ] {
        assert_eq!(parse::parse_liked_ids(&body), expected, "shape failed: {body}");
    }
    for empty in [
        json!({}),
        json!(null),
        json!([]),
        json!({ "ids": [] }),
        json!({ "ids": null, "data": { "ids": null } }),
        json!({ "data": "not-array" }),
        json!({ "ids": [0, -1, "nope", null] }),
    ] {
        assert!(parse::parse_liked_ids(&empty).is_empty(), "{empty}");
    }
}

#[test]
fn liked_commands_debug_is_plain_and_leaks_nothing() {
    assert_eq!(format!("{:?}", Command::LikedSongs), "LikedSongs");
    let set = format!(
        "{:?}",
        Command::SetSongLike {
            track_id: 42,
            like: true
        }
    );
    assert!(set.contains("SetSongLike"), "{set}");
    assert!(set.contains("track_id: 42"), "{set}");
    assert!(set.contains("like: true"), "{set}");
    assert!(!set.contains("http"), "{set}");
    assert!(!set.contains("uid"), "{set}");
    assert_eq!(Command::LikedSongs.dedup_key(), None);
    assert_eq!(
        Command::SetSongLike {
            track_id: 42,
            like: false
        }
        .dedup_key(),
        None
    );
    assert!(!Command::LikedSongs.is_scoped());
    assert!(!Command::SetSongLike {
        track_id: 42,
        like: true
    }
    .is_scoped());
}

#[test]
fn playlist_cover_cache_store_atomic_replace_and_ext_inference() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    assert_eq!(
        cache.playlist_cover_path(77, "JPG"),
        cache.covers_dir().join("playlists/77.jpg")
    );
    assert!(cache.find_playlist_cover(77).is_none());

    let jpeg = b"\xFF\xD8\xFF\xE0rest-of-playlist-jpeg";
    let (path, size) = cache::store_playlist_cover(&cache, 77, "jpg", jpeg).unwrap();
    assert_eq!(path, cache.playlist_cover_path(77, "jpg"));
    assert_eq!(size, jpeg.len() as u64);
    assert_eq!(
        cache.find_playlist_cover(77),
        Some((path.clone(), "jpg".to_string()))
    );
    assert_eq!(fs::read(&path).unwrap(), jpeg);
    let tmp_entries = fs::read_dir(cache.tmp_dir()).map(|it| it.count()).unwrap_or(0);
    assert_eq!(tmp_entries, 0, "atomic write leaves no .part behind");

    // Changing extension atomically replaces the stale variant.
    let png = b"\x89PNG\r\n\x1a\nrest-of-playlist-png";
    let (png_path, _) = cache::store_playlist_cover(&cache, 77, "png", png).unwrap();
    assert_eq!(png_path, cache.playlist_cover_path(77, "png"));
    assert!(!path.exists(), "stale jpg playlist cover removed");
    assert_eq!(fs::read(&png_path).unwrap(), png);

    // Empty bytes are rejected without creating a file or temp leftover.
    assert!(matches!(
        cache::store_playlist_cover(&cache, 78, "jpg", b""),
        Err(ProviderError::Storage { .. })
    ));
    assert!(!cache.playlist_cover_path(78, "jpg").exists());
    assert!(cache.find_playlist_cover(78).is_none());
    let tmp_entries = fs::read_dir(cache.tmp_dir()).map(|it| it.count()).unwrap_or(0);
    assert_eq!(tmp_entries, 0);

    // Cache usage includes playlist covers (recursive covers/ size).
    let extra_bytes = b"RIFFxxxxWEBPpayload";
    let extra = cache.playlist_cover_path(79, "webp");
    cache::write_atomic(&extra, extra_bytes, None).unwrap();
    // The stale jpg variant was removed by the png replacement, so usage is
    // the surviving png + the extra webp cover.
    assert_eq!(
        cache::cache_usage_bytes(&cache),
        (png.len() + extra_bytes.len()) as u64
    );

    // Extension inference: magic bytes > Content-Type > URL path; query is ignored.
    assert_eq!(
        cache::infer_image_ext(b"\xFF\xD8\xFF\xE0x", Some("image/png"), "https://x/a.png"),
        Some("jpg")
    );
    assert_eq!(
        cache::infer_image_ext(b"\x89PNG\r\n\x1a\nx", None, "https://x/a.jpg"),
        Some("png")
    );
    assert_eq!(cache::infer_image_ext(b"RIFFxxxxWEBP", None, ""), Some("webp"));
    assert_eq!(
        cache::infer_image_ext(b"unknown bytes", Some("image/jpeg; charset=binary"), "https://x/a.png"),
        Some("jpg")
    );
    assert_eq!(
        cache::infer_image_ext(b"unknown bytes", Some("IMAGE/PNG"), ""),
        Some("png")
    );
    assert_eq!(
        cache::infer_image_ext(b"unknown bytes", Some("image/webp"), ""),
        Some("webp")
    );
    // Binary payload with an unknown magic falls back to the URL path.
    let unknown_binary = b"\x00\x01\x02\x03";
    assert_eq!(
        cache::infer_image_ext(unknown_binary, None, "https://p1.music.126.net/a.jpg?param=64y64"),
        Some("jpg")
    );
    assert_eq!(
        cache::infer_image_ext(unknown_binary, None, "https://p1.music.126.net/a.jpeg?x=a.png"),
        Some("jpg")
    );
    assert_eq!(
        cache::infer_image_ext(
            unknown_binary,
            None,
            "https://p1.music.126.net/a.webp?imageView&thumbnail=1.jpg"
        ),
        Some("webp")
    );
    // A query parameter must never supply the extension.
    assert_eq!(
        cache::infer_image_ext(
            unknown_binary,
            None,
            "https://p1.music.126.net/noext?param=64y64.png"
        ),
        None
    );
    // Markup/text payloads and content types are rejected even with a .jpg URL.
    assert_eq!(
        cache::infer_image_ext(b"plain text", Some("text/html"), "https://p1.music.126.net/page"),
        None
    );
    assert_eq!(
        cache::infer_image_ext(b"plain text", Some("text/html"), "https://p1.music.126.net/a.jpg"),
        None
    );
    assert_eq!(
        cache::infer_image_ext(
            unknown_binary,
            Some("application/json"),
            "https://p1.music.126.net/a.jpg"
        ),
        None
    );
    assert_eq!(
        cache::infer_image_ext(
            b"<html>error</html>",
            None,
            "https://p1.music.126.net/a.jpg"
        ),
        None
    );
    assert_eq!(
        cache::infer_image_ext(b"plain ascii", None, "https://p1.music.126.net/a.jpg"),
        None
    );
}

#[test]
fn playlist_covers_are_cleaned_evicted_and_cleared_like_track_covers() {
    let dir = tempdir().unwrap();
    let cache = CacheLayout::new(dir.path());
    let old = days_ago(40);
    let fresh = b"\xFF\xD8\xFF\xE0fresh-playlist-cover";

    // Old playlist cover 70 (unprotected) and old playlist cover 71 (protected),
    // plus a fresh playlist cover 72.
    let old_unprotected = cache.playlist_cover_path(70, "jpg");
    cache::store_playlist_cover(&cache, 70, "jpg", b"\xFF\xD8\xFF\xE0old").unwrap();
    set_mtime(&old_unprotected, old);
    let old_protected = cache.playlist_cover_path(71, "jpg");
    cache::store_playlist_cover(&cache, 71, "jpg", b"\xFF\xD8\xFF\xE0old").unwrap();
    set_mtime(&old_protected, old);
    let fresh_path = cache.playlist_cover_path(72, "jpg");
    cache::store_playlist_cover(&cache, 72, "jpg", fresh).unwrap();

    let settings = OnlineSettings {
        cache_max_mb: 1024,
        cache_max_age_days: 30,
        ..OnlineSettings::default()
    };
    let protected: HashSet<i64> = [71].into_iter().collect();
    let report = cache::cleanup_cache(&cache, &settings, &protected, SystemTime::now()).unwrap();
    assert!(!old_unprotected.exists(), "old unprotected playlist cover evicted");
    assert!(old_protected.exists(), "protected playlist cover survives");
    assert!(fresh_path.exists(), "fresh playlist cover survives");
    assert!(report.skipped_active_files >= 1);
    assert_eq!(report.remaining_bytes, cache::cache_usage_bytes(&cache));

    // Size-budget eviction also sees playlist covers (oldest first).
    let small = OnlineSettings {
        cache_max_mb: 1,
        cache_max_age_days: 0,
        ..OnlineSettings::default()
    };
    let big_path = cache.playlist_cover_path(73, "jpg");
    cache::write_atomic(&big_path, &vec![1u8; 800 * 1024], None).unwrap();
    let bigger_path = cache.playlist_cover_path(74, "jpg");
    cache::write_atomic(&bigger_path, &vec![2u8; 800 * 1024], None).unwrap();
    set_mtime(&big_path, SystemTime::now() - Duration::from_secs(200));
    set_mtime(&bigger_path, SystemTime::now() - Duration::from_secs(100));
    let report = cache::cleanup_cache(&cache, &small, &HashSet::new(), SystemTime::now()).unwrap();
    assert!(report.removed_bytes > 0);
    assert!(
        cache::cache_usage_bytes(&cache) <= 1024 * 1024,
        "playlist covers count toward the cache budget"
    );

    // clear_cache removes unprotected playlist covers, protects numeric ids in
    // protected_tracks, and prunes the empty covers/playlists directory.
    let clear_keep = cache.playlist_cover_path(81, "jpg");
    cache::store_playlist_cover(&cache, 81, "jpg", b"\xFF\xD8\xFF\xE0keep").unwrap();
    let clear_drop = cache.playlist_cover_path(82, "jpg");
    cache::store_playlist_cover(&cache, 82, "jpg", b"\xFF\xD8\xFF\xE0drop").unwrap();
    let keep: HashSet<i64> = [81].into_iter().collect();
    let report = cache::clear_cache(&cache, &keep, SystemTime::now());
    assert!(clear_keep.exists(), "protected playlist cover kept");
    assert!(!clear_drop.exists(), "unprotected playlist cover cleared");
    assert!(report.removed_bytes >= 4);
    assert!(report.remaining_bytes > 0);

    let report = cache::clear_cache(&cache, &HashSet::new(), SystemTime::now());
    assert!(!clear_keep.exists());
    assert!(
        !cache.playlist_covers_dir().exists(),
        "empty playlist cover directory pruned after clearing"
    );
    assert_eq!(report.remaining_bytes, 0);
}

#[test]
fn worker_serves_playlist_cover_cache_hits_and_gates_offline_misses() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());
    let cache = CacheLayout::new(&paths.cache_dir);
    let jpeg = b"\xFF\xD8\xFF\xE0playlist-jpeg";
    cache::store_playlist_cover(&cache, 77, "jpg", jpeg).unwrap();

    let mut service = OnlineService::start(paths.clone(), local_settings(false)).unwrap();

    // Cache hit is served while disabled and without a URL.
    let id = service
        .send(Command::FetchPlaylistCover {
            playlist_id: 77,
            url: None,
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled playlist cover cache hit");
    match response_of(&events, id) {
        Ok(Response::PlaylistCover(cover)) => {
            assert!(cover.cache_hit);
            assert_eq!(cover.playlist_id, 77);
            assert_eq!(cover.path, cache.playlist_cover_path(77, "jpg"));
            assert_eq!(cover.size, jpeg.len() as u64);
            assert_eq!(cover.file_type, "jpg");
        }
        other => panic!("expected cached playlist cover, got {other:?}"),
    }

    // Miss (or refresh) requires enabled before any network access.
    let id = service
        .send(Command::FetchPlaylistCover {
            playlist_id: 78,
            url: Some("https://p1.music.126.net/p.jpg".into()),
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled playlist cover miss");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    let id = service
        .send(Command::FetchPlaylistCover {
            playlist_id: 77,
            url: Some("https://p1.music.126.net/p.jpg".into()),
            refresh: true,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "disabled playlist cover refresh");
    assert!(matches!(response_of(&events, id), Err(ProviderError::NotEnabled)));

    // Invalid id is rejected before touching cache/settings.
    let id = service
        .send(Command::FetchPlaylistCover {
            playlist_id: 0,
            url: Some("https://p1.music.126.net/p.jpg".into()),
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "invalid playlist id");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::InvalidInput { field: "playlist_id", .. })
    ));

    service.shutdown();
}

#[test]
fn worker_login_required_and_disabled_read_commands_do_not_hit_network() {
    let dir = tempdir().unwrap();
    let paths = test_paths(dir.path());

    // Enabled but logged out: daily songs / personal FM fail auth locally.
    let mut service = OnlineService::start(paths.clone(), local_settings(true)).unwrap();
    let id = service.send(Command::DailySongs).unwrap();
    let events = collect_until_response(&service, id, "daily songs unauthenticated");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::NotAuthenticated)
    ));

    let id = service.send(Command::PersonalFm).unwrap();
    let events = collect_until_response(&service, id, "personal fm unauthenticated");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::NotAuthenticated)
    ));

    // Playlist cover miss without a URL is an error, not a network request.
    let id = service
        .send(Command::FetchPlaylistCover {
            playlist_id: 55,
            url: None,
            refresh: false,
        })
        .unwrap();
    let events = collect_until_response(&service, id, "playlist cover missing url");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::NotFound { .. })
    ));
    service.shutdown();

    // Disabled: recommended playlists are gated before any network request.
    let mut disabled = OnlineService::start(paths, local_settings(false)).unwrap();
    let id = disabled
        .send(Command::RecommendedPlaylists { limit: 10 })
        .unwrap();
    let events = collect_until_response(&disabled, id, "disabled recommended playlists");
    assert!(matches!(
        response_of(&events, id),
        Err(ProviderError::NotEnabled)
    ));
    disabled.shutdown();
}

