//! Process-level render smoke for the W12B backdrop configuration UI:
//! custom slot image rows, live progress-bar preview, background library,
//! mini yazi upload picker, upload / rename naming modal, delete confirmation,
//! and the backdrop-only preview mode. No terminal, no escapes.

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
        .env_remove("YMP_RENDER_BG_SLOT")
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
    text
}

fn png(path: &Path, rgb: [u8; 3]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    image::RgbImage::from_pixel(8, 8, image::Rgb(rgb))
        .save(path)
        .unwrap();
}

fn seed_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("temp home");
    let backgrounds = home.path().join(".config/ym/ymp/backgrounds");
    std::fs::create_dir_all(&backgrounds).unwrap();
    png(&backgrounds.join("city-night.png"), [12, 40, 90]);
    png(&backgrounds.join("forest.jpg"), [20, 120, 40]);
    std::fs::write(backgrounds.join("notes.txt"), b"not an image").unwrap();
    std::fs::create_dir_all(backgrounds.join("pics")).unwrap();
    std::fs::create_dir_all(backgrounds.join(".kitty")).unwrap();
    png(&backgrounds.join(".kitty/bgpreset-secret.png"), [1, 2, 3]);
    // External folder used as the upload source when needed.
    png(&home.path().join("incoming/holiday.webp"), [200, 80, 10]);
    home
}

fn write_config(home: &Path, body: &str) {
    let dir = home.join(".config/ym/ymp");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), body).unwrap();
}

fn frame_rows<'a>(text: &'a str, height: u16) -> Vec<&'a str> {
    text.lines().skip(1).take(height as usize).collect()
}

/// Terminal column of a character at byte index `byte` inside a rendered row
/// (the leading wrapper `|` sits at column 0).
fn col_in_row(row: &str, byte: usize) -> usize {
    row[..byte.min(row.len())].chars().count()
}

/// Assert a centred bordered panel exists inside the frame, is no wider /
/// taller than `max_w` x `max_h`, and never replaces the whole window.
fn assert_bounded_panel(text: &str, width: u16, height: u16, max_w: u16, max_h: u16) {
    let rows = frame_rows(text, height);
    let top_idx = rows
        .iter()
        .position(|row| row.contains('╭'))
        .unwrap_or_else(|| panic!("no panel top border in {text}"));
    let bottom_idx = rows
        .iter()
        .position(|row| row.contains('╰'))
        .unwrap_or_else(|| panic!("no panel bottom border in {text}"));
    let top = rows[top_idx];
    let top_l = top.find('╭').unwrap();
    let top_r = top.find('╮').unwrap_or_else(|| panic!("open top border: {top:?}"));
    let left_col = col_in_row(top, top_l);
    let right_col = col_in_row(top, top_r);
    let panel_w = right_col - left_col + 1;
    let panel_h = bottom_idx - top_idx + 1;
    assert!(
        panel_w <= max_w as usize,
        "panel too wide ({panel_w} > {max_w}): {top:?}"
    );
    assert!(
        panel_h <= max_h as usize,
        "panel too tall ({panel_h} > {max_h})"
    );
    assert!(
        panel_w < width as usize && panel_h < height as usize,
        "panel must stay smaller than the {width}x{height} window: {panel_w}x{panel_h}"
    );
    assert!(top_idx > 0, "panel is not full-window (top row is chrome): {top:?}");
    let dashes: String = top[top_l + '╭'.len_utf8()..top_r].chars().collect();
    assert!(!dashes.is_empty() && dashes.chars().all(|c| c == '─'), "broken top border: {top:?}");
    let bottom = rows[bottom_idx];
    let bottom_l = bottom.find('╰').unwrap_or_else(|| panic!("swallowed bottom-left: {bottom:?}"));
    let bottom_r = bottom.find('╯').unwrap_or_else(|| panic!("swallowed bottom-right: {bottom:?}"));
    assert_eq!(col_in_row(bottom, bottom_l), left_col, "bottom-left misaligned: {bottom:?}");
    assert_eq!(col_in_row(bottom, bottom_r), right_col, "bottom-right misaligned: {bottom:?}");
    let bottom_dashes: String = bottom[bottom_l + '╰'.len_utf8()..bottom_r].chars().collect();
    assert!(
        !bottom_dashes.is_empty() && bottom_dashes.chars().all(|c| c == '─'),
        "broken bottom border: {bottom:?}"
    );
    assert!(bottom_idx > top_idx + 2, "panel too short");
    // Centred horizontally (allow ±1 for odd remainder).
    let centre = layout_centre(width) as i64;
    let panel_centre = ((left_col + right_col) / 2) as i64;
    assert!(
        (centre - panel_centre).abs() <= 1,
        "panel not centred: centre={centre} panel={panel_centre}"
    );
}

