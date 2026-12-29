//! Process-level smoke for the offscreen `--render` entry of the Cloud II
//! TUI: no terminal, no daemon, no graphics escapes.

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
fn offscreen_home_renders_plain_at_every_breakpoint() {
    let home = tempfile::tempdir().expect("temp home");
    let cases: [(u16, u16, &str, u16); 5] = [
        (132, 44, "layout: L 132x44 transport_rows=4", 6),
        (110, 30, "layout: M 110x30 transport_rows=4", 6),
        (80, 24, "layout: S 80x24 transport_rows=4", 5),
        (60, 20, "layout: C 60x20 transport_rows=3", 3),
        (46, 12, "layout: XS 46x12 transport_rows=3", 4),
    ];
    for (width, height, geometry, wall_cols) in cases {
        let out = render_env(home.path(), width, height, &[]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}: {text}");
        assert!(text.contains(geometry), "{width}x{height}: missing {geometry} in {text}");
        let c = compact(&text);
        assert!(c.contains("ymp"), "{width}x{height}: brand missing");
        assert!(c.contains("本地") && c.contains("网易云"), "{width}x{height}: source capsule missing");
        assert!(c.contains("Demotrack0") || c.contains("Demotrack"), "{width}x{height}: now playing missing");
        assert!(c.contains("⏮"), "{width}x{height}: transport controls missing");
        // Cover wall shows several cards horizontally.
        let art_glyphs = text.matches('▀').count() + text.matches('▓').count();
        assert!(art_glyphs >= wall_cols as usize, "{width}x{height}: cover wall looks empty");
        assert!(c.contains("proto=off"), "{width}x{height}: proto label");
    }
}

#[test]
fn offscreen_render_falls_back_to_the_too_small_page() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 40, 10, &[]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("终端窗口过小"), "{c}");
    assert!(c.contains("46×12"), "the minimum size is stated: {c}");
    assert!(c.contains("40×10"), "the current size is stated: {c}");
    assert!(text.contains("layout: TOO_SMALL 40x10"), "{text}");
    assert_eq!(text.lines().count(), 10 + 3, "{text}");
}

#[test]
fn offscreen_stage_shows_cover_spectrum_lyrics_and_hints() {
    let home = tempfile::tempdir().expect("temp home");
    for (width, height) in [(132u16, 44u16), (80, 24), (46, 12)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "stage")]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}: {text}");
        let c = compact(&text);
        assert!(c.contains("正在播放"), "{width}x{height}: playing bar");
        if width >= 60 {
            assert!(c.contains("舞台"), "{width}x{height}: breadcrumb");
        }
        // The right column is lyrics only: no stale tab copy at any size.
        assert!(
            !c.contains("可视化") && !c.contains("封面氛围"),
            "{width}x{height}: stale stage tabs: {c}"
        );
        assert!(c.contains("把没说完的话写进歌里"), "{width}x{height}: lyric line");
        let title_needle = if width >= 60 { "Demotrack0" } else { "Demotrac" };
        assert!(c.contains(title_needle), "{width}x{height}: title");
        assert!(c.contains("1:13/3:00"), "{width}x{height}: time");
        // New info controls: favorite + quality chips, volume row/readout.
        assert!(c.contains("收藏"), "{width}x{height}: favorite chip: {c}");
        assert!(c.contains("音质"), "{width}x{height}: quality chip: {c}");
        if width >= 60 {
            assert!(c.contains("音量"), "{width}x{height}: volume row label: {c}");
        } else {
            assert!(c.contains("70%"), "{width}x{height}: compact volume readout: {c}");
        }
        assert!(
            c.contains('●') || c.contains('━') || c.contains('─'),
            "{width}x{height}: volume slider glyphs: {c}"
        );
        assert!(c.contains("proto=off"));
        assert!(text.contains("cover=Some"), "{width}x{height}: cover rect registered");
    }
}

#[test]
fn offscreen_stage_states_empty_lyrics_and_cover_off_are_plain() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_SCENE", "no_lyrics")]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("暂无歌词"), "{c}");
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "cover_off")]);
    let text = frame_text(&out);
    assert!(text.contains("cover=None"), "cover hidden: {text}");
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "paused")]);
    let text = frame_text(&out);
    assert!(compact(&text).contains("已暂停"), "{text}");
}

#[test]
fn offscreen_settings_page_has_all_sections_and_live_preview() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "settings")]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert_eq!(text.lines().count(), 44 + 3, "{text}");
    assert!(c.contains("设置SETTINGS") && c.contains("改动即时生效"), "{c}");
    for section in ["1外观", "2歌词", "3频谱", "4在线", "5播放", "6缓存", "7键位"] {
        assert!(c.contains(section), "settings section missing {section}: {c}");
    }
    assert!(c.contains("~/.config/ym/ymp/config.toml"), "config path footer");
    assert!(!c.contains("spectrum_style"), "config keys stay out of the TUI");
    // Spectrum section shows the live preview tray.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "settings"), ("YMP_RENDER_SECTION", "3")]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("实时预览"), "preview caption: {c}");
    assert!(c.contains("caps") && c.contains("32频段"), "preview summary: {c}");
    let glyphs = text.matches('█').count() + text.matches('▅').count() + text.matches('▇').count();
    assert!(glyphs > 20, "preview tray should draw spectrum glyphs");
    // Narrow settings use numeric chips and stay plain.
    let out = render_env(home.path(), 46, 12, &[("YMP_RENDER_SCENE", "settings"), ("YMP_RENDER_SECTION", "3")]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("1234567"), "numeric chips: {c}");
    assert!(c.contains("实时预览"), "narrow live preview: {c}");
    assert_eq!(text.lines().count(), 12 + 3);
}

