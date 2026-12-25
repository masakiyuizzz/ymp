//! PTY smoke test for the interactive TUI's mouse path: the real binary is
//! spawned on a pseudo-terminal, the terminal is driven with raw SGR mouse
//! sequences (wheel, click, double-click), and the captured output proves the
//! events reached the app state machine (redraws + playback started) and that
//! mouse capture is released again on exit.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ymp")
}

fn write_wav(path: &Path) {
    let rate = 8000u32;
    let frames = 3000usize;
    let mut samples = Vec::with_capacity(frames);
    for i in 0..frames {
        samples.push(((i as f32 * 0.08).sin() * 4000.0) as i16);
    }
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::new();
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&(rate * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        buf.extend_from_slice(&sample.to_le_bytes());
    }
    fs::write(path, buf).expect("write wav");
}

struct Pty {
    master: OwnedFd,
    child: Child,
    output: Vec<u8>,
    session: String,
    home: PathBuf,
    finished: bool,
}

impl Pty {
    fn spawn(home: &Path, music: &Path, session: &str) -> Pty {
        Self::spawn_custom(home, music, session, &[], &[])
    }

    fn spawn_custom(
        home: &Path,
        music: &Path,
        session: &str,
        extra_env: &[(&str, &str)],
        extra_args: &[&str],
    ) -> Pty {
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master_fd >= 0, "posix_openpt failed: {}", io::Error::last_os_error());
        assert_eq!(unsafe { libc::grantpt(master_fd) }, 0, "grantpt");
        assert_eq!(unsafe { libc::unlockpt(master_fd) }, 0, "unlockpt");
        let name = unsafe { libc::ptsname(master_fd) };
        assert!(!name.is_null(), "ptsname");
        let slave_path = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .expect("pts path")
            .to_string();
        let c_path = CString::new(slave_path).expect("cstring");
        let slave_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        assert!(slave_fd >= 0, "open pty slave failed");
        let ws = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe { libc::ioctl(slave_fd, libc::TIOCSWINSZ as libc::c_ulong, &ws) },
            0
        );

        // Non-blocking master so reads never stall the test.
        unsafe {
            let flags = libc::fcntl(master_fd, libc::F_GETFL);
            libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        let stdin_fd = slave.try_clone().expect("clone slave");
        let stdout_fd = slave.try_clone().expect("clone slave");
        let stderr_fd = slave.try_clone().expect("clone slave");

        let mut command = Command::new(bin());
        command
            .arg("--session")
            .arg(session)
            .arg("--no-guide");
        for arg in extra_args {
            command.arg(arg);
        }
        command
            .arg(music)
            .env("HOME", home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("YM_CONFIG_DIR")
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("LANG", "en_US.UTF-8")
            .env("YMP_AUDIO_VIRTUAL", "1")
            .env("YMP_DEBUG", "");
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::from(stdin_fd))
            .stdout(Stdio::from(stdout_fd))
            .stderr(Stdio::from(stderr_fd));
        unsafe {
            command.pre_exec(|| {
                // Make the pty our controlling terminal so /dev/tty works.
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn ymp under pty");
        drop(slave);
        Pty {
            master,
            child,
            output: Vec::new(),
            session: session.to_string(),
            home: home.to_path_buf(),
            finished: false,
        }
    }

    fn read_available(&mut self, duration: Duration) -> Vec<u8> {
        let start = Instant::now();
        let mut fresh = Vec::new();
        while start.elapsed() < duration {
            let mut poll = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut poll, 1, 20) };
            if rc > 0 && (poll.revents & libc::POLLIN) != 0 {
                let mut chunk = [0u8; 8192];
                let n = unsafe {
                    libc::read(
                        self.master.as_raw_fd(),
                        chunk.as_mut_ptr() as *mut libc::c_void,
                        chunk.len(),
                    )
                };
                if n > 0 {
                    fresh.extend_from_slice(&chunk[..n as usize]);
                } else if n == 0 {
                    break;
                }
            } else if rc < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
        self.output.extend_from_slice(&fresh);
        fresh
    }

    fn contains(&self, needle: &[u8]) -> bool {
        self.output.windows(needle.len()).any(|window| window == needle)
    }

    fn count(&self, needle: &[u8]) -> usize {
        self.output.windows(needle.len()).filter(|window| *window == needle).count()
    }

    fn wait_for(&mut self, needle: &[u8], timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if self.contains(needle) {
                return true;
            }
            self.read_available(Duration::from_millis(80));
        }
        self.contains(needle)
    }

    fn send(&mut self, bytes: &[u8]) {
        let written = unsafe {
            libc::write(
                self.master.as_raw_fd(),
                bytes.as_ptr() as *const libc::c_void,
                bytes.len(),
            )
        };
        assert_eq!(written, bytes.len() as isize, "write to pty master");
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            self.read_available(Duration::from_millis(60));
            if let Ok(Some(status)) = self.child.try_wait() {
                self.finished = true;
                return status.code();
            }
        }
        None
    }

    fn tail(&self) -> String {
        let start = self.output.len().saturating_sub(700);
        let text = String::from_utf8_lossy(&self.output[start..]).into_owned();
        format!("{text:?}")
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if !self.finished {
            // Try a clean quit so the daemon stops as well, then force it.
            let _ = unsafe {
                libc::write(
                    self.master.as_raw_fd(),
                    b"\x11".as_ptr() as *const libc::c_void,
                    1,
                )
            };
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(800) {
                if let Ok(Some(_)) = self.child.try_wait() {
                    self.finished = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            if !self.finished {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        // Best-effort cleanup of any daemon that might still own the session.
        let _ = Command::new(bin())
            .args(["--session", &self.session, "quit"])
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn pty_receives_sgr_mouse_and_drives_the_tui() {
    let home = PathBuf::from(format!("/tmp/ymp_pty_{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let music = home.join("music");
    fs::create_dir_all(&music).expect("create music dir");
    write_wav(&music.join("alpha.wav"));
    write_wav(&music.join("beta.wav"));
    let session = format!("p{}", std::process::id());

    let mut pty = Pty::spawn(&home, &music, &session);

    // Mouse capture is enabled after the alternate screen, on the same stream.
    assert!(
        pty.wait_for(b"\x1b[?1000h", Duration::from_secs(4)),
        "mouse capture not enabled: {}",
        pty.tail()
    );
    assert!(
        pty.wait_for(b"\x1b[?1006h", Duration::from_secs(2)),
        "SGR mouse mode not enabled: {}",
        pty.tail()
    );

    // Wait until the daemon scan produced the two tracks in the list.
    assert!(
        pty.wait_for(b"beta", Duration::from_secs(15)),
        "library never reached the UI: {}",
        pty.tail()
    );
    pty.read_available(Duration::from_millis(300));

    // Wheel down over the list (SGR button 65).
    let before = pty.output.len();
    pty.send(b"\x1b[<65;20;8M");
    pty.read_available(Duration::from_millis(700));
    assert!(
        pty.output.len() > before,
        "wheel event did not trigger a redraw: {}",
        pty.tail()
    );

    // Single click on the second list row (y=4 at 80x24: row 0 is the column
    // header, rows start at y=3).
    let before = pty.output.len();
    pty.send(b"\x1b[<0;20;4M\x1b[<0;20;4m");
    pty.read_available(Duration::from_millis(500));
    assert!(
        pty.output.len() > before,
        "click did not trigger a redraw: {}",
        pty.tail()
    );

    // Double click the same row -> plays the visible list from that row.
    pty.send(b"\x1b[<0;20;4M\x1b[<0;20;4m");
    pty.read_available(Duration::from_millis(120));
    pty.send(b"\x1b[<0;20;4M\x1b[<0;20;4m");
    assert!(
        pty.wait_for(b"ON AIR", Duration::from_secs(7)),
        "double click did not start playback: {}",
        pty.tail()
    );

    // Ctrl+Q ends the session so the daemon exits too.
    pty.send(&[0x11]);
    let code = pty.wait_exit(Duration::from_secs(6));
    assert_eq!(code, Some(0), "clean exit expected: {}", pty.tail());
    pty.read_available(Duration::from_millis(200));
    assert!(
        pty.contains(b"\x1b[?1006l") || pty.contains(b"\x1b[?1000l"),
        "mouse capture must be disabled on exit: {}",
        pty.tail()
    );
    assert!(
        !pty.contains(b"d=A"),
        "the UI must never send a global Kitty image delete"
    );
    assert!(
        pty.contains(b"\x1b[?2004h"),
        "bracketed paste must be enabled while the TUI runs"
    );
    assert!(
        pty.contains(b"\x1b[?2004l"),
        "bracketed paste must be disabled on exit: {}",
        pty.tail()
    );
}

#[test]
fn pty_enables_bracketed_paste_and_disables_it_on_exit() {
    let home = PathBuf::from(format!("/tmp/ymp_paste_{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let music = home.join("music");
    fs::create_dir_all(&music).expect("create music dir");
    write_wav(&music.join("alpha.wav"));
    let session = format!("pb{}", std::process::id());

    let mut pty = Pty::spawn(&home, &music, &session);
    assert!(
        pty.wait_for(b"\x1b[?2004h", Duration::from_secs(4)),
        "bracketed paste mode not enabled: {}",
        pty.tail()
    );
    // Wait until the daemon scan produced the track so Ctrl+Q reaches the UI loop.
    assert!(
        pty.wait_for(b"alpha", Duration::from_secs(15)),
        "library never reached the UI: {}",
        pty.tail()
    );

    pty.send(&[0x11]);
    let code = pty.wait_exit(Duration::from_secs(6));
    assert_eq!(code, Some(0), "clean exit expected: {}", pty.tail());
    pty.read_available(Duration::from_millis(200));
    assert!(
        pty.contains(b"\x1b[?2004l"),
        "bracketed paste must be disabled on exit: {}",
        pty.tail()
    );
}

#[test]
fn pty_kitty_background_uploads_once_and_cleans_its_own_id() {
    let home = PathBuf::from(format!("/tmp/ymp_bg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let config = home.join(".config/ym/ymp");
    let themes = config.join("themes");
    let backgrounds = config.join("backgrounds");
    let music = home.join("music");
    fs::create_dir_all(&themes).unwrap();
    fs::create_dir_all(&backgrounds).unwrap();
    fs::create_dir_all(&music).unwrap();
    // Minimal valid PNG (16x16 RGBA) in the backgrounds dir.
    image::RgbaImage::from_pixel(16, 16, image::Rgba([30, 60, 120, 255]))
        .save(backgrounds.join("night.png"))
        .expect("write background png");
    fs::write(
        themes.join("midnight.toml"),
        "background_image = \"night.png\"\nbackground_fit = \"contain\"\nbackground_scale = 1.0\nbackground_position = \"center\"\nbackground_dim = 0.1\n\n[meta]\nbase = \"dark\"\n",
    )
    .unwrap();
    fs::write(
        config.join("config.toml"),
        "lang = \"en\"\ntheme = \"auto\"\n\n[graphics]\nkitty_z = \"on\"\n",
    )
    .unwrap();
    write_wav(&music.join("alpha.wav"));
    let session = format!("b{}", std::process::id());

    let mut pty = Pty::spawn_custom(
        &home,
        &music,
        &session,
        &[("TERM", "xterm-kitty")],
        &["--graphics", "kitty"],
    );
    assert!(
        pty.wait_for(b"z=-2000000000", Duration::from_secs(6)),
        "background image was not uploaded below the cover z: {}",
        pty.tail()
    );
    assert!(pty.contains(b"c=80,r=24"), "background covers the full terminal");
    assert!(!pty.contains(b"d=A"), "never a global delete");
    // The transcode cache lives inside the config backgrounds directory.
    let cache_dir = backgrounds.join(".kitty");
    let cached: Vec<_> = fs::read_dir(&cache_dir)
        .expect("cache dir")
        .flatten()
        .collect();
    assert_eq!(cached.len(), 1, "one transcoded background variant cached");
    let cache_name = cached[0].file_name().to_string_lossy().into_owned();
    assert!(cache_name.starts_with("bg-") && cache_name.ends_with(".png"));

    // No per-frame re-upload: the upload escape appears exactly once while the
    // session sits idle.
    pty.read_available(Duration::from_millis(900));
    assert_eq!(
        pty.count(b"z=-2000000000"),
        1,
        "background must be uploaded once, not every frame: {}",
        pty.tail()
    );

    pty.send(&[0x11]);
    let code = pty.wait_exit(Duration::from_secs(6));
    assert_eq!(code, Some(0), "clean exit expected: {}", pty.tail());
    pty.read_available(Duration::from_millis(200));
    assert!(
        pty.contains(b"a=d,d=i,i="),
        "exit must delete the background's own image id: {}",
        pty.tail()
    );
    assert!(
        !pty.contains(b"d=A"),
        "the background layer must never send a global Kitty delete"
    );
    assert!(
        pty.contains(b"\x1b[?1006l") || pty.contains(b"\x1b[?1000l"),
        "mouse capture released on exit"
    );
}
