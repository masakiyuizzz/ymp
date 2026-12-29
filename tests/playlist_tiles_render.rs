//! Offscreen smoke for the playlist tile wall: the online "My playlists"
//! shelf renders square covers with captions at every breakpoint, plain and
//! inside the frame.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ymp")
}

fn render_env(home: &Path, width: u16, height: u16, envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(bin());
    command
        .arg("--render")
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("YM_CONFIG_DIR")
        .env_remove("YMP_DEBUG")
        .env_remove("YMP_RENDER_VIEW")
        .env_remove("YMP_RENDER_OVERLAY")
        .env_remove("YMP_RENDER_HELP")
        .env_remove("YMP_RENDER_SCENE")
        .env_remove("YMP_RENDER_SECTION")
        .env("YMP_AUDIO_VIRTUAL", "1")
        .env("YMP_RENDER_W", width.to_string())
        .env("YMP_RENDER_H", height.to_string());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.stdin(Stdio::null()).output().expect("run ymp --render")
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn frame_text(out: &Output) -> String {
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!text.contains('\u{1b}'), "an offscreen frame must not emit a single escape: {text}");
    text
}

#[test]
fn offscreen_online_playlist_tiles_render_square_covers_with_captions() {
    let home = tempfile::tempdir().expect("temp home");
    let cases: [(u16, u16, &str); 5] = [
        (132, 44, "layout: L 132x44"),
        (110, 30, "layout: M 110x30"),
        (80, 24, "layout: S 80x24"),
        (60, 20, "layout: C 60x20"),
        (46, 12, "layout: XS 46x12"),
    ];
    for (width, height, geometry) in cases {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "online_logged_in")]);
        let text = frame_text(&out);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), height as usize + 3, "{width}x{height}: {text}");
        assert!(text.contains(geometry), "{width}x{height}: missing {geometry} in {text}");
        // Every framed row stays inside the requested width (no horizontal overflow).
        for (row, line) in lines[1..=height as usize].iter().enumerate() {
            assert!(line.starts_with('|') && line.ends_with('|'), "{width}x{height} row {row}: {line:?}");
            assert!(line.chars().count() <= width as usize + 2, "{width}x{height} row {row}: {line:?}");
        }
        let c = compact(&text);
        // Tabs, account strip and load-more note survive next to the grid.
        for needle in ["我的歌单", "夜航船", "↓更多", "每日推荐"] {
            assert!(c.contains(needle), "{width}x{height}: missing {needle}: {c}");
        }
        // No misleading "API missing" copy anywhere in the frame.
        assert!(!c.contains("接口尚未提供") && !c.contains("APIpending"), "{width}x{height}: {c}");
        // Half-block cover art is drawn for the tiles.
        let art = text.matches('▀').count() + text.matches('█').count() + text.matches('▒').count();
        assert!(art >= 6, "{width}x{height}: cover art looks empty ({art} glyphs)");
        if width >= 60 {
            // Two caption rows fit: every playlist name, creator and count show.
            for needle in ["深夜驾驶", "通勤钢琴", "晚风来信", "夜航船·14首", "夜航船·8首", "夜航船·12首"] {
                assert!(c.contains(needle), "{width}x{height}: missing {needle}: {c}");
            }
            // The selected tile keeps the cover-wall marker and leaves the next
            // column untouched (captions are clipped to their slot).
            assert!(text.contains('▍'), "{width}x{height}: selection marker missing: {text}");
        } else {
            // XS 46x12: compact strip shows the square blocks and the selected
            // playlist's title + count inline, never the old multi-row list.
            assert!(c.contains("深夜驾驶") && c.contains("14首"), "{width}x{height}: {c}");
            assert!(text.contains('▍'), "{width}x{height}: selection marker missing: {text}");
        }
    }
}

#[test]
fn offscreen_online_playlist_tiles_keep_other_scenes_intact() {
    let home = tempfile::tempdir().expect("temp home");
    // Logged-out online room still shows the guest cards and the My playlists tab.
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_SCENE", "online")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("网易云未登录") && c.contains("每日推荐") && c.contains("我的歌单"), "{c}");
}

#[test]
fn offscreen_online_recommended_daily_radio_scenes_render_at_every_breakpoint() {
    let home = tempfile::tempdir().expect("temp home");
    let cases: [(u16, u16, &str); 5] = [
        (132, 44, "layout: L 132x44"),
        (110, 30, "layout: M 110x30"),
        (80, 24, "layout: S 80x24"),
        (60, 20, "layout: C 60x20"),
        (46, 12, "layout: XS 46x12"),
    ];
    for (width, height, geometry) in cases {
        // Recommended tab (guest): real playlist grid, no login modal, no placeholder.
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "online_recommended")]);
        let text = frame_text(&out);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), height as usize + 3, "{width}x{height}: {text}");
        assert!(text.contains(geometry), "{width}x{height}: missing {geometry} in {text}");
        for (row, line) in lines[1..=height as usize].iter().enumerate() {
            assert!(line.starts_with('|') && line.ends_with('|'), "{width}x{height} row {row}: {line:?}");
            assert!(line.chars().count() <= width as usize + 2, "{width}x{height} row {row}: {line:?}");
        }
        let c = compact(&text);
        for needle in ["推荐歌单", "每日雷达"] {
            assert!(c.contains(needle), "{width}x{height}: missing {needle}: {c}");
        }
        assert!(
            !c.contains("尚未接入") && !c.contains("暂未接入") && !c.contains("接口尚未提供"),
            "{width}x{height}: old placeholder copy: {c}"
        );
        assert!(!c.contains("网易云未登录（游客）"), "{width}x{height}: recommended tab replaced by the guest gate: {c}");
        let art = text.matches('▀').count() + text.matches('█').count() + text.matches('▒').count();
        assert!(art >= 6, "{width}x{height}: cover art looks empty ({art} glyphs)");
        if width >= 60 {
            for needle in ["每日雷达", "私人雷达", "清晨低空", "网易云·20首"] {
                assert!(c.contains(needle), "{width}x{height}: missing {needle}: {c}");
            }
        } else {
            assert!(c.contains("20首"), "{width}x{height}: compact count missing: {c}");
        }

        // Daily tab (logged in): real prompt, no old "not wired" copy.
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "online_daily")]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height} daily: {text}");
        let c = compact(&text);
        assert!(c.contains("每日推荐"), "{width}x{height} daily: {c}");
        assert!(!c.contains("尚未接入") && !c.contains("暂未接入") && !c.contains("接口尚未提供"), "{width}x{height} daily: {c}");
        assert!(c.contains("Enter打开"), "{width}x{height} daily: {c}");
        if width >= 60 {
            assert!(c.contains("每日6:00更新"), "{width}x{height} daily: {c}");
            assert!(c.contains("曲目在打开页面中查看与播放"), "{width}x{height} daily: {c}");
        }

        // Radio tab (logged in): real prompt, no old "not wired" copy.
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "online_radio")]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height} radio: {text}");
        let c = compact(&text);
        assert!(c.contains("私人漫游"), "{width}x{height} radio: {c}");
        assert!(!c.contains("尚未接入") && !c.contains("暂未接入") && !c.contains("接口尚未提供"), "{width}x{height} radio: {c}");
        assert!(c.contains("Enter开始"), "{width}x{height} radio: {c}");
        if width >= 60 {
            assert!(c.contains("持续推荐"), "{width}x{height} radio: {c}");
            assert!(c.contains("曲目在打开页面中查看与播放"), "{width}x{height} radio: {c}");
        }
    }
}