#[test]
fn offscreen_settings_playback_shows_equalizer_across_breakpoints() {
    let home = tempfile::tempdir().expect("temp home");
    let scene = [("YMP_RENDER_SCENE", "settings"), ("YMP_RENDER_SECTION", "5")];
    // L (132x44) and M (110x30): the whole playback section fits — 8 base
    // rows plus the 13 equalizer rows (toggle, 9 presets, preamp, 10 bands).
    for (width, height) in [(132u16, 44u16), (110, 30)] {
        let out = render_env(home.path(), width, height, &scene);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        assert!(
            c.contains("5/7·播放"),
            "{width}x{height}: playback section header missing: {c}"
        );
        for needle in [
            "均衡器", "开", "关", "预设", "平直", "流行", "摇滚", "爵士", "古典", "低音", "高音",
            "人声", "自定义", "前级增益", "31Hz", "62Hz", "125Hz", "250Hz", "500Hz", "1kHz",
            "2kHz", "4kHz", "8kHz", "16kHz", "+0dB",
        ] {
            assert!(c.contains(needle), "{width}x{height}: missing {needle:?}: {c}");
        }
        assert!(
            text.contains('●') && text.contains('━') && text.contains('─'),
            "{width}x{height}: equalizer slider glyphs missing"
        );
        assert_eq!(
            text.matches("+0 dB").count(),
            11,
            "{width}x{height}: preamp + 10 bands each show +0 dB"
        );
    }
    // S (80x24): the 18-row window (one row reserved for the footer rule)
    // shows equalizer / preset / preamp and bands 31 Hz .. 2 kHz.
    let out = render_env(home.path(), 80, 24, &scene);
    let text = frame_text(&out);
    assert_eq!(text.lines().count(), 24 + 3, "{text}");
    let c = compact(&text);
    for needle in [
        "均衡器", "预设", "平直", "流行", "摇滚", "爵士", "古典", "低音", "前级增益", "31Hz",
        "62Hz", "125Hz", "250Hz", "500Hz", "1kHz", "2kHz", "+0dB",
    ] {
        assert!(c.contains(needle), "80x24 missing {needle:?}: {c}");
    }
    for hidden in ["4kHz", "8kHz", "16kHz", "高音", "自定义"] {
        assert!(!c.contains(hidden), "80x24 should keep {hidden:?} out of the window: {c}");
    }
    assert!(
        text.contains('●') && text.contains('━') && text.contains('─'),
        "80x24 slider glyphs missing"
    );
    // No equalizer row overflows; only the S left-nav captions ellipsize.
    for line in text.lines() {
        for label in [
            "均衡器", "预设", "前级增益", "31 Hz", "62 Hz", "125 Hz", "250 Hz", "500 Hz",
            "1 kHz", "2 kHz",
        ] {
            if let Some(pos) = line.find(label) {
                assert!(
                    !line[pos..].contains('…'),
                    "80x24 equalizer row truncated: {line:?}"
                );
            }
        }
    }
    // C (60x20): the 13-row window shows the preamp and the first two bands.
    let out = render_env(home.path(), 60, 20, &scene);
    let text = frame_text(&out);
    assert_eq!(text.lines().count(), 20 + 3, "{text}");
    let c = compact(&text);
    for needle in ["均衡器", "预设", "平直", "古典", "前级增益", "31Hz", "62Hz", "+0dB"] {
        assert!(c.contains(needle), "60x20 missing {needle:?}: {c}");
    }
    assert!(!c.contains("125Hz"), "60x20 should keep 125 Hz out of the window: {c}");
    assert!(text.contains('●') && text.contains('━'), "60x20 slider glyphs missing");
    // XS (46x12): no escape / overflow, and the first playback rows scroll in
    // the four two-line slots (the equalizer rows are reachable by scrolling).
    let out = render_env(home.path(), 46, 12, &scene);
    let text = frame_text(&out);
    assert_eq!(text.lines().count(), 12 + 3, "{text}");
    let rows = frame_rows(&text, 12);
    assert_eq!(rows.len(), 12);
    let c = compact(&text);
    assert!(c.contains("5/7"), "XS section counter missing: {c}");
    assert!(c.contains("默认模式") && c.contains("音量"), "XS first playback rows missing: {c}");
    assert!(
        rows[1..].iter().all(|row| !row.contains('…')),
        "XS settings rows must not overflow: {c}"
    );
}

#[test]
fn offscreen_layers_and_modals_render_their_key_text() {
    let home = tempfile::tempdir().expect("temp home");
    let cases: [(&str, &str, u16, u16); 13] = [
        ("queue", "队列1/3", 132, 44),
        ("queue_empty", "队列是空的", 80, 24),
        ("downloads", "下载与缓存", 132, 44),
        ("menu", "菜单", 132, 44),
        ("lyrics_options", "歌词选项", 132, 44),
        ("spectrum_options", "频谱选项", 132, 44),
        ("search", "Demo", 80, 24),
        ("search_empty", "没有找到匹配的曲目", 80, 24),
        ("help", "帮助·键位", 132, 44),
        ("guide", "终端安装引导", 80, 24),
        ("palette", "输入命令", 132, 44),
        ("login", "登录·网易云音乐", 110, 30),
        ("confirm", "清空队列", 80, 24),
    ];
    for (scene, needle, width, height) in cases {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{scene} {width}x{height}");
        let c = compact(&text);
        assert!(c.contains(needle), "{scene} {width}x{height}: missing {needle}: {c}");
        assert!(c.contains("Esc"), "{scene}: missing Esc affordance");
    }
    // The lyric options sheet uses the shared 7-row source, including the
    // font-size row, at the full L breakpoint.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "lyrics_options")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("歌词选项") && c.contains("字号") && c.contains("显示歌词"), "lyrics options rows: {c}");
    // Online home placeholder and empty / scanning states.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "online")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("网易云未登录") && c.contains("登录后解锁"), "{c}");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_SCENE", "empty")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("曲库是空的") && c.contains("Ctrl+O"), "{c}");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_SCENE", "scanning")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("正在扫描曲库"), "{c}");
}

