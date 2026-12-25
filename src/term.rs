use std::io::prelude::*;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Caps {
    pub kitty: bool,
    pub iterm: bool,
    pub light: bool,
    pub cell_w: u16,
    pub cell_h: u16,
    pub cell_detected: bool,
    pub term: String,
    pub term_program: String,
    /// Running under tmux or screen (`TMUX` / `STY` is set).
    pub tmux: bool,
    /// Running over SSH (`SSH_CONNECTION` / `SSH_TTY` is set).
    pub ssh: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Self::from_env_lookup(|name| std::env::var(name).ok())
    }
}

impl Caps {
    #[allow(dead_code)]
    pub fn aspect(&self) -> f32 {
        self.cell_h as f32 / self.cell_w.max(1) as f32
    }

    /// Environment heuristics only (no /dev/tty queries). The lookup closure
    /// lets tests inject variables without mutating process-wide state.
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let term = lookup("TERM").unwrap_or_default();
        let term_program = lookup("TERM_PROGRAM").unwrap_or_default();
        let t = term.to_lowercase();
        let tp = term_program.to_lowercase();
        let truthy = |name: &str| {
            lookup(name)
                .map(|v| !v.is_empty() && v != "0")
                .unwrap_or(false)
        };
        let present = |name: &str| lookup(name).map(|v| !v.is_empty()).unwrap_or(false);
        let contains = |name: &str, needle: &str| {
            lookup(name)
                .map(|v| v.to_lowercase().contains(needle))
                .unwrap_or(false)
        };

        let kitty = t.contains("kitty")
            || t.contains("ghostty")
            || t.contains("wezterm")
            || tp.contains("ghostty")
            || tp.contains("wezterm")
            || tp.contains("kitty")
            || truthy("KITTY_WINDOW_ID")
            || truthy("WEZTERM_PANE")
            || truthy("GHOSTTY_RESOURCES_DIR");
        let iterm = tp.contains("iterm") || contains("LC_TERMINAL", "iterm");
        let tmux = present("TMUX") || present("STY");
        let ssh = present("SSH_CONNECTION") || present("SSH_TTY");