fn layout_centre(width: u16) -> usize {
    // The rendered rows carry one leading wrapper column (`|`).
    (width as usize + 1) / 2
}

#[test]
fn appearance_renders_custom_image_rows_preview_row_and_progress_preview() {
    let home = seed_home();
    write_config(
        home.path(),
        "[graphics]\nbackground_normal_image = \"city-night.png\"\nbackground_stage_image = \"forest.jpg\"\n",
    );
    // L / M / S / C show all rows, the preview row and the live progress preview.
    for (width, height) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20)] {
        let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", "settings")]);
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        for needle in [
            "正常背景图",
            "city-night.png",
            "舞台背景图",
            "forest.jpg",
            "适应方式",
            "实时预览·scale·1:24/4:46",
            "Enter只看背景·长按本行预览",
        ] {
            assert!(
                c.contains(&compact(needle)),
                "{width}x{height}: missing {needle:?}: {c}"
            );
        }
        // The backdrop sliders replace the old dim combo row: dim labels and
        // values show at every breakpoint; more sliders scroll in at M+.
        assert!(c.contains("正常变暗") && c.contains("舞台变暗"), "{width}x{height}: slider rows missing: {c}");
        assert!(c.contains("35%") && c.contains("50%"), "{width}x{height}: slider values missing: {c}");
        if width >= 80 {
            for needle in ["正常缩放", "舞台缩放", "正常X", "舞台X", "正常Y", "舞台Y"] {
                assert!(c.contains(needle), "{width}x{height}: missing slider {needle:?}: {c}");
            }
        }
        // The 21-row appearance section only fits the preview row on M/L
        // without scrolling (S/C keep it reachable via scroll).
        if width >= 110 {
            assert!(c.contains("背景预览"), "{width}x{height}: preview row should be visible: {c}");
        }
        assert!(
            !c.contains("background_normal_image") && !c.contains("kitty_z"),
            "{width}x{height}: config keys must stay out of the TUI"
        );
        // The live preview row carries played + head glyphs.
        assert!(text.contains('●'), "{width}x{height}: progress preview head missing");
        assert!(text.contains('━'), "{width}x{height}: progress preview track missing");
    }

    // XS: compact single-line progress preview (style name + bar), rows scroll.
    let out = render_env(home.path(), 46, 12, &[("YMP_RENDER_SCENE", "settings")]);
    let text = frame_text(&out);
    assert_eq!(text.lines().count(), 12 + 3, "{text}");
    let c = compact(&text);
    assert!(c.contains("正常背景图") && c.contains("city-night.png"), "{c}");
    assert!(c.contains("scale"), "compact preview style name: {c}");
    let last_rows = frame_rows(&text, 12);
    let preview_line = last_rows[10];
    assert!(
        preview_line.contains('━') && preview_line.contains('●'),
        "XS compact progress preview: {preview_line:?}"
    );
    let xs_rows = frame_rows(&text, 12);
    assert!(
        !xs_rows[1..].iter().any(|row| row.contains('…')),
        "XS appearance keeps key info: {c}"
    );

    // Progress style changes redraw the live preview: bar uses █, minimal uses ─ + ●.
    let preview_row = |frame: &str| -> String {
        let lines: Vec<&str> = frame.lines().collect();
        let cap = lines
            .iter()
            .position(|line| compact(line).contains("实时预览"))
            .expect("preview caption");
        lines.get(cap + 1).copied().unwrap_or("").to_string()
    };
    let scale_frame = frame_text(&render_env(
        home.path(),
        132,
        44,
        &[("YMP_RENDER_SCENE", "settings")],
    ));
    write_config(
        home.path(),
        "[graphics]\nbackground_normal_image = \"city-night.png\"\n[ui]\nprogress_style = \"bar\"\n",
    );
    let bar_frame = frame_text(&render_env(
        home.path(),
        132,
        44,
        &[("YMP_RENDER_SCENE", "settings")],
    ));
    assert!(
        compact(&bar_frame).contains("实时预览·bar·1:24/4:46"),
        "{}",
        compact(&bar_frame)
    );
    let bar_row = preview_row(&bar_frame);
    assert!(bar_row.contains('█'), "bar preview row: {bar_row:?}");
    assert_ne!(preview_row(&scale_frame), bar_row, "preview must change with the style");
    write_config(
        home.path(),
        "[ui]\nprogress_style = \"minimal\"\ntime_format = \"mm:ss\"\n",
    );
    let min_frame = frame_text(&render_env(
        home.path(),
        132,
        44,
        &[("YMP_RENDER_SCENE", "settings")],
    ));
    let min_row = preview_row(&min_frame);
    assert!(
        min_row.contains('●') && !min_row.contains('█') && !min_row.contains('━'),
        "minimal preview row: {min_row:?}"
    );
    assert!(
        compact(&min_frame).contains("实时预览·minimal·01:24/04:46"),
        "style name + sample time: {}",
        compact(&min_frame)
    );
}