#[test]
fn offscreen_queue_sheet_keeps_the_transport_visible() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "queue")]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("⏮") && c.contains("本地·FLAC"), "transport stays visible with a sheet: {c}");
    // The sheet header and its rows are on the right half; the left room remains.
    assert!(c.contains("继续听CONTINUE"), "home stays visible behind the sheet");
    assert!(c.contains("叠1"), "layer badge in the sheet header");
}

#[test]
fn offscreen_file_picker_pages_are_plain_and_complete() {
    let home = tempfile::tempdir().expect("temp home");
    let backgrounds = home.path().join(".config/ym/ymp/backgrounds");
    std::fs::create_dir_all(backgrounds.join("pics")).unwrap();
    image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30])).save(backgrounds.join("sky.png")).unwrap();
    std::fs::write(home.path().join("notes.txt"), b"x").unwrap();
    for scene in ["file_picker_image", "file_picker_folder"] {
        for (width, height) in [(132u16, 44u16), (80, 24), (46, 12)] {
            let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
            let text = frame_text(&out);
            assert_eq!(text.lines().count(), height as usize + 3, "{scene} {width}x{height}");
            let c = compact(&text);
            if scene == "file_picker_image" {
                assert!(c.contains("选择背景图片") || c.contains("Choosebackgroundimage"), "{scene} {width}x{height}: {c}");
            } else {
                assert!(c.contains("选择曲库文件夹") || c.contains("Chooselibraryfolder"), "{scene} {width}x{height}: {c}");
            }
            assert!(c.contains("取消") || c.contains("cancel"), "{scene} {width}x{height}: cancel button missing");
        }
    }
    let empty_home = tempfile::tempdir().expect("temp home");
    let out = render_env(empty_home.path(), 80, 24, &[("YMP_RENDER_SCENE", "file_picker_image")]);
    let text = frame_text(&out);
    assert_eq!(text.lines().count(), 24 + 3, "{text}");
}

#[test]
fn legacy_render_env_vars_still_select_scenes() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_HELP", "1")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("帮助·键位"), "{c}");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_VIEW", "settings")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("设置SETTINGS"), "{c}");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_OVERLAY", "menu")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("菜单"), "{c}");
}

#[test]
fn offscreen_online_scenes_render_their_key_text() {
    let home = tempfile::tempdir().expect("temp home");
    let cases: [(&str, &[&str]); 17] = [
        ("online_logged_in", &["夜航船", "深夜驾驶", "通勤钢琴", "14 首", "每日推荐"]),
        ("online_recommended", &["推荐歌单", "每日雷达", "私人雷达"]),
        ("online_daily", &["每日推荐", "Enter 打开今日推荐"]),
        ("online_radio", &["私人漫游", "Enter 开始漫游"]),
        ("online", &["网易云未登录", "登录网易云", "登录后解锁"]),
        ("online_expired", &["已过期", "重新登录", "本地曲库不受影响"]),
        ("online_disabled", &["网易云音乐未启用", "登录并启用"]),
        ("online_search", &["晚风来信", "陈默与潮汐", "[云]", "4 / 48"]),
        ("online_playlist", &["深夜驾驶", "播放全部", "下载全部", "晚风来信"]),
        ("online_album", &["晚风来信", "专辑", "播放全部"]),
        ("online_artist", &["陈默与潮汐", "晚风来信", "热歌"]),
        ("online_detail_confirm", &["下载全部", "不自动加入曲库", "Enter 下载"]),
        ("online_downloads", &["下载与缓存", "已用", "完成", "失败", "已下载"]),
        ("online_error_modal", &["版权限制", "在你的地区暂无版权", "远程错误不会自动跳歌", "r 重试"]),
        ("online_queue", &["[云]", "缓存 62%", "下一首在线 · 预取 58%", "FLAC · lossless"]),
        ("online_stage", &["晚风来信", "缓存 62%", "正在播放"]),
        ("online_settings", &["sky", "隐私与免责声明", "已登录", "下载与缓存"]),
    ];
    for (scene, needles) in cases {
        let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", scene)]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), 44 + 3, "{scene}: {text}");
        let c = compact(&text);
        for needle in needles {
            let needle_c = compact(needle);
            assert!(c.contains(&needle_c), "{scene}: missing {needle:?}: {c}");
        }
    }
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "online_cache_settings")]);
    let c = compact(&frame_text(&out));
    for needle in ["重试失败项", "清理下载", "打开缓存目录", "打开下载目录", "进行中 2"] {
        assert!(c.contains(&compact(needle)), "online_cache_settings missing {needle}: {c}");
    }
}

