//! Process-level CLI/daemon smoke tests. They spawn the real ymp binary with a
//! temporary HOME so no real config/state/sockets are touched, and use
//! YMP_AUDIO_VIRTUAL=1 for the headless daemon smoke so no sound card is needed.

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ymp")
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("YM_CONFIG_DIR")
        .env_remove("YMP_DEBUG")
        .env("YMP_AUDIO_VIRTUAL", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run ymp")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn write_wav(path: &Path, rate: u32, secs: f64, freq: f64) {
    let frames = (rate as f64 * secs).round() as usize;
    let mut samples: Vec<i16> = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f64 / rate as f64;
        let s = (2.0 * PI * freq * t).sin() * 0.3;
        let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        samples.push(v);
        samples.push(v);
    }
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + samples.len() * 2);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&(rate * 4).to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in &samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, buf).unwrap();
}

struct Daemon {
    child: Child,
    home: PathBuf,
    session: String,
}

impl Daemon {
    fn spawn(home: &Path, session: &str, extra: &[&str]) -> Self {
        let mut args: Vec<String> = vec![
            "--daemon-internal".to_string(),
            "--session".to_string(),
            session.to_string(),
            "--no-restore".to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        let child = Command::new(bin())
            .args(&args)
            .env("HOME", home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("YM_CONFIG_DIR")
            .env("YMP_AUDIO_VIRTUAL", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon");
        Self {
            child,
            home: home.to_path_buf(),
            session: session.to_string(),
        }
    }

    fn socket(&self) -> PathBuf {
        self.home
            .join(".local")
            .join("state")
            .join("ym")
            .join("ymp")
            .join("run")
            .join(format!("{}.sock", self.session))
    }

    fn lock(&self) -> PathBuf {
        self.home
            .join(".local")
            .join("state")
            .join("ym")
            .join("ymp")
            .join("sessions")
            .join(format!("{}.lock", self.session))
    }

    fn state(&self) -> PathBuf {
        self.home
            .join(".local")
            .join("state")
            .join("ym")
            .join("ymp")
            .join("sessions")
            .join(format!("{}.json", self.session))
    }

    fn wait_ready(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("daemon exited early with {status:?}");
            }
            if self.socket().exists() {
                let out = run(&self.home, &["--session", &self.session, "status"]);
                if out.status.code() == Some(0) {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {}
                Err(_) => return None,
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn test_home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn daemon_internal_virtual_play_status_sessions_and_quit() {
    let dir = test_home();
    let home = dir.path();
    let music = home.join("music");
    fs::create_dir_all(&music).unwrap();
    write_wav(&music.join("a.wav"), 44_100, 8.0, 440.0);

    let mut daemon = Daemon::spawn(home, "smoke", &[music.to_str().unwrap()]);
    assert!(
        daemon.wait_ready(Duration::from_secs(6)),
        "daemon did not become ready"
    );

    let out = run(home, &["--session", "smoke", "status", "--json"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).expect("status json");
    assert_eq!(status["session"], "smoke");
    assert_eq!(status["state"], "stopped");
    assert_eq!(status["queue_len"], 0);
    assert!(status.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) > 0);

    let out = run(home, &["sessions", "--json"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let sessions: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(sessions
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "smoke"));

    let out = run(
        home,
        &["--session", "smoke", "play", music.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));

    let mut saw_playing = false;
    let mut saw_position = false;
    let mut saw_track = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let out = run(home, &["--session", "smoke", "status", "--json"]);
        if out.status.success() {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                if value["state"] == "playing" {
                    saw_playing = true;
                }
                if value["position_ms"].as_u64().unwrap_or(0) > 0 {
                    saw_position = true;
                }
                if value["track"]["path"].as_str().is_some() {
                    saw_track = true;
                }
                if saw_playing && saw_position && saw_track {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_playing && saw_position && saw_track,
        "playing={saw_playing} position={saw_position} track={saw_track}"
    );

    let out = run(home, &["--session", "smoke", "volume", "55"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let out = run(home, &["--session", "smoke", "status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["volume"], 55);

    let out = run(home, &["--session", "smoke", "pause"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let out = run(home, &["--session", "smoke", "status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["state"], "paused");

    // Removed commands get a short hint and a usage exit instead of being
    // treated as library paths.
    let out = run(home, &["--session", "smoke", "mute", "on"]);
    assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));
    assert!(stderr(&out).contains("已精简移除"), "{}", stderr(&out));
    assert!(stderr(&out).contains("ymp --help"), "{}", stderr(&out));

    let out = run(home, &["--session", "smoke", "quit"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let status = daemon.wait_exit(Duration::from_secs(4));
    assert!(status.is_some(), "daemon should exit after quit");
    assert!(!daemon.socket().exists(), "socket must be removed on quit");
    assert!(!daemon.lock().exists(), "lock must be removed on quit");
    assert!(daemon.state().exists(), "snapshot should be saved on quit");

    // Hidden daemon startup flags + old alias: --daemon-internal --play ROOT
    // starts playing, and ymp --session NAME --quit stops it.
    let mut alias = Daemon::spawn(home, "alias", &["--play", music.to_str().unwrap()]);
    assert!(
        alias.wait_ready(Duration::from_secs(6)),
        "alias daemon did not become ready"
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut startup_playing = false;
    while Instant::now() < deadline {
        let out = run(home, &["--session", "alias", "status", "--json"]);
        if out.status.success() {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                if value["state"] == "playing" && value["track"]["path"].as_str().is_some() {
                    startup_playing = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(startup_playing, "--daemon-internal --play ROOT should start playing");
    let out = run(home, &["--session", "alias", "--quit"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        alias.wait_exit(Duration::from_secs(4)).is_some(),
        "daemon should exit after --quit"
    );
    assert!(!alias.socket().exists());
}

#[test]
fn cli_info_outputs_config_and_exit_codes() {
    let dir = test_home();
    let home = dir.path();

    let out = run(home, &["-v"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out).trim(), format!("ymp {}", env!("CARGO_PKG_VERSION")));

    let out = run(home, &["--version"]);
    assert_eq!(out.status.code(), Some(0));
    let version = stdout(&out);
    assert!(version.contains("MITNC-1.0"), "{version}");
    assert!(version.to_lowercase().contains("symphonia"), "{version}");
    assert!(version.contains("ALAC"), "{version}");
    assert!(version.contains("CoreAudio"), "{version}");
    assert!(version.contains("Kitty"), "{version}");
    assert!(version.contains("构建目标"), "{version}");
    assert!(version.contains("~/.config/ym/ymp/config.toml"), "{version}");
    assert!(version.contains("旧 ~/.config/ymp/config"), "{version}");
    for stale in [
        "AI 生成",
        "不提供",
        "no issue/PR support",
        "AI-generated",
        "Issues",
        "Pull Requests",
    ] {
        assert!(
            !version.contains(stale),
            "stale copy {stale:?} still present in --version: {version}"
        );
    }

    // English --version uses the same updated wording and writes no config.
    let out = run(home, &["--lang", "en", "--version"]);
    assert_eq!(out.status.code(), Some(0));
    let version_en = stdout(&out);
    assert!(version_en.contains("macOS AudioToolbox"), "{version_en}");
    assert!(version_en.contains("licence"), "{version_en}");
    assert!(
        version_en.contains("~/.config/ym/ymp/config.toml"),
        "{version_en}"
    );
    for stale in [
        "AI-generated",
        "no issue/PR support",
        "由 AI 生成",
        "issues and pull requests",
    ] {
        assert!(
            !version_en.contains(stale),
            "stale copy {stale:?} still present in --version: {version_en}"
        );
    }

    let short = run(home, &["-h"]);
    assert_eq!(short.status.code(), Some(0));
    let short_text = stdout(&short);
    let long = run(home, &["--help"]);
    assert_eq!(long.status.code(), Some(0));
    let long_text = stdout(&long);
    assert!(short_text.contains("用法"), "{short_text}");
    assert!(long_text.contains("~/.config/ym/ymp/config.toml"));
    assert!(long_text.contains("旧 ~/.config/ymp/config"));
    assert!(long_text.contains("status [--json]"));
    assert!(long_text.contains("退出码"));
    assert!(long_text.len() > short_text.len());
    for stale in ["由 AI 生成", "AI-generated", "不提供 issue", "no issue/PR support"] {
        assert!(!long_text.contains(stale), "stale help copy {stale:?}: {long_text}");
        assert!(!short_text.contains(stale), "stale short help copy {stale:?}: {short_text}");
    }

    // --lang with --help only affects this output and writes nothing.
    let cfg_file = home.join(".config/ym/ymp/config.toml");
    let out = run(home, &["--lang", "en", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("▌USAGE"));
    assert!(!cfg_file.exists(), "help must not write config");

    let out = run(home, &["--probe", "--json"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let probe: serde_json::Value = serde_json::from_slice(&out.stdout).expect("probe json");
    for key in [
        "kitty",
        "iterm",
        "light",
        "cell_w",
        "cell_h",
        "cell_detected",
        "term",
        "term_program",
        "tmux",
        "ssh",
        "audio_backend",
    ] {
        assert!(probe.get(key).is_some(), "probe JSON missing {key}: {probe}");
    }
    assert_eq!(probe["audio_backend"], "cpal/CoreAudio");
    for key in ["kitty_z", "kitty_z_index", "kitty_z_reason"] {
        assert!(probe.get(key).is_some(), "probe JSON missing {key}: {probe}");
    }
    assert!(["on", "off", "unknown"].contains(&probe["kitty_z"].as_str().unwrap()));

    let out = run(home, &["--print-default-config"]);
    assert_eq!(out.status.code(), Some(0));
    let default_cfg = stdout(&out);
    assert!(default_cfg.starts_with("# ~/.config/ym/ymp/config.toml"));
    assert!(default_cfg.contains("[playback]"));
    assert!(default_cfg.contains("lang = \"cn\""));

    // Removed startup options are rejected with a hint (exit 2).
    let out = run(home, &["--list-devices"]);
    assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));
    assert!(stderr(&out).contains("已精简移除"), "{}", stderr(&out));

    let out = run(home, &["--terminal-guide"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let guide = stdout(&out);
    assert!(guide.contains("brew install --cask kitty"), "{guide}");
    assert!(guide.contains("https://sw.kovidgoyal.net/kitty/"), "{guide}");

    // No running session: control commands exit 3 with one explanatory line.
    for args in [
        vec!["status"],
        vec!["--session", "ghost", "quit"],
        vec!["--quit"],
        vec!["volume", "50"],
    ] {
        let out = run(home, &args);
        assert_eq!(out.status.code(), Some(3), "args={args:?} stderr={}", stderr(&out));
        let line = format!("{}{}", stdout(&out), stderr(&out));
        assert!(line.lines().any(|l| !l.trim().is_empty()));
    }

    // Usage errors exit 2.
    for args in [
        vec!["seek"],
        vec!["--session", "bad/name", "status"],
        vec!["--volume", "101", "status"],
        vec!["--unknown"],
        vec!["queue", "remove", "x"],
    ] {
        let out = run(home, &args);
        assert_eq!(out.status.code(), Some(2), "args={args:?} stderr={}", stderr(&out));
    }

    // --lang writes with comment/key preservation.
    fs::create_dir_all(cfg_file.parent().unwrap()).unwrap();
    fs::write(
        &cfg_file,
        "# my comment\nlang = \"cn\" # trailing\n\n[playback]\nvolume = 65 # keep\n",
    )
    .unwrap();
    let out = run(home, &["--lang", "en"]);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let text = fs::read_to_string(&cfg_file).unwrap();
    assert!(text.contains("# my comment"), "{text}");
    assert!(text.contains("lang = \"en\" # trailing"), "{text}");
    assert!(text.contains("volume = 65 # keep"), "{text}");
    // --lang with --help does not overwrite the saved value.
    let out = run(home, &["--lang", "cn", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("用法"));
    let text = fs::read_to_string(&cfg_file).unwrap();
    assert!(text.contains("lang = \"en\""), "{text}");

    // Invalid config exits 2 naming file:line: key.
    fs::write(&cfg_file, "[playback]\nvolume = 999\n").unwrap();
    let out = run(home, &["status"]);
    assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("config.toml"), "{err}");
    assert!(err.contains("volume"), "{err}");
    assert!(err.contains(":2:"), "expected file:line: key, got {err}");

    // Legacy config migration happens on load; old file is kept.
    let dir2 = test_home();
    let home2 = dir2.path();
    let legacy = home2.join(".config/ymp/config");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, "# old header\nlang = en\n").unwrap();
    let out = run(home2, &["status"]);
    assert_eq!(out.status.code(), Some(3), "stderr={}", stderr(&out));
    let new_cfg = home2.join(".config/ym/ymp/config.toml");
    assert!(new_cfg.exists(), "migration should write the new config");
    let migrated = fs::read_to_string(&new_cfg).unwrap();
    assert!(migrated.contains("lang = \"en\""), "{migrated}");
    assert!(legacy.exists(), "legacy config must be kept");
}