#[test]
fn background_library_panel_is_bounded_readable_and_lists_only_images() {
    let home = seed_home();
    for (width, height, max_w, max_h) in [
        (132u16, 44u16, 64u16, 16u16),
        (110, 30, 64, 16),
        (80, 24, 64, 16),
        (60, 20, 56, 16),
        (46, 12, 42, 8),
    ] {
        let out = render_env(
            home.path(),
            width,
            height,
            &[("YMP_RENDER_SCENE", "settings_bg_library")],
        );
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        for needle in ["背景库·正常背景", "city-night.png", "forest.jpg"] {
            assert!(
                c.contains(&compact(needle)),
                "{width}x{height}: missing {needle:?}: {c}"
            );
        }
        assert!(!c.contains("notes.txt"), "{width}x{height}: non-images hidden: {c}");
        assert!(!c.contains(".kitty") && !c.contains("pics"), "{width}x{height}: dirs hidden: {c}");
        assert!(
            c.contains("Enter选") || c.contains("Enter应用"),
            "{width}x{height}: missing Enter hint: {c}"
        );
        assert!(c.contains("Esc返回"), "{width}x{height}: missing Esc 返回 hint: {c}");
        assert!(c.contains("当前"), "{width}x{height}: in-use marker missing: {c}");
        assert_bounded_panel(&text, width, height, max_w, max_h);
    }
    // Stage slot library title carries the stage label.
    let out = render_env(
        home.path(),
        110,
        30,
        &[
            ("YMP_RENDER_SCENE", "settings_bg_library"),
            ("YMP_RENDER_BG_SLOT", "stage"),
        ],
    );
    let c = compact(&frame_text(&out));
    assert!(c.contains("背景库·舞台背景"), "{c}");
    assert!(c.contains("Enter应用") && c.contains("u上传") && c.contains("r重命名") && c.contains("d删除"), "{c}");
}