#[test]
fn offscreen_login_tabs_render_qr_and_never_leak_secrets() {
    let home = tempfile::tempdir().expect("temp home");
    // Idle QR tab: nothing is fetched until the user asks for a code.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "login")]);
    let c = compact(&frame_text(&out));
    assert!(c.contains("登录·网易云音乐") && c.contains("按r获取登录二维码"), "{c}");
    assert!(c.contains("二维码") && c.contains("邮箱密码") && c.contains("短信验证") && c.contains("Cookie导入"), "{c}");
    // Waiting-scan QR: half-block matrix + steps + no key material.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "login_qr_wait")]);
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("等待扫码") && c.contains("1打开网易云音乐App") && c.contains("2扫一扫确认登录"), "{c}");
    assert!(c.contains("5分钟内有效·不写入日志") && c.contains("仅登录后启用在线·凭据只存本机"), "{c}");
    let glyphs = text.matches('█').count() + text.matches('▀').count() + text.matches('▄').count();
    assert!(glyphs > 80, "QR half-block matrix missing: {glyphs}");
    // Email: password is masked and never rendered.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "login_email")]);
    let text = frame_text(&out);
    assert!(!text.contains("secret"), "password leaked: {text}");
    let c = compact(&text);
    assert!(c.contains("you@example.com") && c.contains("••••••") && c.contains("Enter登录"), "{c}");
    // SMS: captcha masked, cooldown visible.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "login_sms")]);
    let text = frame_text(&out);
    assert!(!text.contains("123456"), "captcha leaked: {text}");
    let c = compact(&text);
    assert!(c.contains("13800001234") && c.contains("••••••") && c.contains("重新发送") && c.contains("42s"), "{c}");
    // Cookie: never rendered in clear text; trusted-source note present.
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "login_cookie")]);
    let text = frame_text(&out);
    assert!(!text.contains("example-cookie-value") && !text.contains("MUSIC_U"), "cookie leaked: {text}");
    let c = compact(&text);
    assert!(c.contains("仅从可信来源粘贴") && c.contains("Enter导入"), "{c}");
}

#[test]
fn offscreen_online_and_login_scenes_are_plain_across_breakpoints() {
    let home = tempfile::tempdir().expect("temp home");
    let scenes = [
        "online", "online_logged_in", "online_recommended", "online_daily", "online_radio",
        "online_expired", "online_disabled", "online_error",
        "online_search", "online_search_guest", "online_search_empty", "online_playlist",
        "online_album", "online_artist", "online_detail_confirm", "online_downloads",
        "online_error_modal", "online_queue", "online_stage", "online_settings",
        "online_cache_settings", "login", "login_qr_wait", "login_email", "login_sms",
        "login_cookie",
    ];
    for (width, height) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
        for scene in scenes {
            let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
            let text = frame_text(&out);
            assert_eq!(text.lines().count(), height as usize + 3, "{scene} {width}x{height}: {text}");
            let c = compact(&text);
            // QR matrix never breaks the modal frame.
            if scene.starts_with("login") {
                assert!(c.contains("登录") && (c.contains("Esc取消") || c.contains("Esc")), "{scene} {width}x{height}: no login chrome: {c}");
            }
        }
    }
}

/// Terminal column of a character at byte index `byte` inside a rendered frame
/// row. `--render` prints one character per terminal cell (wide glyphs are
/// followed by their continuation space), so the character index equals the
/// terminal column; the leading wrapper `|` sits at column 0.
fn col_in_row(row: &str, byte: usize) -> usize {
    row[..byte.min(row.len())].chars().count()
}

fn frame_rows<'a>(text: &'a str, height: u16) -> Vec<&'a str> {
    text.lines().skip(1).take(height as usize).collect()
}

#[test]
fn offscreen_modals_draw_complete_borders_over_wide_underlay() {
    let home = tempfile::tempdir().expect("temp home");
    let scenes = ["login", "palette", "confirm", "error", "save", "online_error_modal"];
    for (width, height) in [(132u16, 44u16), (110, 30), (80, 24), (46, 12)] {
        for scene in scenes {
            let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
            let text = frame_text(&out);
            let rows = frame_rows(&text, height);
            assert_eq!(rows.len(), height as usize, "{scene} {width}x{height}");
            let top_idx = rows
                .iter()
                .position(|row| row.contains('╭'))
                .unwrap_or_else(|| panic!("{scene} {width}x{height}: no top border in {text}"));
            let bottom_idx = rows
                .iter()
                .position(|row| row.contains('╰'))
                .unwrap_or_else(|| panic!("{scene} {width}x{height}: no bottom border in {text}"));
            let top = rows[top_idx];
            let top_l = top.find('╭').unwrap();
            let top_r = top.find('╮').unwrap();
            let left_col = col_in_row(top, top_l);
            let right_col = col_in_row(top, top_r);
            let dashes: String = top[top_l + '╭'.len_utf8()..top_r].chars().collect();
            assert!(!dashes.is_empty(), "{scene} {width}x{height}: empty top border: {top}");
            assert!(dashes.chars().all(|c| c == '─'), "{scene} {width}x{height}: broken top border: {top}");
            let bottom = rows[bottom_idx];
            let bottom_l = bottom.find('╰').unwrap_or_else(|| panic!("{scene}: bottom-left corner swallowed: {bottom}"));
            let bottom_r = bottom.find('╯').unwrap_or_else(|| panic!("{scene}: bottom-right corner swallowed: {bottom}"));
            assert_eq!(col_in_row(bottom, bottom_l), left_col, "{scene} {width}x{height}: bottom-left misaligned: {bottom}");
            assert_eq!(col_in_row(bottom, bottom_r), right_col, "{scene} {width}x{height}: bottom-right misaligned: {bottom}");
            let bottom_dashes: String = bottom[bottom_l + '╰'.len_utf8()..bottom_r].chars().collect();
            assert!(!bottom_dashes.is_empty() && bottom_dashes.chars().all(|c| c == '─'), "{scene} {width}x{height}: broken bottom border: {bottom}");
            assert!(bottom_idx > top_idx + 2, "{scene} {width}x{height}: modal too short");
            for (offset, row) in rows[top_idx + 1..bottom_idx].iter().enumerate() {
                let cols: Vec<usize> = row
                    .char_indices()
                    .filter(|(_, c)| *c == '│')
                    .map(|(byte, _)| col_in_row(row, byte))
                    .collect();
                assert!(
                    cols.contains(&left_col) && cols.contains(&right_col),
                    "{scene} {width}x{height}: border column missing on row {}: cols={cols:?} left={left_col} right={right_col} row={row:?}",
                    top_idx + 1 + offset
                );
            }
        }
    }
}

