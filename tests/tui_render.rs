//! Process-level smoke for the offscreen `--render` entry of the Midnight
//! Broadcast TUI: no terminal, no daemon, no graphics, so the frame has to come
//! out as plain text with a geometry line.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ymp")
}

fn render(home: &Path, width: u16, height: u16) -> Output {
    render_env(home, width, height, &[])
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
        .env("YMP_AUDIO_VIRTUAL", "1")
        .env("YMP_RENDER_W", width.to_string())
        .env("YMP_RENDER_H", height.to_string());
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .stdin(Stdio::null())
        .output()
        .expect("run ymp --render")
}

#[test]
fn offscreen_render_prints_a_plain_wide_frame() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render(home.path(), 132, 44);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        !text.contains('\u{1b}'),
        "an offscreen frame must not emit a single escape: {text}"
    );
    assert!(text.contains("layout: W1 x H1"), "{text}");
    assert!(text.contains("columns=2"), "{text}");
    assert!(text.contains("QUEUE"), "collapsed queue bar is drawn: {text}");
    assert!(text.contains("Demo track 0"), "track info is drawn: {text}");
    assert!(text.contains("proto=off"), "{text}");
    // Every row plus the two frame borders and the geometry line.
    assert_eq!(text.lines().count(), 44 + 3, "{text}");
}

#[test]
fn offscreen_render_falls_back_to_the_too_small_page() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render(home.path(), 40, 10);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        !text.contains('\u{1b}'),
        "an offscreen frame must not emit a single escape: {text}"
    );
    assert!(text.contains("46x12"), "the minimum size is stated: {text}");
    assert!(text.contains("40x10"), "the current size is stated: {text}");
    assert!(text.contains("layout: W7 x H5"), "{text}");
    assert!(text.contains("columns=0"), "{text}");
    assert_eq!(text.lines().count(), 10 + 3, "{text}");
}

#[test]
fn offscreen_render_settings_page_and_46x12_are_plain() {
    let home = tempfile::tempdir().expect("temp home");
    let out = render_env(home.path(), 80, 24, &[("YMP_RENDER_VIEW", "settings")]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!text.contains('\u{1b}'), "settings frame must be plain: {text}");
    assert_eq!(text.lines().count(), 24 + 3, "{text}");
    assert!(text.contains("Theme"), "settings page title: {text}");
    assert!(text.contains("kitty_z"), "kitty_z hint present: {text}");
    assert!(!text.contains("▴ 队列"), "queue bar hidden in settings: {text}");

    let out = render_env(home.path(), 46, 12, &[]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!text.contains('\u{1b}'), "46x12 frame must be plain: {text}");
    assert!(text.contains("layout: W6 x H4"), "{text}");
    assert!(text.contains("columns=2"), "{text}");
    assert!(
        text.contains('\u{25b4}') && text.contains('列'),
        "collapsed queue bar visible: {text}"
    );
}

#[test]
fn offscreen_render_file_picker_overlays_are_plain_and_complete() {
    let home = tempfile::tempdir().expect("temp home");
    let backgrounds = home.path().join(".config/ym/ymp/backgrounds");
    std::fs::create_dir_all(backgrounds.join("pics")).unwrap();
    image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]))
        .save(backgrounds.join("sky.png"))
        .unwrap();
    std::fs::write(home.path().join("notes.txt"), b"x").unwrap();
    for overlay in ["file_picker_image", "file_picker_folder"] {
        for (width, height) in [(132u16, 44u16), (80, 24), (46, 12)] {
            let out = render_env(
                home.path(),
                width,
                height,
                &[("YMP_RENDER_OVERLAY", overlay)],
            );
            assert!(
                out.status.success(),
                "{overlay} {width}x{height} stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(
                !text.contains('\u{1b}'),
                "{overlay} {width}x{height} must stay plain: {text}"
            );
            assert_eq!(
                text.lines().count(),
                height as usize + 3,
                "{overlay} {width}x{height}: {text}"
            );
            let compact = text
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_lowercase();
            if overlay == "file_picker_image" {
                assert!(
                    compact.contains("背景图片") || compact.contains("choosebackgroundimage"),
                    "{overlay} {width}x{height} title missing: {text}"
                );
            } else {
                assert!(
                    compact.contains("曲库文件夹") || compact.contains("chooselibraryfolder"),
                    "{overlay} {width}x{height} title missing: {text}"
                );
            }
            assert!(
                compact.contains("取消") || compact.contains("cancel"),
                "{overlay} {width}x{height} cancel button missing: {text}"
            );
        }
    }

    // A missing backgrounds directory still falls back to home without failing.
    let empty_home = tempfile::tempdir().expect("temp home");
    let out = render_env(
        empty_home.path(),
        80,
        24,
        &[("YMP_RENDER_OVERLAY", "file_picker_image")],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!text.contains('\u{1b}'), "picker fallback must be plain: {text}");
    assert_eq!(text.lines().count(), 24 + 3, "{text}");
}