#[test]
fn mini_upload_picker_is_centered_smaller_than_the_window_and_keeps_its_list() {
    let home = seed_home();
    let cases: [(u16, u16, u16, u16); 5] = [
        (132, 44, 72, 18),
        (110, 30, 72, 18),
        (80, 24, 72, 18),
        (60, 20, 56, 16),
        (46, 12, 42, 8),
    ];
    for (width, height, max_w, max_h) in cases {
        let out = render_env(
            home.path(),
            width,
            height,
            &[("YMP_RENDER_SCENE", "settings_bg_upload")],
        );
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        assert!(c.contains("上传背景图片"), "{width}x{height}: title missing: {c}");
        assert!(
            c.contains("city-night.png") || width <= 46,
            "{width}x{height}: list row missing: {c}"
        );
        assert!(
            c.contains("取消") || c.contains("cancel"),
            "{width}x{height}: cancel affordance missing: {c}"
        );
        if width >= 60 {
            // Wide panels (inner body >= 54 cols) get the preview column; the
            // default selection is the "pics" folder, shown as directory info.
            assert!(
                c.contains("预览"),
                "{width}x{height}: preview column header missing: {c}"
            );
            assert!(
                c.contains("目录"),
                "{width}x{height}: selected folder kind missing from preview: {c}"
            );
        } else {
            assert!(
                !c.contains("预览"),
                "{width}x{height}: XS panel must not show the preview column: {c}"
            );
            assert!(
                !text.contains('▀'),
                "{width}x{height}: XS panel must not paint preview pixels"
            );
        }
        assert_bounded_panel(&text, width, height, max_w, max_h);
    }
    // At L the picker stays around 72x18, never the full Ctrl+O page (130x42).
    let text = frame_text(&render_env(
        home.path(),
        132,
        44,
        &[("YMP_RENDER_SCENE", "settings_bg_upload")],
    ));
    let rows = frame_rows(&text, 44);
    let border_rows: Vec<&str> = rows.iter().copied().filter(|row| row.contains('╭') || row.contains('╰')).collect();
    assert_eq!(border_rows.len(), 2, "exactly one mini panel: {border_rows:?}");
    let top_idx = rows.iter().position(|row| row.contains('╭')).unwrap();
    let bottom_idx = rows.iter().position(|row| row.contains('╰')).unwrap();
    assert_eq!(bottom_idx - top_idx + 1, 18, "mini picker height is capped at 18 rows");
    // The settings page (opaque) still sits behind the upload picker.
    assert!(compact(&text).contains("上传背景图片"));
}

#[test]
fn mini_upload_picker_preview_column_shows_selected_image_and_xs_omits_it() {
    // Fresh home whose backgrounds/ holds only an image: the upload picker
    // opens there and the first non-parent row (selected by default) is the
    // image itself, so the preview column shows its name, size and pixels.
    let home = tempfile::tempdir().expect("temp home");
    let backgrounds = home.path().join(".config/ym/ymp/backgrounds");
    std::fs::create_dir_all(&backgrounds).unwrap();
    png(&backgrounds.join("holiday.png"), [200, 80, 10]);

    for (width, height, max_w, max_h) in [
        (132u16, 44u16, 72u16, 18u16),
        (110, 30, 72, 18),
        (80, 24, 72, 18),
        (60, 20, 56, 16),
    ] {
        let out = render_env(
            home.path(),
            width,
            height,
            &[("YMP_RENDER_SCENE", "settings_bg_upload")],
        );
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        for needle in ["上传背景图片", "预览", "holiday.png", "8×8", "取消"] {
            assert!(
                c.contains(&compact(needle)),
                "{width}x{height}: missing {needle:?}: {c}"
            );
        }
        // Offscreen renders on the non-Kitty backend: the preview column falls
        // back to the half-block pixel preview inside its image box.
        assert!(
            text.contains('▀'),
            "{width}x{height}: half-block preview pixels missing"
        );
        assert_bounded_panel(&text, width, height, max_w, max_h);
    }

    // XS 46x12 (42x8 panel, inner body 40): no preview column, no pixels, and
    // the list still fits inside the bounded mini panel.
    let out = render_env(
        home.path(),
        46,
        12,
        &[("YMP_RENDER_SCENE", "settings_bg_upload")],
    );
    let text = frame_text(&out);
    assert_eq!(text.lines().count(), 12 + 3);
    let c = compact(&text);
    assert!(c.contains("上传背景图片"), "{c}");
    assert!(c.contains("holiday.png"), "{c}");
    assert!(c.contains("取消"), "{c}");
    assert!(!c.contains("预览"), "XS panel must not show a preview column: {c}");
    assert!(!text.contains('▀'), "XS panel must not paint preview pixels: {c}");
    assert_bounded_panel(&text, 46, 12, 42, 8);
}

#[test]
fn naming_modal_renders_prefilled_stem_fixed_extension_and_hints() {
    let home = seed_home();
    for (width, height) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
        let out = render_env(
            home.path(),
            width,
            height,
            &[("YMP_RENDER_SCENE", "settings_bg_name_upload")],
        );
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        for needle in ["上传背景图片·命名", "来源：city-night.png", "city-night.png", "Enter确认", "Esc返回"] {
            assert!(
                c.contains(&compact(needle)),
                "{width}x{height}: missing {needle:?}: {c}"
            );
        }
        assert_bounded_panel(&text, width, height, 60, 10);
    }
    // Rename modal prefills the current stem and shows the original file name.
    for (width, height) in [(132u16, 44u16), (60, 20), (46, 12)] {
        let out = render_env(
            home.path(),
            width,
            height,
            &[("YMP_RENDER_SCENE", "settings_bg_rename")],
        );
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        for needle in ["重命名背景图片", "原名：city-night.png", "city-night.png", "Enter确认", "Esc返回"] {
            assert!(
                c.contains(&compact(needle)),
                "{width}x{height}: missing {needle:?}: {c}"
            );
        }
        assert_bounded_panel(&text, width, height, 60, 10);
    }
}