#[test]
fn offscreen_xs_stage_and_spectrum_settings_keep_progress_controls_chips_and_preview() {
    let home = tempfile::tempdir().expect("temp home");
    // XS stage: title / progress+time / controls + 3 lyric rows.
    let out = render_env(home.path(), 46, 12, &[("YMP_RENDER_SCENE", "stage")]);
    let text = frame_text(&out);
    let rows = frame_rows(&text, 12);
    assert_eq!(rows.len(), 12);
    let progress = compact(rows[4]);
    assert!(progress.contains("1:13/3:00"), "progress/time row missing: {:?}", rows[4]);
    assert!(progress.contains('●') || progress.contains('━') || progress.contains('█'), "progress bar missing: {:?}", rows[4]);
    let controls = compact(rows[5]);
    assert!(controls.contains("⏮") && controls.contains("⏸") && controls.contains("⏭"), "control row missing: {:?}", rows[5]);
    assert!(controls.contains('%'), "compact volume widget missing: {:?}", rows[5]);
    let title = compact(rows[1]);
    assert!(title.contains("Demotrack0"), "title row missing: {:?}", rows[1]);
    assert!(title.contains("收藏"), "favorite chip missing on the title row: {:?}", rows[1]);
    let meta = compact(rows[3]);
    assert!(meta.contains("音质"), "quality chip missing on the meta row: {:?}", rows[3]);
    // Lyrics start directly under the 5-row info block (rows 6..=10).
    let lyrics = compact(&rows[6..=10].join(" "));
    assert!(lyrics.contains("把没说完的话写进歌里"), "{lyrics}");
    assert!(lyrics.contains("Writetheunsaidwordsintothis"), "{lyrics}");
    assert!(lyrics.contains("等潮水把回声带回来"), "{lyrics}");
    let hint = rows[11].trim_end_matches('|').trim_end();
    assert!(hint.contains("Space") && hint.contains("Esc"), "{hint:?}");
    assert!(!hint.ends_with('·'), "dangling separator: {hint:?}");
    // XS spectrum settings: all 8 style chips + key options + 2-row preview.
    let out = render_env(
        home.path(),
        46,
        12,
        &[("YMP_RENDER_SCENE", "settings"), ("YMP_RENDER_SECTION", "3")],
    );
    let text = frame_text(&out);
    let rows = frame_rows(&text, 12);
    let c = compact(&text);
    assert!(c.contains("设置1234567"), "title + numeric chips: {c}");
    assert!(c.contains("实时预览"), "preview caption: {c}");
    for style in ["caps", "bars", "mirror", "dots", "blocks", "wave", "vector", "rings"] {
        assert!(c.contains(style), "style chip {style} missing: {c}");
    }
    assert!(c.contains("1624324864"), "band chips: {c}");
    assert!(c.contains("行数45678"), "row chips: {c}");
    assert!(c.contains("峰值帽") && c.contains("平滑") && c.contains("镜像") && c.contains("帧率") && c.contains("启用"), "key options missing: {c}");
    assert!(rows[1..].iter().all(|row| !row.contains('…')), "XS settings lost key info to ellipsis: {c}");
    let glyphs = text
        .chars()
        .filter(|ch| matches!(ch, '█' | '▇' | '▆' | '▅' | '▄' | '▃' | '▂' | '▁' | '▀'))
        .count();
    assert!(glyphs > 10, "preview tray glyphs missing: {glyphs}");
    let hint = rows[11].trim_end_matches('|').trim_end();
    let hint_c = compact(hint);
    assert!(hint_c.contains("Esc") && (hint_c.contains("关闭") || hint_c.contains("close")), "{hint:?}");
    assert!(!hint.ends_with('·'), "dangling separator: {hint:?}");
}