        Self {
            kitty,
            iterm,
            light: false,
            cell_w: 8,
            cell_h: 17,
            cell_detected: false,
            term,
            term_program,
            tmux,
            ssh,
        }
    }

    /// JSON object for `--probe --json` with the documented field names
    /// (kitty/iterm/light/cell_w/cell_h/cell_detected/term/term_program/tmux/ssh).
    #[allow(dead_code)]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    #[allow(dead_code)]
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Ask the terminal who it is. We talk straight to /dev/tty so that crossterm's
/// parser (which would silently eat APC replies) never sees the answers.
pub fn probe() -> Caps {
    let mut caps = Caps::default();

    // Environment heuristics (kitty/iterm/tmux/ssh) already ran in Default.
    if caps.term.eq_ignore_ascii_case("dumb") || caps.term.is_empty() {
        eprintln!("ymp: TERM is not set to a usable value (TERM={:?})", caps.term);
    }

    let stdin_tty = unsafe { libc::isatty(0) } == 1;
    let stdout_tty = unsafe { libc::isatty(1) } == 1;
    if !stdin_tty || !stdout_tty {
        return caps;
    }

    let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return caps;
    };

    // Replies are only readable byte-by-byte in raw mode (canonical mode would
    // wait for a newline that never comes).
    let _ = crossterm::terminal::enable_raw_mode();

    let mut query = String::new();
    // Kitty graphics support query (no-op if unsupported).
    query.push_str("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    // Background colour.
    query.push_str("\x1b]11;?\x07");
    // Cell size in pixels, then window px + window cells as a fallback.
    query.push_str("\x1b[16t");
    query.push_str("\x1b[14t");
    query.push_str("\x1b[18t");
    if tty.write_all(query.as_bytes()).is_err() || tty.flush().is_err() {
        return caps;
    }

    let fd = tty.as_raw_fd();

    // Non blocking: a blocking read() here would swallow the user's first
    // keystroke while we wait for a reply that may never come.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    let mut buf: Vec<u8> = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(240);
    let mut chunk = [0u8; 1024];
    while Instant::now() < deadline {
        let mut fds = [libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, 25) };
        if ready <= 0 {
            // Nothing (more) to read; stop early once the two answers we care
            // about are in, otherwise keep waiting out the budget.
            if parse_kitty(&buf).is_some() && parse_bg(&buf).is_some() {
                break;
            }
            continue;
        }
        match tty.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 8192 {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let _ = crossterm::terminal::disable_raw_mode();

    if let Some(kitty) = parse_kitty(&buf) {
        caps.kitty = kitty;
    }
    if let Some(light) = parse_bg(&buf) {
        caps.light = light;
    }
    if let Some((w, h)) = parse_cell(&buf) {
        caps.cell_w = w;
        caps.cell_h = h;
        caps.cell_detected = true;
    } else if let Some((w, h)) = parse_window(&buf) {
        caps.cell_w = w;
        caps.cell_h = h;
        caps.cell_detected = true;
    }

    // Sanity clamp: some terminals report nonsense.
    if !(3..=64).contains(&caps.cell_w) || !(6..=96).contains(&caps.cell_h) {
        caps.cell_w = 8;
        caps.cell_h = 17;
        caps.cell_detected = false;
    }
    caps
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn parse_kitty(buf: &[u8]) -> Option<bool> {
    let idx = find_subslice(buf, b"\x1b_G")?;
    let tail = &buf[idx..];
    let end = tail
        .windows(2)
        .position(|w| w == b"\x1b\\")
        .unwrap_or(tail.len());
    let body = String::from_utf8_lossy(&tail[..end]);
    Some(body.contains("OK"))
}

fn parse_bg(buf: &[u8]) -> Option<bool> {
    let idx = find_subslice(buf, b"\x1b]11;rgb:")?;
    let tail = String::from_utf8_lossy(&buf[idx + 9..]);
    let tail = tail.split(|c| c == '\x07' || c == '\x1b').next()?;
    let mut parts = tail.split('/');
    let r = u16::from_str_radix(parts.next()?.trim(), 16).ok()?;
    let g = u16::from_str_radix(parts.next()?.trim(), 16).ok()?;
    let b = u16::from_str_radix(parts.next()?.trim(), 16).ok()?;
    let lum = 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
    Some(lum > 0.5 * 65535.0)
}

fn parse_cell(buf: &[u8]) -> Option<(u16, u16)> {
    let text = String::from_utf8_lossy(buf);
    let idx = text.find("\x1b[6;")?;
    let rest = &text[idx + 4..];
    let body = rest.split('t').next()?;
    let mut it = body.split(';');
    let h: u16 = it.next()?.trim().parse().ok()?;
    let w: u16 = it.next()?.trim().parse().ok()?;
    if w == 0 || h == 0 {
        None
    } else {
        Some((w, h))
    }
}

fn parse_window(buf: &[u8]) -> Option<(u16, u16)> {
    let text = String::from_utf8_lossy(buf);
    let px_idx = text.find("\x1b[4;")?;
    let px = text[px_idx + 4..].split('t').next()?;
    let mut pxi = px.split(';');
    let ph: u32 = pxi.next()?.trim().parse().ok()?;
    let pw: u32 = pxi.next()?.trim().parse().ok()?;

    let ch_idx = text.find("\x1b[8;")?;
    let ch = text[ch_idx + 4..].split('t').next()?;
    let mut chi = ch.split(';');
    let chh: u32 = chi.next()?.trim().parse().ok()?;
    let chw: u32 = chi.next()?.trim().parse().ok()?;

    if chw == 0 || chh == 0 {
        return None;
    }
    let w = (pw / chw).max(1) as u16;
    let h = (ph / chh).max(1) as u16;
    Some((w, h))
}

pub fn enter() -> std::io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    let mut out = std::io::stdout();
    crossterm::execute!(
        out,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::cursor::Hide,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
    )?;
    Ok(())
}

pub fn leave() -> std::io::Result<()> {
    let mut out = std::io::stdout();
    crossterm::execute!(
        out,
        crossterm::cursor::Show,
        crossterm::terminal::LeaveAlternateScreen
    )?;
    crossterm::terminal::disable_raw_mode()?;
    Ok(())
}

pub fn print_caps(caps: &Caps) {
    let en = crate::i18n::is_en();
    let label = |cn: &str, e: &str| -> String {
        let text = if en { e } else { cn };
        let pad = 18usize.saturating_sub(crate::i18n::width(text));
        format!("{text}{}", " ".repeat(pad))
    };
    let yes = crate::i18n::t("是", "yes");
    let no = crate::i18n::t("否", "no");

    println!("{}", crate::i18n::t("ymp 终端探测", "ymp terminal probe"));
    println!("  {} {}", label("TERM", "TERM"), caps.term);
    println!("  {} {}", label("TERM_PROGRAM", "TERM_PROGRAM"), caps.term_program);
    println!(
        "  {} {}",
        label("kitty 图形协议", "kitty graphics"),
        if caps.kitty { yes } else { no }
    );
    println!(
        "  {} {}",
        label("iterm2 内联图", "iterm2 inline"),
        if caps.iterm { yes } else { no }
    );
    println!(
        "  {} {}",
        label("背景", "background"),
        if caps.light {
            crate::i18n::t("浅色", "light")
        } else {
            crate::i18n::t("深色", "dark")
        }
    );
    println!(
        "  {} {}x{} px{}",
        label("单元格尺寸", "cell size"),
        caps.cell_w,
        caps.cell_h,
        if caps.cell_detected {
            ""
        } else {
            crate::i18n::t("（回退估算）", " (fallback guess)")
        }
    );

    if !caps.kitty && !caps.iterm {
        println!();
        if en {
            println!("note: no image protocol answered, so cover art falls back to half blocks.");
            println!("      a real picture needs a terminal with the kitty graphics protocol");
            println!("      (kitty, WezTerm, ELYTerminal, ...) or iTerm2's inline images.");
        } else {
            println!("提示：两种图片协议都没有回应，封面会退化成半块字符。");
            println!("      想要真图封面，需要支持 Kitty 图形协议的终端（kitty / WezTerm /");
            println!("      ELYTerminal 等），或者 iTerm2 的内联图片协议。");
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};

    fn caps_from(vars: &[(&str, &str)]) -> Caps {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Caps::from_env_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn env_heuristics_detect_kitty_and_friends() {
        assert!(caps_from(&[("TERM", "xterm-kitty")]).kitty);
        assert!(caps_from(&[("TERM_PROGRAM", "Ghostty")]).kitty);
        assert!(caps_from(&[("TERM_PROGRAM", "WezTerm")]).kitty);
        assert!(caps_from(&[("KITTY_WINDOW_ID", "1")]).kitty);
        assert!(caps_from(&[("WEZTERM_PANE", "2")]).kitty);
        assert!(caps_from(&[("GHOSTTY_RESOURCES_DIR", "/opt/ghostty")]).kitty);
        assert!(!caps_from(&[("TERM", "xterm-256color")]).kitty);
        assert!(!caps_from(&[("KITTY_WINDOW_ID", "0")]).kitty);
    }

    #[test]
    fn env_heuristics_detect_iterm_and_defaults() {
        assert!(caps_from(&[("TERM_PROGRAM", "iTerm.app")]).iterm);
        assert!(caps_from(&[("LC_TERMINAL", "iTerm2")]).iterm);
        let plain = caps_from(&[("TERM", "xterm-256color")]);
        assert!(!plain.iterm);
        assert!(!plain.light);
        assert_eq!(plain.cell_w, 8);
        assert_eq!(plain.cell_h, 17);
        assert!(!plain.cell_detected);
        assert!(!plain.tmux);
        assert!(!plain.ssh);
    }

    #[test]
    fn env_heuristics_mark_tmux_screen_and_ssh() {
        assert!(caps_from(&[("TMUX", "/tmp/tmux-501/default,1,0")]).tmux);
        assert!(caps_from(&[("STY", "1234.pts-0")]).tmux);
        assert!(caps_from(&[("SSH_CONNECTION", "1.2.3.4 5 6.7.8.9 22")]).ssh);
        assert!(caps_from(&[("SSH_TTY", "/dev/ttys001")]).ssh);

        let combined = caps_from(&[
            ("TERM", "screen-256color"),
            ("TMUX", "/tmp/tmux"),
            ("SSH_TTY", "/dev/ttys001"),
        ]);
        assert!(combined.tmux);
        assert!(combined.ssh);
        assert!(!combined.kitty);
    }

    #[test]
    fn json_exposes_exactly_the_documented_fields() {
        let caps = Caps {
            kitty: true,
            iterm: false,
            light: true,
            cell_w: 9,
            cell_h: 19,
            cell_detected: true,
            term: "xterm-kitty".into(),
            term_program: "kitty".into(),
            tmux: true,
            ssh: false,
        };
        let value: serde_json::Value = serde_json::from_str(&caps.to_json()).unwrap();
        let object = value.as_object().unwrap();
        let keys: BTreeSet<&str> = object.keys().map(|k| k.as_str()).collect();
        let expected: BTreeSet<&str> = [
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
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected);
        assert_eq!(object["kitty"], serde_json::json!(true));
        assert_eq!(object["iterm"], serde_json::json!(false));
        assert_eq!(object["light"], serde_json::json!(true));
        assert_eq!(object["cell_w"], serde_json::json!(9));
        assert_eq!(object["cell_h"], serde_json::json!(19));
        assert_eq!(object["cell_detected"], serde_json::json!(true));
        assert_eq!(object["term"], serde_json::json!("xterm-kitty"));
        assert_eq!(object["term_program"], serde_json::json!("kitty"));
        assert_eq!(object["tmux"], serde_json::json!(true));
        assert_eq!(object["ssh"], serde_json::json!(false));

        let pretty: serde_json::Value = serde_json::from_str(&caps.to_json_pretty()).unwrap();
        assert_eq!(pretty, value);
    }

    #[test]
    fn aspect_ratio_uses_cell_dimensions() {
        let mut caps = Caps::default();
        caps.cell_w = 8;
        caps.cell_h = 17;
        assert!((caps.aspect() - 2.125).abs() < f32::EPSILON);
    }
}