#[test]
fn delete_confirmation_panel_is_bounded_with_confirm_and_cancel_chips() {
    let home = seed_home();
    for (width, height, max_w, max_h) in [(132u16, 44u16, 56u16, 9u16), (80, 24, 56, 9), (46, 12, 42, 9)] {
        let out = render_env(
            home.path(),
            width,
            height,
            &[("YMP_RENDER_SCENE", "settings_bg_delete")],
        );
        let text = frame_text(&out);
        assert_eq!(text.lines().count(), height as usize + 3, "{width}x{height}");
        let c = compact(&text);
        for needle in ["删除背景图片", "确定删除city-night.png", "Enter删除", "Esc取消"] {
            assert!(
                c.contains(&compact(needle)),
                "{width}x{height}: missing {needle:?}: {c}"
            );
        }
        if width >= 80 {
            assert!(c.contains("被背景槽引用时会同时清除"), "{c}");
        }
        assert_bounded_panel(&text, width, height, max_w, max_h);
    }
}

#[test]
fn preview_mode_shows_only_the_backdrop_without_any_chrome() {
    let home = seed_home();
    write_config(
        home.path(),
        "[graphics]\nbackground_normal_image = \"city-night.png\"\nbackground_stage_image = \"forest.jpg\"\n",
    );
    for scene in ["bg_preview", "bg_preview_stage"] {
        for (width, height) in [(132u16, 44u16), (110, 30), (80, 24), (60, 20), (46, 12)] {
            let out = render_env(home.path(), width, height, &[("YMP_RENDER_SCENE", scene)]);
            let text = frame_text(&out);
            assert_eq!(text.lines().count(), height as usize + 3, "{scene} {width}x{height}");
            let c = compact(&text);
            // Non-Kitty render backend: plain bg.base + the entry hint line.
            let slot_word = if scene == "bg_preview_stage" { "舞台背景" } else { "正常背景" };
            assert!(
                c.contains(&format!("{slot_word}·Esc/s退出")),
                "{scene} {width}x{height}: preview hint missing: {c}"
            );
            for chrome in [
                "设置SETTINGS",
                "正在播放",
                "改动即时生效",
                "正常背景图",
                "舞台背景图",
                "实时预览",
                "主题midnight",
                "config.toml",
            ] {
                assert!(
                    !c.contains(&compact(chrome)),
                    "{scene} {width}x{height}: chrome leaked into preview: {chrome}"
                );
            }
            // Only the bottom hint row carries text; every other row is blank.
            let rows = frame_rows(&text, height);
            for (index, row) in rows.iter().enumerate() {
                let body = row.trim_start_matches('|').trim_end_matches('|').trim();
                if index as u16 == height - 1 {
                    let hint = compact(body);
                    assert!(
                        hint.contains("Esc"),
                        "{scene} {width}x{height}: hint row: {body:?}"
                    );
                } else {
                    assert!(body.is_empty(), "{scene} {width}x{height}: row {index} not blank: {body:?}");
                }
            }
            assert!(!text.contains('\u{1b}'));
        }
    }
}

#[test]
fn legacy_full_page_picker_scene_is_unchanged_by_the_mini_picker() {
    let home = seed_home();
    let out = render_env(
        home.path(),
        132,
        44,
        &[("YMP_RENDER_SCENE", "file_picker_image")],
    );
    let text = frame_text(&out);
    let c = compact(&text);
    assert!(c.contains("选择背景图片"), "Ctrl+O-style picker keeps its title: {c}");
    // The global picker keeps filling the window (unlike the in-settings one).
    let rows = frame_rows(&text, 44);
    let top_idx = rows.iter().position(|row| row.contains('╭')).expect("border");
    assert_eq!(top_idx, 1, "full-page picker starts on row 1: {rows:?}");
}