#[test]
fn offscreen_help_is_complete_pretty_and_never_dangles_separators() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 132, 44, &[("YMP_RENDER_SCENE", "help")]);
    let text = frame_text(&out);
    let c = compact(&text);
    for needle in [
        "帮助·键位",
        "▍播放",
        "▍舞台与右栏",
        "▍呼出层（热键=弹窗）",
        "▍层内与列表",
        "▍会话",
        "▍焦点与鼠标",
        "Space播放/暂停",
        "Ctrl+F舞台（整窗）",
        "Ctrl+K命令面板",
        "m快捷菜单",
        "d下载与缓存（首页/舞台）",
        "Ctrl+B搜索页：切换范围",
    ] {
        assert!(c.contains(&compact(needle)), "help missing {needle:?}: {c}");
    }
    assert!(!text.contains("ctrl+f") && !text.contains("ctrl+k"), "key names should follow the design casing: {text}");
    assert!(!c.contains("…"), "132×44 help must not truncate entries: {c}");
    // Footer hint no dangling separator; same for home and the XS stage hints.
    for line in text.lines() {
        let body = line.trim_start_matches('|').trim_end_matches('|').trim_end();
        assert!(!body.ends_with('·'), "dangling separator in help footer: {line:?}");
    }
    for (scene, width, height) in [("home", 80u16, 24u16), ("stage", 46, 12), ("settings", 46, 12)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
        let text = frame_text(&out);
        for line in text.lines().take(height as usize + 3) {
            let body = line.trim_start_matches('|').trim_end_matches('|').trim_end();
            assert!(!body.ends_with('·'), "dangling separator in {scene} {width}x{height}: {line:?}");
        }
    }
    // Narrow help footers stay complete (no lost Esc/Ctrl+K info to ellipsis).
    for (width, height) in [(80u16, 24u16), (60, 20), (46, 12)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "help")]);
        let text = frame_text(&out);
        let footer = text
            .lines()
            .nth(height as usize)
            .unwrap_or_else(|| panic!("help {width}x{height}: missing footer row"));
        let body = footer.trim_start_matches('|').trim_end_matches('|').trim_end();
        assert!(!footer.contains('…'), "help {width}x{height} footer truncated: {footer:?}");
        assert!(!body.ends_with('·'), "help {width}x{height} dangling separator: {footer:?}");
        assert!(body.contains("?") || body.contains('?'), "help {width}x{height}: close key missing: {footer:?}");
    }
}

#[test]
fn offscreen_non_kitty_home_and_stage_show_background_skip_hint() {
    let home = tempfile::tempdir().expect("temp home");
    for (scene, width, height) in [("home", 80u16, 24u16), ("home", 132, 44), ("stage", 46, 12), ("stage", 80, 24)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
        let c = compact(&frame_text(&out));
        assert!(
            c.contains("当前终端不支持背景图·已跳过"),
            "{scene} {width}x{height}: missing one-line backdrop-skip hint: {c}"
        );
    }
    // Both presets set to none: no hint at all.
    let quiet = tempfile::tempdir().expect("temp home");
    let dir = quiet.path().join(".config/ym/ymp");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[graphics]\nbackground_normal = \"none\"\nbackground_stage = \"none\"\n",
    )
    .unwrap();
    for (scene, width, height) in [("home", 80u16, 24u16), ("stage", 80, 24)] {
        let out = render_env(quiet.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
        let c = compact(&frame_text(&out));
        assert!(!c.contains("当前终端不支持背景图"), "{scene}: hint should be skipped when presets are none: {c}");
    }
}

// ---- W12A: exact QR layout + sheet-style modal scrim ----------------------

/// Deterministic 33x33 matrix matching `online::demo_qr_grid`.
fn demo_qr_modules() -> Vec<bool> {
    let size = 33usize;
    let mut modules = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let finder = |ox: usize, oy: usize| {
                let dx = x as i32 - ox as i32;
                let dy = y as i32 - oy as i32;
                if dx >= 0 && dx < 7 && dy >= 0 && dy < 7 {
                    let ring = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                    let core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                    Some(ring || core)
                } else {
                    None
                }
            };
            let on = finder(0, 0)
                .or_else(|| finder(size - 7, 0))
                .or_else(|| finder(0, size - 7))
                .unwrap_or_else(|| {
                    let h = (x * 31 + y * 17 + x * y * 7) % 11;
                    h <= 4
                });
            modules.push(on);
        }
    }
    modules
}

/// Independent reference of the exact half-block QR rendering: 1 column per
/// module, 2 vertical modules per character row, `quiet` light modules around,
/// no resampling or scaling.
fn expected_qr_rows(quiet: usize) -> Vec<String> {
    let size = 33usize;
    let modules = demo_qr_modules();
    let total_w = size + quiet * 2;
    let total_h = size + quiet * 2;
    let mut rows = Vec::new();
    for row in 0..(total_h + 1) / 2 {
        let mut line = String::new();
        for x in 0..total_w {
            let dark = |y: usize| -> bool {
                if x < quiet || y < quiet {
                    return false;
                }
                let (gx, gy) = (x - quiet, y - quiet);
                if gx >= size || gy >= size {
                    return false;
                }
                modules[gy * size + gx]
            };
            line.push(match (dark(row * 2), dark(row * 2 + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        rows.push(line);
    }
    rows
}

/// Frame rows with the leading/trailing `|` wrapper removed (one char == one cell).
fn frame_bodies(text: &str, height: u16) -> Vec<String> {
    text.lines()
        .skip(1)
        .take(height as usize)
        .map(|row| {
            let body = row.strip_prefix('|').unwrap_or(row);
            body.strip_suffix('|').unwrap_or(body).to_string()
        })
        .collect()
}

fn pad_cells(row: &str, x0: usize, width: usize) -> String {
    let mut out: String = row.chars().skip(x0).take(width).collect();
    while out.chars().count() < width {
        out.push(' ');
    }
    out
}

/// Locate the exact QR block (top-left cell) in frame bodies. Leading all-space
/// quiet rows are derived from the reference; the anchor is the first real row.
fn find_qr_block(bodies: &[String], expected: &[String]) -> Option<(usize, usize)> {
    let width = expected[0].chars().count();
    let lead = expected.iter().take_while(|r| r.trim().is_empty()).count();
    let anchor: Vec<char> = expected[lead].trim_end().chars().collect();
    if anchor.is_empty() {
        return None;
    }
    for (y, row) in bodies.iter().enumerate().skip(lead) {
        let chars: Vec<char> = row.chars().collect();
        if chars.len() < anchor.len() {
            continue;
        }
        for x in 0..=(chars.len() - anchor.len()) {
            if chars[x..x + anchor.len()] == anchor[..] {
                let y0 = y - lead;
                let ok = expected.iter().enumerate().all(|(i, exp)| {
                    bodies
                        .get(y0 + i)
                        .map(|r| pad_cells(r, x, width) == *exp)
                        .unwrap_or(false)
                });
                if ok {
                    return Some((x, y0));
                }
            }
        }
    }
    None
}

/// Border columns `(top_row, bottom_row, left_col, right_col)` of the modal.
fn modal_border_bounds(rows: &[String], label: &str) -> (usize, usize, usize, usize) {
    let top = rows
        .iter()
        .position(|r| r.contains('╭'))
        .unwrap_or_else(|| panic!("{label}: no top border in frame"));
    let bottom = rows
        .iter()
        .position(|r| r.contains('╰'))
        .unwrap_or_else(|| panic!("{label}: no bottom border in frame"));
    let left = rows[top].find('╭').map(|b| rows[top][..b].chars().count()).expect("top-left corner");
    let right = rows[top].find('╮').map(|b| rows[top][..b].chars().count()).expect("top-right corner");
    (top, bottom, left, right)
}

fn assert_modal_borders_complete(rows: &[String], label: &str) -> (usize, usize, usize, usize) {
    let (top, bottom, left, right) = modal_border_bounds(rows, label);
    let top_chars: Vec<char> = rows[top].chars().collect();
    let bottom_chars: Vec<char> = rows[bottom].chars().collect();
    assert_eq!(top_chars[left], '╭', "{label}: top-left corner");
    assert_eq!(top_chars[right], '╮', "{label}: top-right corner");
    assert_eq!(bottom_chars[left], '╰', "{label}: bottom-left corner");
    assert_eq!(bottom_chars[right], '╯', "{label}: bottom-right corner");
    for x in (left + 1)..right {
        assert_eq!(top_chars[x], '─', "{label}: top border gap at x={x}");
        assert_eq!(bottom_chars[x], '─', "{label}: bottom border gap at x={x}");
    }
    for (y, row) in rows.iter().enumerate().take(bottom).skip(top + 1) {
        let chars: Vec<char> = row.chars().collect();
        assert_eq!(chars.get(left), Some(&'│'), "{label}: left border missing at row {y}");
        assert_eq!(chars.get(right), Some(&'│'), "{label}: right border missing at row {y}");
    }
    (top, bottom, left, right)
}

#[test]
fn offscreen_login_qr_is_exact_and_complete_when_it_fits() {
    let home = tempfile::tempdir().expect("temp home");
    // (width, height, quiet): 132x44 and 110x30 keep the full chrome and prefer a
    // 4-module quiet zone; 80x24 uses the compact chrome with the 2-module minimum.
    for (width, height, quiet) in [(132u16, 44u16, 4usize), (110, 30, 4), (80, 24, 2)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "login_qr_wait")]);
        let text = frame_text(&out);
        let rows = frame_bodies(&text, height);
        assert_eq!(rows.len(), height as usize, "{width}x{height}");
        let expected = expected_qr_rows(quiet);
        let qr_w = 33 + 2 * quiet;
        assert_eq!(expected.len(), (33 + 2 * quiet + 1) / 2, "rows = ceil((grid+2*quiet)/2)");
        assert!(expected.iter().all(|r| r.chars().count() == qr_w), "every QR row same width");
        let (x0, y0) = find_qr_block(&rows, &expected)
            .unwrap_or_else(|| panic!("{width}x{height}: exact {quiet}-quiet QR block not found:\n{text}"));
        // Complete, not clipped: the row right under the block is footer chrome,
        // never another QR row or a cut-off glyph.
        let below_y = y0 + expected.len();
        assert!(below_y < rows.len(), "{width}x{height}: QR block touches the terminal edge");
        let below = pad_cells(&rows[below_y], x0, qr_w);
        assert!(
            below.chars().any(|c| c != ' '),
            "{width}x{height}: footer chrome must follow the last QR row: {below:?}"
        );
        // The quiet ring columns are light (blank) on every QR row.
        for (i, row) in rows[y0..below_y].iter().enumerate() {
            let cells = pad_cells(row, x0, qr_w);
            let chars: Vec<char> = cells.chars().collect();
            assert!(chars[..quiet].iter().all(|c| *c == ' '), "{width}x{height}: left quiet row {i}");
            assert!(
                chars[qr_w - quiet..].iter().all(|c| *c == ' '),
                "{width}x{height}: right quiet row {i}"
            );
        }
        // The modal border encloses every QR row and column.
        let (top, bottom, left, right) = assert_modal_borders_complete(&rows, &format!("login_qr_wait {width}x{height}"));
        assert!(x0 > left && x0 + qr_w - 1 < right, "{width}x{height}: QR must stay inside the borders");
        assert!(y0 > top && below_y - 1 < bottom, "{width}x{height}: QR rows must stay inside the borders");
        // Right-hand notes sit at least 2 columns after the QR right edge.
        let gap_start = x0 + qr_w;
        let mut text_seen = false;
        for i in 0..expected.len() {
            let cells = pad_cells(&rows[y0 + i], gap_start, right - gap_start);
            let chars: Vec<char> = cells.chars().collect();
            assert_eq!(chars[0], ' ', "{width}x{height}: gap column 1 on QR row {i}");
            assert_eq!(chars[1], ' ', "{width}x{height}: gap column 2 on QR row {i}");
            if chars[2..].iter().any(|c| *c != ' ') {
                text_seen = true;
            }
        }
        assert!(text_seen, "{width}x{height}: explanation text missing beside the QR");
        let c = compact(&text);
        assert!(
            c.contains("等待扫码") && c.contains("1打开网易云音乐App") && c.contains("2扫一扫确认登录"),
            "{width}x{height}: {c}"
        );
        assert!(c.contains("仅登录后启用在线·凭据只存本机"), "{width}x{height}: {c}");
    }
}

#[test]
fn offscreen_login_qr_too_small_shows_hint_instead_of_partial_code() {
    let home = tempfile::tempdir().expect("temp home");
    for (width, height) in [(60u16, 20u16), (46, 12)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "login_qr_wait")]);
        let text = frame_text(&out);
        let rows = frame_bodies(&text, height);
        // Flatten wrapping/borders so a hint phrase split across lines stays contiguous.
        let flat: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '|' | '│' | '─' | '╭' | '╮' | '╰' | '╯'))
            .collect();
        let c = compact(&text);
        for needle in [
            "终端窗口过小",
            "无法完整显示二维码",
            "请放大窗口",
            "邮箱密码",
            "短信验证",
            "Cookie导入",
            "登录·网易云音乐",
            "二维码",
            "Esc取消",
        ] {
            assert!(flat.contains(&compact(needle)), "{width}x{height}: hint/chrome missing {needle:?}: {c}");
        }
        // No half-block QR glyph or QR-styled tile inside the modal.
        let (top, bottom, left, right) = assert_modal_borders_complete(&rows, &format!("login_hint {width}x{height}"));
        for row in &rows[(top + 1)..bottom] {
            let inner = pad_cells(row, left + 1, right - left - 1);
            for ch in ['█', '▀', '▄'] {
                assert!(!inner.contains(ch), "{width}x{height}: partial QR glyph {ch:?} inside modal: {inner}");
            }
        }
        // The exact QR block must not appear anywhere in the frame.
        for quiet in [2usize, 4] {
            assert!(
                find_qr_block(&rows, &expected_qr_rows(quiet)).is_none(),
                "{width}x{height}: a QR block was drawn although it cannot fit (quiet {quiet})"
            );
        }
        // All four login tabs remain visible/shortened and switchable.
        if width >= 56 {
            for tab in ["二维码", "邮箱密码", "短信验证", "Cookie导入"] {
                assert!(c.contains(&compact(tab)), "{width}x{height}: tab {tab} missing: {c}");
            }
        } else {
            for tab in ["扫码", "邮箱", "短信", "Cookie"] {
                assert!(c.contains(tab), "{width}x{height}: short tab {tab} missing: {c}");
            }
        }
    }
}

#[test]
fn offscreen_login_qr_too_small_hint_is_bilingual() {
    let home = tempfile::tempdir().expect("temp home");
    let dir = home.path().join(".config/ym/ymp");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "lang = \"en\"\n").unwrap();
    for (width, height) in [(60u16, 20u16), (46, 12)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "login_qr_wait")]);
        let text = frame_text(&out);
        let flat: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '|' | '│' | '─' | '╭' | '╮' | '╰' | '╯'))
            .collect();
        for needle in [
            "Terminal window too small for the full QR code",
            "Enlarge the window, or sign in with email / SMS code / cookie",
            "Sign in · NetEase",
        ] {
            let needle_c: String = needle.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(flat.contains(&needle_c), "{width}x{height}: EN hint missing {needle:?}: {flat}");
        }
        for tab in ["QR", "Email", "SMS", "Cookie"] {
            assert!(flat.contains(tab), "{width}x{height}: EN tab {tab} missing: {flat}");
        }
        let rows = frame_bodies(&text, height);
        for quiet in [2usize, 4] {
            assert!(
                find_qr_block(&rows, &expected_qr_rows(quiet)).is_none(),
                "{width}x{height}: EN too-small frame must not draw a QR block"
            );
        }
    }
}

#[test]
fn offscreen_modals_keep_dimmed_background_visible_outside_panel() {
    let home = tempfile::tempdir().expect("temp home");
    let scenes = ["palette", "login", "login_qr_wait", "confirm", "error", "save", "online_error_modal"];
    for (width, height) in [(132u16, 44u16), (110, 30), (80, 24)] {
        for scene in scenes {
            let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
            let text = frame_text(&out);
            let rows = frame_bodies(&text, height);
            let label = format!("{scene} {width}x{height}");
            let (top, bottom, left, right) = assert_modal_borders_complete(&rows, &label);
            // Every cell outside the panel rectangle must still carry the home room.
            let mut outer = String::new();
            for (y, row) in rows.iter().enumerate() {
                for (x, ch) in row.chars().enumerate() {
                    let inside = x >= left && x <= right && y >= top && y <= bottom;
                    if !inside {
                        outer.push(ch);
                    }
                }
            }
            let outer_compact: String = outer.chars().filter(|c| !c.is_whitespace()).collect();
            // Even the nearly full-window 80x24 QR login keeps its side gutters and
            // top bar corners (12+ glyphs); a black/cleared scrim would leave ~0.
            assert!(
                outer_compact.chars().count() >= 8,
                "{label}: background outside the modal was wiped (only {:?} left)",
                outer_compact
            );
            // The top bar stays readable behind every modal except the full-height
            // 80x24 QR login (whose modal starts on row 0 and keeps side columns).
            if !(scene == "login_qr_wait" && height == 24) {
                assert!(
                    outer_compact.contains("ymp"),
                    "{label}: top bar missing behind the modal: {outer_compact}"
                );
            }
            if scene == "palette" {
                assert!(
                    outer_compact.contains("本地") || outer_compact.contains("网易云"),
                    "{label}: home underlay missing behind Ctrl+K palette: {outer_compact}"
                );
            }
        }
    }
}
