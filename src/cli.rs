//! Command line: one table of options, rendered in the chosen language.
//!
//! - Short help: ymp -h; full help: ymp --help.
//! - -v prints one version line; --version prints build/decoder/terminal/licence details.
//! - Control subcommands talk to a running session over Unix socket and never
//!   spawn a daemon; a missing session exits with code 3.
//! - Exit codes: 0 ok, 1 runtime/audio, 2 usage/config, 3 no session,
//!   4 terminal unsupported and the user chose to quit.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::audio;
use crate::config::{self, GraphicsConfig, Paths};
use crate::graphics::{self, KittyZDecision};
use crate::core::mode::Preset;
use crate::daemon::client::{ClientError, SessionClient};
use crate::daemon::protocol::{
    exit_code, format_mm_ss, validate_session_name, PlaylistDetail, PlaylistEntry, PlaylistInfo,
    QueueSnapshot, RpcCommand, RpcResult, SeekSpec, SessionInfo, StatusSnapshot, TrackInfo,
    VolumeSpec,
};
use crate::daemon::server::list_sessions;
use crate::guide;
use crate::i18n::{self, Lang};
use crate::term::Caps;
use crate::theme::{self, ColorDepth, ThemeBase, ThemeTokens, TokenId};

pub const NAME: &str = "ymp";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const TAGLINE_CN: &str = "终端音乐播放器：读取本地音乐，封面以位图显示";
const TAGLINE_EN: &str = "terminal music player with album art";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeArg {
    Seq,
    Rev,
    Shuffle,
    One,
}

/// Map a core preset to the legacy 0.0.1 UI's four modes. The legacy UI has no
/// list-loop mode yet, so All maps to Seq there; the daemon/CLI support All.
pub fn legacy_mode_arg(preset: Preset) -> ModeArg {
    match preset {
        Preset::Seq | Preset::All => ModeArg::Seq,
        Preset::Rev => ModeArg::Rev,
        Preset::Shuffle => ModeArg::Shuffle,
        Preset::One => ModeArg::One,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsArg {
    Auto,
    Kitty,
    Iterm,
    Blocks,
    Off,
}

impl GraphicsArg {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "kitty" => Some(Self::Kitty),
            "iterm" => Some(Self::Iterm),
            "blocks" => Some(Self::Blocks),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Legacy UI arguments kept source-compatible with app.rs / selftest.rs.
#[derive(Debug, Clone)]
pub struct Args {
    pub path: PathBuf,
    pub mode: ModeArg,
    pub volume: u8,
    pub play: bool,
    pub no_recursive: bool,
    pub graphics: GraphicsArg,
    pub cell_aspect: Option<f32>,
    pub probe: bool,
    pub selftest: bool,
    pub render: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            path: PathBuf::from("."),
            mode: ModeArg::Seq,
            volume: 80,
            play: false,
            no_recursive: false,
            graphics: GraphicsArg::Auto,
            cell_aspect: None,
            probe: false,
            selftest: false,
            render: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpKind {
    Short,
    Long,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionKind {
    Short,
    Long,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status { json: bool },
    Play { paths: Vec<String> },
    Pause,
    Toggle,
    Next,
    Prev,
    Seek { spec: SeekSpec },
    Volume { spec: VolumeSpec },
    Sessions { json: bool },
    Quit { all: bool },
}

/// Parsed command line: control command, daemon-internal invocation, or legacy
/// UI startup (command == None).
#[derive(Debug, Clone)]
pub struct Cli {
    pub session: String,
    pub config: Option<PathBuf>,
    /// --lang value (parse() writes it and exits before returning a Cli).
    pub lang: Option<Lang>,
    pub help: Option<HelpKind>,
    pub version: Option<VersionKind>,
    pub probe: bool,
    /// Machine-readable output for --probe.
    pub json: bool,
    pub print_default_config: bool,
    pub terminal_guide: bool,
    pub no_guide: bool,
    pub no_restore: bool,
    pub daemon_internal: bool,
    pub command: Option<Command>,
    /// Positional paths for UI startup / daemon-internal library roots.
    pub paths: Vec<PathBuf>,
    pub mode_preset: Option<Preset>,
    pub volume: Option<u8>,
    pub graphics: Option<GraphicsArg>,
    pub play: bool,
    pub selftest: bool,
    pub render: bool,
    /// Legacy view consumed by app.rs / selftest.rs.
    pub args: Args,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            session: "default".to_string(),
            config: None,
            lang: None,
            help: None,
            version: None,
            probe: false,
            json: false,
            print_default_config: false,
            terminal_guide: false,
            no_guide: false,
            no_restore: false,
            daemon_internal: false,
            command: None,
            paths: Vec::new(),
            mode_preset: None,
            volume: None,
            graphics: None,
            play: false,
            selftest: false,
            render: false,
            args: Args::default(),
        }
    }
}

impl Cli {
    /// Resolve config/state/cache paths from the environment plus
    /// --config / --config-dir overrides.
    pub fn resolve_paths(&self) -> Option<Paths> {
        paths_for(self.config.as_deref(), None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
}

impl ParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn paths_for(config: Option<&Path>, config_dir: Option<&Path>) -> Option<Paths> {
    Paths::from_env().map(|p| p.with_overrides(config, config_dir))
}

// ---------------------------------------------------------------------------
// Early phases: language, path overrides, help/version
// ---------------------------------------------------------------------------

/// Pull --lang / --language out of the arguments and settle the language.
fn take_lang(argv: &[String]) -> (Vec<String>, Option<Lang>, Option<String>) {
    let mut rest = Vec::with_capacity(argv.len());
    let mut lang: Option<Lang> = None;
    let mut bad: Option<String> = None;
    let mut i = 0;
    let mut after_dd = false;
    while i < argv.len() {
        let a = &argv[i];
        if after_dd {
            rest.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--" {
            after_dd = true;
            rest.push(a.clone());
            i += 1;
            continue;
        }
        if let Some(v) = a
            .strip_prefix("--lang=")
            .or_else(|| a.strip_prefix("--language="))
        {
            match Lang::parse(v) {
                Some(l) => lang = Some(l),
                None => bad = Some(v.to_string()),
            }
            i += 1;
        } else if a == "--lang" || a == "--language" {
            match argv.get(i + 1) {
                Some(next) if !next.starts_with('-') => {
                    match Lang::parse(next) {
                        Some(l) => lang = Some(l),
                        None => bad = Some(next.clone()),
                    }
                    i += 2;
                }
                _ => {
                    bad = Some(String::new());
                    i += 1;
                }
            }
        } else {
            rest.push(a.clone());
            i += 1;
        }
    }
    (rest, lang, bad)
}

fn scan_path_overrides(argv: &[String]) -> Option<PathBuf> {
    let mut config: Option<PathBuf> = None;
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if a == "--" {
            break;
        }
        if let Some(v) = a.strip_prefix("--config=") {
            config = Some(PathBuf::from(v));
            i += 1;
        } else if a == "--config" {
            if let Some(v) = argv.get(i + 1) {
                config = Some(PathBuf::from(v));
                i += 2;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    config
}

enum Early {
    HelpShort,
    HelpLong,
    VersionShort,
    VersionLong,
}

fn early_exit(argv: &[String]) -> Option<Early> {
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if a == "--" {
            break;
        }
        let cluster = a.len() > 2
            && a.starts_with('-')
            && !a.starts_with("--")
            && a[1..].chars().all(|c| matches!(c, 'h' | 'v' | 'V'));
        match a.as_str() {
            "-h" => return Some(Early::HelpShort),
            "--help" => return Some(Early::HelpLong),
            "-v" | "-V" => {
                if let Some(next) = argv.get(i + 1) {
                    if !next.is_empty() && next.chars().all(|c| c.is_ascii_digit()) {
                        eprintln!(
                            "{}",
                            i18n::t(
                                "ymp 提示：音量已改为 --volume，-v 现在只打印版本号",
                                "ymp: volume is --volume now; -v only prints the version"
                            )
                        );
                    }
                }
                return Some(Early::VersionShort);
            }
            "--version" => return Some(Early::VersionLong),
            _ if cluster => {
                return Some(if a.contains('h') {
                    Early::HelpShort
                } else {
                    Early::VersionShort
                })
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse the process command line: resolves language, handles help/version and
/// --lang write-and-exit, then returns the parsed Cli.
pub fn parse() -> Cli {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (rest, lang_flag, bad) = take_lang(&argv);
    if let Some(v) = bad {
        let env = RenderEnv::detect();
        let message = if v.is_empty() {
            "--lang 需要一个值，取 cn 或 en / --lang needs a value: cn or en".to_string()
        } else {
            format!(
                "无法识别的语言 \"{v}\"，取 cn 或 en / unknown language \"{v}\", use cn or en"
            )
        };
        eprint!(
            "{}",
            render_error(
                &message,
                Some(usage_hint()),
                exit_code::USAGE,
                i18n::is_en(),
                &env,
            )
        );
        std::process::exit(exit_code::USAGE);
    }

    let cfg_override = scan_path_overrides(&rest);
    let paths = paths_for(cfg_override.as_deref(), None);
    // Explicit flag beats the saved preference, which beats Chinese.
    let lang = lang_flag
        .or_else(|| {
            paths
                .as_ref()
                .and_then(config::read_lang_from_paths)
        })
        .unwrap_or(Lang::Cn);
    i18n::set(lang);

    let env = RenderEnv::detect();
    let en = i18n::is_en();

    if let Some(name) = subcommand_help_request(&rest) {
        let text = render_subcommand_help(&name, en, &env)
            .unwrap_or_else(|| render_help_styled(en, true, &env));
        print!("{text}");
        std::process::exit(exit_code::SUCCESS);
    }

    if let Some(early) = early_exit(&rest) {
        let text = match early {
            Early::HelpShort => render_help_styled(en, false, &env),
            Early::HelpLong => render_help_styled(en, true, &env),
            Early::VersionShort => render_version_styled(en, false, &env),
            Early::VersionLong => render_version_styled(en, true, &env),
        };
        print!("{text}");
        std::process::exit(exit_code::SUCCESS);
    }

    if let Some(lang) = lang_flag {
        let Some(paths) = paths.as_ref() else {
            eprintln!(
                "{}",
                i18n::p(
                    format!("{NAME}: 无法确定配置目录：HOME 未设置"),
                    format!("{NAME}: cannot determine config directory: HOME is not set")
                )
            );
            std::process::exit(exit_code::USAGE);
        };
        match config::write_lang_to_paths(paths, lang) {
            Ok(path) => {
                println!(
                    "{}",
                    i18n::p(
                        format!("语言已设为 {}，写入 {}", lang.code(), path.display()),
                        format!("language set to {} in {}", lang.code(), path.display())
                    )
                );
                std::process::exit(exit_code::SUCCESS);
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    i18n::p(
                        format!("{NAME}: 无法写入配置文件：{e}"),
                        format!("{NAME}: cannot write the config file: {e}")
                    )
                );
                let code = if e.kind() == std::io::ErrorKind::InvalidData {
                    exit_code::USAGE
                } else {
                    exit_code::RUNTIME
                };
                std::process::exit(code);
            }
        }
    }

    match parse_args(&rest) {
        Ok(cli) => cli,
        Err(e) => {
            let env = RenderEnv::detect();
            eprint!(
                "{}",
                render_error(
                    &e.message,
                    Some(usage_hint()),
                    exit_code::USAGE,
                    i18n::is_en(),
                    &env,
                )
            );
            std::process::exit(exit_code::USAGE);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure argument parser (testable without env / process exit)
// ---------------------------------------------------------------------------

fn split_long(arg: &str) -> Option<(&str, Option<&str>)> {
    if !arg.starts_with("--") || arg == "--" {
        return None;
    }
    match arg.find('=') {
        Some(pos) => Some((&arg[..pos], Some(&arg[pos + 1..]))),
        None => Some((arg, None)),
    }
}

fn take_value(
    argv: &[String],
    i: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, ParseError> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    if *i + 1 >= argv.len() {
        return Err(ParseError::new(format!(
            "{flag} 需要一个值 / {flag} needs a value"
        )));
    }
    *i += 1;
    Ok(argv[*i].clone())
}

fn parse_preset(raw: &str) -> Result<Preset, ParseError> {
    Preset::parse(raw).ok_or_else(|| {
        ParseError::new(format!(
            "播放模式不合法 / invalid mode: {raw:?}（可选 / allowed: seq | rev | shuffle | one | all）"
        ))
    })
}

fn parse_volume(raw: &str) -> Result<u8, ParseError> {
    let value: i64 = raw.trim().parse().map_err(|_| {
        ParseError::new(format!(
            "音量不合法 / invalid volume: {raw:?}（0..=100）"
        ))
    })?;
    if !(0..=100).contains(&value) {
        return Err(ParseError::new(format!(
            "音量超出范围 / volume out of range: {raw:?}（0..=100）"
        )));
    }
    Ok(value as u8)
}

#[allow(dead_code)]
fn parse_usize_arg(raw: &str, what: &str) -> Result<usize, ParseError> {
    raw.trim().parse::<usize>().map_err(|_| {
        ParseError::new(format!(
            "{what} 需要非负整数 / {what} expects a non-negative integer: {raw:?}"
        ))
    })
}

fn is_subcommand(name: &str) -> bool {
    matches!(
        name,
        "status" | "play" | "pause" | "toggle" | "next" | "prev" | "seek" | "volume" | "sessions" | "quit"
    )
}

/// Subcommands removed in the slim CLI. They get an explicit hint instead of
/// being treated as a library path.
fn removed_subcommand(name: &str) -> bool {
    matches!(
        name,
        "stop" | "mute" | "mode" | "repeat" | "queue" | "playlist"
    )
}

fn removed_option(name: &str) -> bool {
    matches!(
        name,
        "--config-dir"
            | "--replace-queue"
            | "--no-recursive"
            | "--device"
            | "--cell-aspect"
            | "--list-devices"
    )
}

fn removed_hint_zh_en(name: &str) -> String {
    format!(
        "已精简移除 {}；请用 ymp 进入 TUI，或 ymp --help 查看现有命令 / {} was removed; use the TUI (ymp) or ymp --help",
        name, name
    )
}

struct SubArgs {
    positionals: Vec<String>,
    json: bool,
    all: bool,
    force: bool,
    from_library: bool,
}

fn parse_sub_args(rest: &[String], allowed: &[&str]) -> Result<SubArgs, ParseError> {
    let mut out = SubArgs {
        positionals: Vec::new(),
        json: false,
        all: false,
        force: false,
        from_library: false,
    };
    let mut after_dd = false;
    for a in rest {
        if after_dd {
            out.positionals.push(a.clone());
            continue;
        }
        if a == "--" {
            after_dd = true;
            continue;
        }
        if a == "-" || !a.starts_with('-') {
            out.positionals.push(a.clone());
            continue;
        }
        if allowed.iter().any(|f| *f == a.as_str()) {
            match a.as_str() {
                "--json" => out.json = true,
                "--all" => out.all = true,
                "--force" => out.force = true,
                "--from-library" => out.from_library = true,
                _ => {}
            }
            continue;
        }
        // Signed numbers are values for seek/volume, not unknown options.
        let negative_number = a.len() > 1
            && a.starts_with('-')
            && a[1..].chars().all(|c| c.is_ascii_digit() || c == '.');
        if negative_number {
            out.positionals.push(a.clone());
            continue;
        }
        return Err(ParseError::new(format!(
            "未知参数 / unknown option: {a}"
        )));
    }
    Ok(out)
}

fn unexpected_positional(args: &[String], context: &str) -> Result<(), ParseError> {
    if let Some(extra) = args.first() {
        return Err(ParseError::new(format!(
            "{context} 不需要参数 / {context} takes no argument: {extra}"
        )));
    }
    Ok(())
}

fn parse_subcommand(
    name: &str,
    rest: &[String],
    cli: &mut Cli,
) -> Result<Command, ParseError> {
    match name {
        "status" => {
            let sub = parse_sub_args(rest, &["--json"])?;
            if sub.json {
                cli.json = true;
            }
            unexpected_positional(&sub.positionals, "status")?;
            Ok(Command::Status { json: cli.json })
        }
        "play" => {
            let sub = parse_sub_args(rest, &[])?;
            Ok(Command::Play {
                paths: sub.positionals,
            })
        }
        "pause" => {
            let sub = parse_sub_args(rest, &[])?;
            unexpected_positional(&sub.positionals, "pause")?;
            Ok(Command::Pause)
        }
        "toggle" => {
            let sub = parse_sub_args(rest, &[])?;
            unexpected_positional(&sub.positionals, "toggle")?;
            Ok(Command::Toggle)
        }
        "next" => {
            let sub = parse_sub_args(rest, &[])?;
            unexpected_positional(&sub.positionals, "next")?;
            Ok(Command::Next)
        }
        "prev" => {
            let sub = parse_sub_args(rest, &[])?;
            unexpected_positional(&sub.positionals, "prev")?;
            Ok(Command::Prev)
        }
        "seek" => {
            let sub = parse_sub_args(rest, &[])?;
            if sub.positionals.len() != 1 {
                return Err(ParseError::new(
                    "seek 需要且只需要一个目标 / seek expects exactly one target: +5 | -5 | mm:ss"
                        .to_string(),
                ));
            }
            let spec = SeekSpec::parse(&sub.positionals[0])
                .map_err(|e| ParseError::new(format!("seek: {e}")))?;
            Ok(Command::Seek { spec })
        }
        "volume" => {
            let sub = parse_sub_args(rest, &[])?;
            if sub.positionals.len() != 1 {
                return Err(ParseError::new(
                    "volume 需要且只需要一个值 / volume expects exactly one value: 0-100 | +5 | -5"
                        .to_string(),
                ));
            }
            let spec = VolumeSpec::parse(&sub.positionals[0])
                .map_err(|e| ParseError::new(format!("volume: {e}")))?;
            Ok(Command::Volume { spec })
        }
        "sessions" => {
            let sub = parse_sub_args(rest, &["--json"])?;
            if sub.json {
                cli.json = true;
            }
            unexpected_positional(&sub.positionals, "sessions")?;
            Ok(Command::Sessions { json: cli.json })
        }
        "quit" => {
            let sub = parse_sub_args(rest, &["--all"])?;
            unexpected_positional(&sub.positionals, "quit")?;
            Ok(Command::Quit { all: sub.all })
        }
        other => Err(ParseError::new(removed_hint_zh_en(other))),
    }
}

/// Parse arguments (without env-driven help/version/lang exits). Used by
/// tests and by parse() after early flags are settled.
pub fn parse_args(argv: &[String]) -> Result<Cli, ParseError> {
    let mut cli = Cli::default();
    let mut positional_raw: Vec<String> = Vec::new();
    let mut quit_alias = false;
    let mut after_dd = false;
    let mut saw_positional = false;
    let mut i = 0;

    while i < argv.len() {
        let arg = &argv[i];
        if after_dd {
            positional_raw.push(arg.clone());
            saw_positional = true;
            i += 1;
            continue;
        }
        if arg == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if arg == "-" || !arg.starts_with('-') {
            if !cli.daemon_internal && cli.command.is_none() && !saw_positional && is_subcommand(arg) {
                let command = parse_subcommand(arg, &argv[i + 1..], &mut cli)?;
                cli.command = Some(command);
                break;
            }
            if !cli.daemon_internal && cli.command.is_none() && !saw_positional && removed_subcommand(arg) {
                return Err(ParseError::new(removed_hint_zh_en(arg)));
            }
            positional_raw.push(arg.clone());
            saw_positional = true;
            i += 1;
            continue;
        }

        if let Some((name, inline)) = split_long(arg) {
            match name {
                "--session" => {
                    cli.session = take_value(argv, &mut i, "--session", inline)?;
                }
                // Hidden debug escape hatch.
                "--config" => {
                    cli.config = Some(PathBuf::from(take_value(argv, &mut i, "--config", inline)?));
                }
                "--lang" | "--language" => {
                    let raw = take_value(argv, &mut i, "--lang", inline)?;
                    let lang = Lang::parse(&raw).ok_or_else(|| {
                        ParseError::new(format!(
                            "无法识别的语言 / unknown language: {raw:?}（cn | en）"
                        ))
                    })?;
                    cli.lang = Some(lang);
                }
                "--mode" => {
                    let raw = take_value(argv, &mut i, "--mode", inline)?;
                    let preset = parse_preset(&raw)?;
                    cli.mode_preset = Some(preset);
                }
                "--volume" => {
                    let raw = take_value(argv, &mut i, "--volume", inline)?;
                    cli.volume = Some(parse_volume(&raw)?);
                }
                "--graphics" => {
                    let raw = take_value(argv, &mut i, "--graphics", inline)?;
                    let g = GraphicsArg::parse(&raw).ok_or_else(|| {
                        ParseError::new(format!(
                            "画面后端不合法 / invalid graphics backend: {raw:?}（auto | kitty | iterm | blocks | off）"
                        ))
                    })?;
                    cli.graphics = Some(g);
                }
                "--play" => {
                    if inline.is_some() {
                        return Err(ParseError::new("--play 不接受值 / --play takes no value"));
                    }
                    cli.play = true;
                }
                "--no-guide" => cli.no_guide = true,
                "--no-restore" => cli.no_restore = true,
                "--terminal-guide" => cli.terminal_guide = true,
                "--probe" => cli.probe = true,
                "--json" => cli.json = true,
                "--print-default-config" => cli.print_default_config = true,
                "--quit" => quit_alias = true,
                "--selftest" => cli.selftest = true,
                "--render" => cli.render = true,
                "--daemon-internal" => cli.daemon_internal = true,
                "--help" => cli.help = Some(HelpKind::Long),
                "--version" => cli.version = Some(VersionKind::Long),
                other if removed_option(other) => {
                    return Err(ParseError::new(removed_hint_zh_en(other)));
                }
                _ => {
                    return Err(ParseError::new(format!(
                        "未知参数 / unknown option: {arg}"
                    )))
                }
            }
            i += 1;
            continue;
        }

        // Short options: -h -v -V -m -g; clusters of h/v/V.
        if arg == "-h" {
            cli.help = Some(HelpKind::Short);
            i += 1;
            continue;
        }
        if arg == "-v" || arg == "-V" {
            cli.version = Some(VersionKind::Short);
            i += 1;
            continue;
        }
        let cluster = arg.len() > 2
            && arg[1..].chars().all(|c| matches!(c, 'h' | 'v' | 'V'));
        if cluster {
            if arg.contains('h') {
                cli.help = Some(HelpKind::Short);
            } else {
                cli.version = Some(VersionKind::Short);
            }
            i += 1;
            continue;
        }
        if arg == "-m" || arg.starts_with("-m=") || (arg.starts_with("-m") && arg.len() > 2) {
            let inline = if arg == "-m" {
                None
            } else {
                Some(arg[2..].strip_prefix('=').unwrap_or(&arg[2..]))
            };
            let raw = take_value(argv, &mut i, "-m", inline)?;
            let preset = parse_preset(&raw)?;
            cli.mode_preset = Some(preset);
            i += 1;
            continue;
        }
        if arg == "-g" || arg.starts_with("-g=") || (arg.starts_with("-g") && arg.len() > 2) {
            let inline = if arg == "-g" {
                None
            } else {
                Some(arg[2..].strip_prefix('=').unwrap_or(&arg[2..]))
            };
            let raw = take_value(argv, &mut i, "-g", inline)?;
            let g = GraphicsArg::parse(&raw).ok_or_else(|| {
                ParseError::new(format!(
                    "画面后端不合法 / invalid graphics backend: {raw:?}（auto | kitty | iterm | blocks | off）"
                ))
            })?;
            cli.graphics = Some(g);
            i += 1;
            continue;
        }
        return Err(ParseError::new(format!(
            "未知参数 / unknown option: {arg}"
        )));
    }

    if let Err(message) = validate_session_name(&cli.session) {
        return Err(ParseError::new(format!(
            "会话名不合法 / invalid session name: {message}"
        )));
    }

    if quit_alias {
        if cli.command.is_some() {
            return Err(ParseError::new(
                "--quit 不能与子命令同时使用 / --quit cannot be combined with a command",
            ));
        }
        if !positional_raw.is_empty() {
            return Err(ParseError::new(
                "--quit 不接受路径参数 / --quit does not take paths",
            ));
        }
        cli.command = Some(Command::Quit { all: false });
    }

    cli.paths = positional_raw.iter().map(PathBuf::from).collect();

    let mut args = Args::default();
    args.path = positional_raw
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    args.mode = cli
        .mode_preset
        .map(legacy_mode_arg)
        .unwrap_or(ModeArg::Seq);
    args.volume = cli.volume.unwrap_or(80);
    args.play = cli.play;
    args.graphics = cli.graphics.unwrap_or(GraphicsArg::Auto);
    args.probe = cli.probe;
    args.selftest = cli.selftest;
    args.render = cli.render;
    cli.args = args;

    Ok(cli)
}

// ---------------------------------------------------------------------------
// Help / version (pure renderers for snapshots + tests)
// ---------------------------------------------------------------------------

struct Item {
    group: u8,
    flags: &'static str,
    flags_cn: Option<&'static str>,
    cn: (&'static str, &'static str),
    en: (&'static str, &'static str),
}

const GROUPS: [(&str, &str); 5] = [
    ("会话", "SESSION"),
    ("播放", "PLAYBACK"),
    ("画面", "DISPLAY"),
    ("诊断", "DIAGNOSTICS"),
    ("其它", "MISC"),
];

const ITEMS: &[Item] = &[
    Item {
        group: 0,
        flags: "    --session <NAME>",
        flags_cn: None,
        cn: ("会话名（默认 default）", "会话名只允许 [A-Za-z0-9._-]{1,64}；默认：default。"),
        en: (
            "session name (default: default)",
            "Session names use [A-Za-z0-9._-]{1,64}.\nDefault: default",
        ),
    },
    Item {
        group: 1,
        flags: "[PATH]...",
        flags_cn: Some("[路径]..."),
        cn: (
            "目录 / 音频文件 / .m3u8，可多个",
            "多个路径合并并去重；配合 --play 立即播放。控制命令是保留字，文件名恰好叫 play 时写 ./play。",
        ),
        en: (
            "folders / audio files / .m3u8 (multiple allowed)",
            "Multiple paths are merged and de-duplicated; combine with --play to start playback.\nControl commands are reserved words; use ./play for a file named play.",
        ),
    },
    Item {
        group: 1,
        flags: "-m, --mode <MODE>",
        flags_cn: None,
        cn: (
            "播放模式 seq / rev / shuffle / one / all（默认 seq）",
            "seq 顺序 · rev 倒序 · shuffle 洗牌 · one 单曲循环 · all 列表循环。",
        ),
        en: (
            "playback preset: seq / rev / shuffle / one / all (default seq)",
            "seq in order · rev reversed · shuffle once · one repeat track · all repeat list.",
        ),
    },
    Item {
        group: 1,
        flags: "    --volume <0-100>",
        flags_cn: None,
        cn: (
            "初始音量（默认取配置 70）",
            "0-100 的整数；未指定时使用 config.toml 的 playback.volume（默认 70）；会话中调整写入会话快照，不回写配置。",
        ),
        en: (
            "starting volume (default: config playback.volume = 70)",
            "Integer from 0 to 100; when omitted, playback.volume from config.toml is used (default 70). Runtime changes live in the session snapshot, not in config.toml.",
        ),
    },
    Item {
        group: 1,
        flags: "    --play",
        flags_cn: None,
        cn: ("扫描/建立曲库后立即播放", "带路径时替换队列并播放第一首。"),
        en: (
            "start playing after the library/queue is built",
            "With paths: replaces the queue and plays the first track.",
        ),
    },
    Item {
        group: 2,
        flags: "-g, --graphics <BACKEND>",
        flags_cn: None,
        cn: (
            "封面方式 auto / kitty / iterm / blocks / off",            "auto 自动探测；其余强制指定后端。默认：auto。",
        ),
        en: (
            "cover backend: auto / kitty / iterm / blocks / off",
            "auto probes the terminal; the others force a backend. Default: auto.",
        ),
    },
    Item {
        group: 2,
        flags: "    --no-guide",
        flags_cn: None,
        cn: ("本次不显示终端引导", "跳过不支持 Kitty 终端时的安装引导面板。"),
        en: (
            "skip the terminal install guide for this run",
            "Suppresses the install guide when the terminal lacks Kitty graphics.",
        ),
    },
    Item {
        group: 2,
        flags: "    --terminal-guide",
        flags_cn: None,
        cn: ("打开终端安装引导", "打印推荐终端、brew 命令与 tmux/SSH 提示后退出。"),
        en: (
            "show the terminal install guide",
            "Prints recommended terminals, brew commands, links and tmux/SSH hints, then exits.",
        ),
    },
    Item {
        group: 3,
        flags: "    --probe [--json]",
        flags_cn: None,
        cn: (
            "打印终端/音频后端探测后退出",
            "列出 TERM、图形协议支持、背景明暗、单元格尺寸、音频后端与路径；--json 输出 JSON。",
        ),
        en: (
            "print terminal/audio backend capabilities and exit",
            "Shows TERM, graphics support, background, cell size, audio backend and paths; --json prints JSON.",
        ),
    },
    Item {
        group: 3,
        flags: "    --lang <cn|en>",
        flags_cn: None,
        cn: (
            "界面语言；单独使用只写配置、不启动界面",
            "写入 ~/.config/ym/ymp/config.toml 的 lang（保留其它键与注释），也可在 TUI 设置页切换；旧 ~/.config/ymp/config 的 lang 自动迁移，旧文件保留。",
        ),
        en: (
            "UI language; alone it only saves the preference",
            "Writes lang in ~/.config/ym/ymp/config.toml preserving other keys and comments; also switchable in TUI settings. Legacy ~/.config/ymp/config lang is migrated and the old file kept.",
        ),
    },
    Item {
        group: 4,
        flags: "-h",
        flags_cn: None,
        cn: ("简洁说明", "每个功能一句话；用 --help 看完整说明。"),
        en: ("this summary", "One line per option; use --help for the full text."),
    },
    Item {
        group: 4,
        flags: "    --help",
        flags_cn: None,
        cn: ("完整说明：取值、默认值、示例、退出码", "即本页内容。"),
        en: ("full text: values, defaults, examples, exit codes", "What you are reading."),
    },
    Item {
        group: 4,
        flags: "-v, --version",
        flags_cn: None,
        cn: ("版本（--version 给完整信息）", "-v 打一行版本号；--version 打构建、解码、音频与许可信息。"),
        en: (
            "version (--version prints the full block)",
            "-v prints one line; --version prints build, decoders, audio backend and licence.",
        ),
    },
];

const COMMANDS: &[Item] = &[
    Item {
        group: 0,
        flags: "status [--json]",
        flags_cn: None,
        cn: ("显示会话状态", "当前曲、位置、音量、模式、队列与客户端；--json 输出单行 JSON；无会话退出 3。"),
        en: (
            "show session status",
            "Track, position, volume, mode, queue and clients; --json prints JSON; exits 3 without a session.",
        ),
    },
    Item {
        group: 0,
        flags: "play [PATH...]",
        flags_cn: None,
        cn: ("播放；给路径时以它们建立队列并播放", "不带路径继续当前队列；带路径替换队列并播放第一首。"),
        en: (
            "play; with paths replace the queue and start playing",
            "Without paths resumes the current queue; with paths replaces it and plays the first track.",
        ),
    },
    Item {
        group: 0,
        flags: "pause | toggle",
        flags_cn: None,
        cn: ("暂停 / 播放-暂停切换", "toggle 在播放与暂停间切换（停止时播放当前队列）。"),
        en: ("pause / toggle play-pause", "toggle switches play/pause (starts the current queue when stopped)."),
    },
    Item {
        group: 0,
        flags: "next | prev",
        flags_cn: None,
        cn: ("下一首 / 上一首", "prev 优先回到历史中实际播放过的上一首。"),
        en: ("next / previous track", "prev prefers the previous actually played track from history."),
    },
    Item {
        group: 0,
        flags: "seek <+5 | -5 | mm:ss>",
        flags_cn: None,
        cn: ("相对或绝对跳转", "+N / -N 秒；mm:ss 或 h:mm:ss 绝对位置；夹到曲长。"),
        en: ("seek relative or absolute", "+N / -N seconds; mm:ss or h:mm:ss absolute; clamped to duration."),
    },
    Item {
        group: 0,
        flags: "volume <0-100 | +5 | -5>",
        flags_cn: None,
        cn: ("设置或相对调整音量", "0-100 绝对值，或 +N / -N 相对调整。"),
        en: ("set or adjust volume", "0-100 absolute, or +N / -N relative."),
    },
    Item {
        group: 0,
        flags: "sessions [--json]",
        flags_cn: None,
        cn: ("列出运行中的会话", "--json 输出数组；没有会话时正常退出 0。"),
        en: ("list running sessions", "--json prints an array; exits 0 when none run."),
    },
    Item {
        group: 0,
        flags: "quit [--all]",
        flags_cn: None,
        cn: ("停止并结束会话", "保存快照并退出；--all 结束所有会话。"),
        en: ("stop and end the session", "Stops playback, saves the snapshot and exits; --all ends every session."),
    },
];

fn flag_of(it: &Item, en: bool) -> &'static str {    if en {
        it.flags
    } else {
        it.flags_cn.unwrap_or(it.flags)
    }
}

fn pad_display(s: &str, width: usize) -> String {
    let w = i18n::width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

fn lang_pick(en: bool, cn: &str, en_text: &str) -> String {
    if en {
        en_text.to_string()
    } else {
        cn.to_string()
    }
}

// ---------------------------------------------------------------------------
// CLI visual system (design 7.2 - 7.9)
// ---------------------------------------------------------------------------

/// Width / colour environment for help, version and error output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderEnv {
    /// Emit SGR sequences. When false the layout is identical but plain:
    /// indentation, the section markers and the uppercase labels all stay.
    pub color: bool,
    /// Effective content width (design 7.3: clamp(terminal - 2, 56, 100)).
    pub width: usize,
    /// Colour depth of the palette.
    pub depth: ColorDepth,
    /// Terminal background is light.
    pub light: bool,
}

impl RenderEnv {
    /// Deterministic plain environment (snapshots, tests, pipes).
    #[allow(dead_code)]
    pub fn plain() -> Self {
        Self {
            color: false,
            width: 92,
            depth: ColorDepth::None,
            light: false,
        }
    }

    /// Detect from stdout and the environment. Never queries the terminal, so
    /// help and version output can never block.
    pub fn detect() -> Self {
        use std::io::IsTerminal;
        let is_tty = std::io::stdout().is_terminal();
        let term = std::env::var("TERM").ok();
        let no_color = std::env::var_os("NO_COLOR")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let force = std::env::var("CLICOLOR_FORCE")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        let columns = std::env::var("COLUMNS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok());
        let ioctl = if is_tty { stdout_columns() } else { None };
        let color = resolve_color(is_tty, term.as_deref(), no_color, force);
        let depth = if color {
            ColorDepth::from_env_lookup(|name| std::env::var(name).ok())
        } else {
            ColorDepth::None
        };
        // Environment heuristics only: an OSC 11 probe would block here, and a
        // failed probe means dark anyway (design 7.1.4).
        let light = Caps::from_env_lookup(|name| std::env::var(name).ok()).light;
        Self {
            color,
            width: resolve_width(columns, ioctl, is_tty),
            depth,
            light,
        }
    }
}

/// Colour decision (design 7.1.3): NO_COLOR wins, then CLICOLOR_FORCE
/// (which overrides a non-TTY stdout and TERM=dumb), then a non-TTY
/// stdout, then TERM=dumb or unset.
pub fn resolve_color(is_tty: bool, term: Option<&str>, no_color: bool, force: bool) -> bool {
    if no_color {
        return false;
    }
    if force {
        return true;
    }
    if !is_tty {
        return false;
    }
    match term {
        Some(term) => {
            let term = term.trim();
            !term.is_empty() && term != "dumb"
        }
        None => false,
    }
}

/// Effective width (design 7.3). COLUMNS overrides the ioctl width; without
/// either a pipe falls back to 80; one column is reserved on the right and the
/// result is clamped to 56..=100.
pub fn resolve_width(columns: Option<usize>, ioctl: Option<usize>, is_tty: bool) -> usize {
    let raw = columns
        .or_else(|| if is_tty { ioctl } else { None })
        .unwrap_or(80);
    raw.saturating_sub(2).clamp(56, 100)
}

fn stdout_columns() -> Option<usize> {
    use std::os::unix::io::AsRawFd;
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(std::io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_col > 0 {
        Some(ws.ws_col as usize)
    } else {
        None
    }
}

/// Paths rendered as accent.primary + underline (design 7.2: the loudest
/// element). Longest match wins.
const PATH_TOKENS: &[&str] = &[
    "~/.config/ym/ymp/config.toml",
    "~/.config/ym/ymp/themes/<name>.toml",
    "~/.config/ym/ymp/playlists/*.m3u8",
    "~/.config/ymp/config",
    "~/.config/ymp/",
];

/// Palette bound to one render environment; tokens come from theme.rs so the
/// CLI and the TUI cannot drift (design 7.1.4).
struct Painter {
    tokens: ThemeTokens,
    depth: ColorDepth,
    color: bool,
}

impl Painter {
    fn new(env: &RenderEnv) -> Self {
        let name = if env.light { "paper" } else { "midnight" };
        let tokens = theme::builtin(name).unwrap_or_else(|| ThemeBase::Dark.builtin());
        Self {
            tokens,
            depth: env.depth,
            color: env.color,
        }
    }

    fn paint(&self, text: &str, id: TokenId, bold: bool, underline: bool) -> String {
        if !self.color || text.is_empty() {
            return text.to_string();
        }
        let mut prefix = String::new();
        if bold {
            prefix.push_str("\x1b[1m");
        }
        if underline {
            prefix.push_str("\x1b[4m");
        }
        prefix.push_str(&self.tokens.sgr(id, self.depth, true).unwrap_or_default());
        if prefix.is_empty() {
            return text.to_string();
        }
        format!("{prefix}{text}\x1b[0m")
    }

    /// Flags in accent.secondary, placeholders in angle or square brackets in
    /// accent.tertiary.
    fn flag(&self, flag: &str) -> String {
        let mut out = String::new();
        let mut buf = String::new();
        let mut in_placeholder = false;
        for c in flag.chars() {
            let open = c == '<' || c == '[';
            let close = c == '>' || c == ']';
            if open && !in_placeholder {
                if !buf.is_empty() {
                    out.push_str(&self.paint(&buf, TokenId::AccentSecondary, false, false));
                    buf.clear();
                }
                in_placeholder = true;
                buf.push(c);
            } else if close && in_placeholder {
                buf.push(c);
                out.push_str(&self.paint(&buf, TokenId::AccentTertiary, false, false));
                buf.clear();
                in_placeholder = false;
            } else {
                buf.push(c);
            }
        }
        if !buf.is_empty() {
            let id = if in_placeholder {
                TokenId::AccentTertiary
            } else {
                TokenId::AccentSecondary
            };
            out.push_str(&self.paint(&buf, id, false, false));
        }
        out
    }

    /// Base token plus underlined config paths.
    fn with_paths(&self, line: &str, base: TokenId) -> String {
        let mut out = String::new();
        let mut rest = line;
        while !rest.is_empty() {
            let hit = PATH_TOKENS
                .iter()
                .filter_map(|path| rest.find(path).map(|index| (index, *path)))
                .min_by(|a, b| a.0.cmp(&b.0).then(b.1.len().cmp(&a.1.len())));
            match hit {
                Some((index, path)) => {
                    if index > 0 {
                        out.push_str(&self.paint(&rest[..index], base, false, false));
                    }
                    out.push_str(&self.paint(path, TokenId::AccentPrimary, false, true));
                    rest = &rest[index + path.len()..];
                }
                None => {
                    out.push_str(&self.paint(rest, base, false, false));
                    rest = "";
                }
            }
        }
        out
    }
}

/// Characters that must not start a line (design 7.3 kinsoku).
const NO_LINE_START: &str = "，。、）」』：；！？,.;:!?)";
/// Characters that must not end a line.
const NO_LINE_END: &str = "（「『([";

fn is_wide(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 |
        0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60 |
        0xFFE0..=0xFFE6 | 0x20000..=0x3FFFD)
}

/// Split a paragraph into wrap units: words, single spaces, and every CJK /
/// punctuation character on its own so CJK can break anywhere.
fn split_units(s: &str) -> Vec<String> {
    let mut units = Vec::new();
    let mut word = String::new();
    for c in s.chars() {
        if c == ' ' {
            if !word.is_empty() {
                units.push(std::mem::take(&mut word));
            }
            units.push(c.to_string());
        } else if is_wide(c) || NO_LINE_START.contains(c) || NO_LINE_END.contains(c) {
            if !word.is_empty() {
                units.push(std::mem::take(&mut word));
            }
            units.push(c.to_string());
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        units.push(word);
    }
    units
}

/// Hard-break an over-long unit by display width.
fn hard_break(unit: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut w = 0usize;
    for c in unit.chars() {
        let cw = if is_wide(c) { 2 } else { 1 };
        if w + cw > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(c);
        w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Wrap text to a display width (design 7.3): latin breaks on spaces, over-long
/// words hard-break, CJK breaks anywhere with simple kinsoku rules, explicit
/// newlines are preserved.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let mut cur: Vec<String> = Vec::new();
        let mut cur_w = 0usize;
        for unit in split_units(para) {
            let uw = i18n::width(&unit);
            let only_space = unit.chars().all(|c| c == ' ');
            if cur.is_empty() {
                if only_space {
                    continue;
                }
                if uw > width {
                    let mut pieces = hard_break(&unit, width);
                    let last = pieces.pop().unwrap_or_default();
                    for piece in pieces {
                        lines.push(piece);
                    }
                    cur_w = i18n::width(&last);
                    cur.push(last);
                } else {
                    cur_w = uw;
                    cur.push(unit);
                }
                continue;
            }
            if cur_w + uw <= width {
                cur_w += uw;
                cur.push(unit);
                continue;
            }
            let no_start = unit.chars().all(|c| NO_LINE_START.contains(c));
            let ends_with_opener = cur
                .last()
                .map(|last| last.chars().all(|c| NO_LINE_END.contains(c)))
                .unwrap_or(false);            let mut carry: Vec<String> = Vec::new();            let mut hang = false;            if no_start || ends_with_opener {
                // Move trailing units down until the next line starts with
                // an allowed character, the current line no longer ends
                // with an opener, and the moved text still fits.
                let mut moved: Vec<String> = Vec::new();
                let mut moved_w = 0usize;
                let mut ok = false;
                while cur.len() > 1 {
                    let last = cur.pop().unwrap();
                    moved_w += i18n::width(&last);
                    moved.push(last);
                    if moved_w + uw > width {
                        break;
                    }
                    let starts_bad = moved
                        .last()
                        .map(|u| u.chars().all(|c| NO_LINE_START.contains(c)))
                        .unwrap_or(false);
                    let ends_bad = cur
                        .last()
                        .map(|u| u.chars().all(|c| NO_LINE_END.contains(c)))
                        .unwrap_or(false);
                    if !starts_bad && !ends_bad {
                        ok = true;
                        break;
                    }
                }
                if ok {
                    moved.reverse();
                    carry = moved;
                } else {
                    moved.reverse();
                    for back in moved {
                        cur.push(back);
                    }
                    hang = no_start;
                }
            }
            if hang {
                // Both rules cannot hold: keep the punctuation on this
                // line rather than starting the next line with it.
                cur.push(unit);
                lines.push(cur.concat());
                cur = Vec::new();
                cur_w = 0;
                continue;
            }
            lines.push(cur.concat());
            cur = carry;
            cur_w = cur.iter().map(|u| i18n::width(u)).sum();
            if only_space {
                continue;
            }
            if uw > width {
                let mut pieces = hard_break(&unit, width);
                let last = pieces.pop().unwrap_or_default();
                for piece in pieces {
                    lines.push(piece);
                }
                let lw = i18n::width(&last);
                cur.push(last);
                cur_w += lw;
            } else {
                cur.push(unit);
                cur_w += uw;
            }
        }
        if !cur.is_empty() || para.is_empty() {
            lines.push(cur.concat());
        }
    }
    lines
}

/// One help row: flag, one-line summary and optional detail paragraph.
#[derive(Debug, Clone)]
struct Entry {
    flag: String,
    summary: String,
    detail: String,
}

fn item_entry(it: &Item, en: bool, long: bool) -> Entry {
    let (summary, detail) = if en { it.en } else { it.cn };
    Entry {
        flag: flag_of(it, en).trim().to_string(),
        summary: summary.to_string(),
        detail: if long { detail.to_string() } else { String::new() },
    }
}

/// Section colours (design 7.2 group table).
fn group_token(group: u8) -> TokenId {
    match group {
        0 => TokenId::AccentSecondary, // SESSION
        1 => TokenId::AccentPrimary,   // PLAYBACK
        2 => TokenId::AccentTertiary,  // DISPLAY
        3 => TokenId::StateInfo,       // DIAGNOSTICS
        _ => TokenId::TextMuted,       // MISC
    }
}

const EXAMPLES: &[(&str, &str, &str)] = &[
    ("ymp ~/Music/Album", "以该文件夹打开界面", "open the UI on a folder"),
    ("ymp ~/Music --play -m shuffle", "扫描后立刻随机播放", "scan, then shuffle-play"),
    ("ymp play ~/Music/Album", "在运行中的会话里播放文件夹", "play a folder in the running session"),
    ("ymp --session work status --json", "机器可读状态", "machine-readable status"),
    ("ymp --session work toggle", "暂停 / 继续", "pause / resume"),
    ("ymp --probe --json", "探测终端与音频后端", "probe terminal + audio backend"),
    ("ymp --lang en --help", "看英文说明", "this text in English"),
];

/// Rows of the CONFIG block: (cn label, en label, cn value, en value, cn note,
/// en note).
const CONFIG_ROWS: &[(&str, &str, &str, &str, &str, &str)] = &[
    (
        "主配置",
        "main",
        "~/.config/ym/ymp/config.toml",
        "~/.config/ym/ymp/config.toml",
        "YM_CONFIG_DIR / XDG_CONFIG_HOME 优先",
        "YM_CONFIG_DIR / XDG_CONFIG_HOME win",
    ),
    (
        "主题",
        "themes",
        "~/.config/ym/ymp/themes/<name>.toml",
        "~/.config/ym/ymp/themes/<name>.toml",
        "",
        "",
    ),
    (
        "播放列表",
        "playlists",
        "~/.config/ym/ymp/playlists/*.m3u8",
        "~/.config/ym/ymp/playlists/*.m3u8",
        "",
        "",
    ),
    (
        "旧配置",
        "legacy",
        "~/.config/ymp/config 的 lang 会自动迁移到新文件，旧文件保留",
        "lang from ~/.config/ymp/config is migrated automatically; the old file is kept",
        "确认无误后可手动删除 ~/.config/ymp/",
        "Delete ~/.config/ymp/ by hand once you checked it",
    ),
];

/// Rows of the long version block; an empty value means "build target".
const VERSION_ROWS: &[(&str, &str, &str, &str, &str, &str)] = &[
    ("构建目标", "build", "", "", "", ""),
    (
        "解码后端",
        "decoders",
        "Symphonia（mp3 / flac / m4a-aac / ogg / opus / wav / aiff）",
        "Symphonia (mp3 / flac / m4a-aac / ogg / opus / wav / aiff)",
        "+ macOS AudioToolbox（ALAC）",
        "+ macOS AudioToolbox (ALAC)",
    ),
    ("音频后端", "audio", "CoreAudio（cpal）", "CoreAudio (cpal)", "", ""),
    (
        "终端要求",
        "terminal",
        "24-bit 彩色 + UTF-8；封面建议 Kitty 图形协议（否则回退半块字符）",
        "24-bit colour + UTF-8; Kitty graphics recommended for cover art",
        "",
        "",
    ),
    ("许可", "licence", "MITNC-1.0", "MITNC-1.0", "", ""),
    (
        "配置",
        "config",
        "~/.config/ym/ymp/config.toml",
        "~/.config/ym/ymp/config.toml",
        "旧 ~/.config/ymp/config 的 lang 自动迁移，旧文件保留",
        "lang from the legacy ~/.config/ymp/config is migrated; old file kept",
    ),
];

const EXIT_CODES: &[(u8, &str, &str)] = &[
    (0, "成功", "success"),
    (1, "运行时 / 音频错误", "runtime/audio error"),
    (2, "用法或配置错误", "usage or config error"),
    (3, "找不到运行中的会话", "no running session"),
    (4, "终端不支持且用户选择退出", "terminal unsupported and user quit"),
];

/// Sub-actions of commands that have them. The slim CLI has no action
/// subcommands anymore; the table stays for the sub-help renderer.
#[allow(dead_code)]
struct SubHelp {
    name: &'static str,
    usage: &'static [&'static str],
    actions: &'static [(&'static str, &'static str, &'static str)],
    examples: &'static [&'static str],
}

const SUB_HELP: &[SubHelp] = &[];

/// The COMMANDS row that documents a subcommand name.
fn command_item(name: &str) -> Option<&'static Item> {
    COMMANDS.iter().find(|it| {
        it.flags
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|word| word == name)
    })
}

/// Subcommand help request (design 7.7): a subcommand name plus a help flag.
/// None when either is missing.
fn subcommand_help_request(argv: &[String]) -> Option<String> {
    let mut name: Option<String> = None;
    let mut want_help = false;
    for arg in argv {
        if arg == "--" {
            break;
        }
        if name.is_none() && is_subcommand(arg) {
            name = Some(arg.clone());
            continue;
        }
        if arg == "-h" || arg == "--help" {
            want_help = true;
        } else if arg.len() > 2
            && arg.starts_with('-')
            && !arg.starts_with("--")
            && arg[1..].chars().all(|c| c == 'h')
        {
            want_help = true;
        }
    }
    match (name, want_help) {
        (Some(name), true) => Some(name),
        _ => None,
    }
}

struct Renderer {
    env: RenderEnv,
    paint: Painter,
    en: bool,
    flag_col: usize,
    narrow: bool,
}

impl Renderer {
    fn new(env: RenderEnv, en: bool, entries: &[Entry]) -> Self {
        let max_flag = entries
            .iter()
            .map(|entry| i18n::width(&entry.flag))
            .max()
            .unwrap_or(0);
        Self {
            paint: Painter::new(&env),
            narrow: env.width < 72,
            flag_col: (max_flag + 2).min(38),
            env,
            en,
        }
    }

    fn line(&self, out: &mut String, indent: usize, text: &str, id: TokenId) {
        let painted = self.paint.with_paths(text, id);
        let _ = writeln!(out, "{}{painted}", " ".repeat(indent));
    }

    fn brand(&self, out: &mut String, tagline: &str) {
        let name = self.paint.paint(NAME, TokenId::AccentPrimary, true, false);
        let version = self.paint.paint(VERSION, TokenId::TextSecondary, false, false);
        let dot = self.paint.paint("·", TokenId::TextMuted, false, false);
        let tag = self.paint.paint(tagline, TokenId::TextSecondary, false, false);
        let _ = writeln!(out, "{name} {version} {dot} {tag}");
    }

    fn section(&self, out: &mut String, cn: &str, label: &str, color: TokenId) {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        let bar = self.paint.paint("▌", color, false, false);
        if self.en {
            let title = self.paint.paint(label, color, true, false);
            let _ = writeln!(out, "{bar}{title}");
        } else {
            let title = self.paint.paint(cn, color, true, false);
            let tag = self.paint.paint(label, TokenId::TextMuted, false, false);
            let _ = writeln!(out, "{bar}{title} {tag}");
        }
    }

    fn entry(&self, out: &mut String, entry: &Entry) {
        let flag_w = i18n::width(&entry.flag);
        let desc_col = 2 + self.flag_col;
        let desc_w = self.env.width.saturating_sub(desc_col).max(8);
        let summary = if entry.summary.trim().is_empty() {
            Vec::new()
        } else {
            wrap_text(&entry.summary, desc_w)
        };
        // A flag wider than its column (or than the terminal in narrow
        // mode) is wrapped instead of overflowing the line.
        let flag_limit = if self.narrow {
            self.env.width.saturating_sub(2).max(8)
        } else {
            self.flag_col.saturating_sub(1).max(8)
        };
        let flag_lines = if flag_w <= flag_limit {
            vec![entry.flag.clone()]
        } else {
            wrap_text(&entry.flag, flag_limit)
        };
        let two_column = !self.narrow
            && !summary.is_empty()
            && flag_lines.len() == 1
            && flag_w + 1 <= self.flag_col;
        if two_column {
            let flag = self.paint.flag(&entry.flag);
            let gap = " ".repeat(self.flag_col - flag_w);
            for (index, line) in summary.iter().enumerate() {
                let painted = self.paint.with_paths(line, TokenId::TextPrimary);
                if index == 0 {
                    let _ = writeln!(out, "  {flag}{gap}{painted}");
                } else {
                    let _ = writeln!(out, "{}{painted}", " ".repeat(desc_col));
                }
            }
        } else {
            for line in &flag_lines {
                let painted = self.paint.flag(line);
                let _ = writeln!(out, "  {painted}");
            }
            let indent = if self.narrow || summary.is_empty() {
                4
            } else {
                desc_col
            };
            for line in &summary {
                self.line(out, indent, line, TokenId::TextPrimary);
            }
        }
        let detail_w = self.env.width.saturating_sub(6).max(8);
        for para in entry.detail.lines() {
            for line in wrap_text(para, detail_w) {
                self.line(out, 6, &line, TokenId::TextSecondary);
            }
        }
    }

    /// Label / value / note rows with an aligned value column.
    fn kv_rows(&self, out: &mut String, rows: &[(String, String, String)]) {
        let label_w = rows
            .iter()
            .map(|(label, _, _)| i18n::width(label))
            .max()
            .unwrap_or(0);
        let value_col = 2 + label_w + 2;
        let value_w = self.env.width.saturating_sub(value_col).max(8);
        for (label, value, note) in rows {
            let painted_label = self.paint.paint(label, TokenId::TextSecondary, false, false);
            let gap = " ".repeat(label_w - i18n::width(label) + 2);
            for (index, line) in wrap_text(value, value_w).iter().enumerate() {
                let painted = self.paint.with_paths(line, TokenId::TextPrimary);
                if index == 0 {
                    let _ = writeln!(out, "  {painted_label}{gap}{painted}");
                } else {
                    let _ = writeln!(out, "{}{painted}", " ".repeat(value_col));
                }
            }
            if !note.is_empty() {
                for line in wrap_text(note, value_w) {
                    let painted = self.paint.with_paths(&line, TokenId::TextSecondary);
                    let _ = writeln!(out, "{}{painted}", " ".repeat(value_col));
                }
            }
        }
    }

    fn examples(&self, out: &mut String, rows: &[(&str, &str)]) {
        let cmd_w = rows
            .iter()
            .map(|(cmd, _)| i18n::width(cmd))
            .max()
            .unwrap_or(0);
        let note_col = 2 + 2 + cmd_w + 2;
        let note_w = self.env.width.saturating_sub(note_col).max(8);
        for (cmd, note) in rows {
            let prompt = self.paint.paint("$", TokenId::AccentSecondary, false, false);
            let command = self.paint.with_paths(cmd, TokenId::TextPrimary);
            let gap = " ".repeat(cmd_w - i18n::width(cmd) + 2);
            let notes = if note.trim().is_empty() {
                Vec::new()
            } else {
                wrap_text(note, note_w)
            };
            if notes.is_empty() {
                let _ = writeln!(out, "  {prompt} {command}");
                continue;
            }
            for (index, line) in notes.iter().enumerate() {
                let painted = self.paint.with_paths(line, TokenId::TextMuted);
                if index == 0 {
                    let _ = writeln!(out, "  {prompt} {command}{gap}{painted}");
                } else {
                    let _ = writeln!(out, "{}{painted}", " ".repeat(note_col));
                }
            }
        }
    }

    fn exit_codes(&self, out: &mut String, rows: &[(u8, &str)]) {
        let cell = |code: u8, text: &str| -> usize {
            2 + i18n::width(&code.to_string()) + 2 + i18n::width(text)
        };
        let col_w = rows
            .iter()
            .map(|(code, text)| cell(*code, text))
            .max()
            .unwrap_or(0)
            + 4;
        let per_row = if self.narrow || self.env.width < col_w * 2 {
            1
        } else {
            2
        };
        for chunk in rows.chunks(per_row) {
            let mut line = String::new();
            for (index, (code, text)) in chunk.iter().enumerate() {
                let num = self
                    .paint
                    .paint(&code.to_string(), TokenId::AccentSecondary, true, false);
                let desc = self.paint.paint(text, TokenId::TextPrimary, false, false);
                line.push_str(&format!("{num}  {desc}"));
                if index + 1 < chunk.len() {
                    line.push_str(&" ".repeat(col_w.saturating_sub(cell(*code, text))));
                }
            }
            let _ = writeln!(out, "  {line}");
        }
    }
}

fn config_rows(en: bool) -> Vec<(String, String, String)> {
    CONFIG_ROWS
        .iter()
        .map(|(cn, en_label, cn_value, en_value, cn_note, en_note)| {
            (
                lang_pick(en, cn, en_label),
                lang_pick(en, cn_value, en_value),
                lang_pick(en, cn_note, en_note),
            )
        })
        .collect()
}

fn version_rows(en: bool, target: &str) -> Vec<(String, String, String)> {
    VERSION_ROWS
        .iter()
        .map(|(cn, en_label, cn_value, en_value, cn_note, en_note)| {
            let value = lang_pick(en, cn_value, en_value);
            let value = if value.is_empty() {
                target.to_string()
            } else {
                value
            };
            (
                lang_pick(en, cn, en_label),
                value,
                lang_pick(en, cn_note, en_note),
            )
        })
        .collect()
}

/// Subcommand help page; None when the name is not a subcommand.
pub fn render_subcommand_help(name: &str, en: bool, env: &RenderEnv) -> Option<String> {
    let item = command_item(name)?;
    let summary = if en { item.en.0 } else { item.cn.0 };
    let detail = if en { item.en.1 } else { item.cn.1 };
    let sub = SUB_HELP.iter().find(|sub| sub.name == name);

    let mut usage_entries: Vec<Entry> = Vec::new();
    let mut action_entries: Vec<Entry> = Vec::new();
    match sub {
        Some(sub) => {
            for suffix in sub.usage {
                usage_entries.push(Entry {
                    flag: format!("{NAME} [GLOBAL] {suffix}"),
                    summary: String::new(),
                    detail: String::new(),
                });
            }
            for (action, cn, en_text) in sub.actions {
                action_entries.push(Entry {
                    flag: (*action).to_string(),
                    summary: lang_pick(en, cn, en_text),
                    detail: String::new(),
                });
            }
        }
        None => usage_entries.push(Entry {
            flag: format!("{NAME} [GLOBAL] {}", flag_of(item, en).trim()),
            summary: summary.to_string(),
            detail: detail.to_string(),
        }),
    }

    let mut all = usage_entries.clone();
    all.extend(action_entries.iter().cloned());
    let renderer = Renderer::new(*env, en, &all);

    let mut out = String::new();
    let brand = renderer
        .paint
        .paint(&format!("{NAME} {name}"), TokenId::AccentPrimary, true, false);
    let dot = renderer.paint.paint("·", TokenId::TextMuted, false, false);
    let tag = renderer.paint.paint(summary, TokenId::TextSecondary, false, false);
    let _ = writeln!(out, "{brand} {dot} {tag}");
    renderer.section(&mut out, "用法", "USAGE", TokenId::AccentSecondary);
    for entry in &usage_entries {
        renderer.entry(&mut out, entry);
    }
    if let Some(sub) = sub {
        renderer.section(&mut out, "子命令", "SUBCOMMANDS", TokenId::StateSuccess);
        for entry in &action_entries {
            renderer.entry(&mut out, entry);
        }
        if !sub.examples.is_empty() {
            renderer.section(&mut out, "示例", "EXAMPLES", TokenId::AccentTertiary);
            let rows: Vec<(&str, &str)> = sub.examples.iter().map(|cmd| (*cmd, "")).collect();
            renderer.examples(&mut out, &rows);
        }
    }
    renderer.section(&mut out, "配置", "CONFIG", TokenId::AccentPrimary);
    let main_row: Vec<(String, String, String)> = config_rows(en).into_iter().take(1).collect();
    renderer.kv_rows(&mut out, &main_row);
    renderer.section(&mut out, "退出码", "EXIT CODES", TokenId::StateInfo);
    let codes: Vec<(u8, &str)> = EXIT_CODES
        .iter()
        .filter(|(code, _, _)| *code != 4)
        .map(|(code, cn, en_text)| (*code, if en { *en_text } else { *cn }))
        .collect();
    renderer.exit_codes(&mut out, &codes);
    Some(out)
}

/// Error block (design 7.9): a single greppable first line, indented label rows
/// and the exit code last.
pub fn render_error(
    message: &str,
    hint: Option<&str>,
    code: i32,
    en: bool,
    env: &RenderEnv,
) -> String {
    let paint = Painter::new(env);
    let mut out = String::new();
    let prefix = paint.paint(&format!("{NAME}:"), TokenId::TextPrimary, true, false);
    let label = paint.paint(
        if en { "error" } else { "错误" },
        TokenId::StateDanger,
        true,
        false,
    );
    let sep = if en { ": " } else { "：" };
    let body = paint.paint(message, TokenId::TextPrimary, false, false);
    let _ = writeln!(out, "{prefix} {label}{sep}{body}");

    let mut rows: Vec<(String, String)> = Vec::new();
    if let Some(hint) = hint {
        rows.push((lang_pick(en, "提示：", "hint:"), hint.to_string()));
    }
    rows.push((lang_pick(en, "退出码", "exit code"), code.to_string()));
    for (label, content) in rows {
        // A full-width colon already carries the spacing; ASCII labels need a space.
        let gap = if label.ends_with('：') { "" } else { " " };
        let painted_label = paint.paint(&label, TokenId::TextMuted, false, false);
        let painted_content = paint.paint(&content, TokenId::TextSecondary, false, false);
        let _ = writeln!(out, "      {painted_label}{gap}{painted_content}");
    }
    out
}


/// Render -h (long=false) or --help (long=true) as plain text.
#[allow(dead_code)]
pub fn render_help(en: bool, long: bool) -> String {
    render_help_styled(en, long, &RenderEnv::plain())
}

/// Same renderer, with colour and width from a render environment
/// (design 7.2 - 7.6).
pub fn render_help_styled(en: bool, long: bool, env: &RenderEnv) -> String {
    let tagline = if en { TAGLINE_EN } else { TAGLINE_CN };
    let usage_entries = vec![
        Entry {
            flag: format!("{NAME} [OPTIONS] [PATH]..."),
            summary: lang_pick(
                en,
                "启动或附加默认会话的界面",
                "open the UI on the default session",
            ),
            detail: String::new(),
        },
        Entry {
            flag: format!("{NAME} [GLOBAL] <COMMAND> [ARGS]"),
            summary: lang_pick(en, "控制已有会话，不进入界面", "control a running session, no UI"),
            detail: if long {
                lang_pick(
                    en,
                    "控制命令不会自动拉起守护进程（找不到会话返回 3）",
                    "control commands never spawn a daemon (exit 3 when no session runs)",
                )
            } else {
                String::new()
            },
        },
    ];
    let item_entries: Vec<Entry> = ITEMS.iter().map(|it| item_entry(it, en, long)).collect();
    let command_entries: Vec<Entry> = COMMANDS.iter().map(|it| item_entry(it, en, long)).collect();

    let mut all = usage_entries.clone();
    all.extend(item_entries.iter().cloned());
    all.extend(command_entries.iter().cloned());
    let renderer = Renderer::new(*env, en, &all);

    let mut out = String::new();
    renderer.brand(&mut out, tagline);
    renderer.section(&mut out, "用法", "USAGE", TokenId::AccentSecondary);
    for entry in &usage_entries {
        renderer.entry(&mut out, entry);
    }

    if long {
        let mut group = u8::MAX;
        for (index, it) in ITEMS.iter().enumerate() {
            if it.group != group {
                group = it.group;
                let (cn, label) = GROUPS[group as usize];
                renderer.section(&mut out, cn, label, group_token(group));
            }
            renderer.entry(&mut out, &item_entries[index]);
        }
        renderer.section(&mut out, "命令", "COMMANDS", TokenId::StateSuccess);
        for entry in &command_entries {
            renderer.entry(&mut out, entry);
        }
        renderer.section(&mut out, "示例", "EXAMPLES", TokenId::AccentTertiary);
        let rows: Vec<(&str, &str)> = EXAMPLES
            .iter()
            .map(|(cmd, cn, en_text)| (*cmd, if en { *en_text } else { *cn }))
            .collect();
        renderer.examples(&mut out, &rows);
        renderer.section(&mut out, "配置", "CONFIG", TokenId::AccentPrimary);
        renderer.kv_rows(&mut out, &config_rows(en));
        renderer.section(&mut out, "退出码", "EXIT CODES", TokenId::StateInfo);
        let codes: Vec<(u8, &str)> = EXIT_CODES
            .iter()
            .map(|(code, cn, en_text)| (*code, if en { *en_text } else { *cn }))
            .collect();
        renderer.exit_codes(&mut out, &codes);
    } else {
        renderer.section(&mut out, "选项", "OPTIONS", TokenId::AccentPrimary);
        for entry in &item_entries {
            renderer.entry(&mut out, entry);
        }
        renderer.section(&mut out, "命令", "COMMANDS", TokenId::StateSuccess);
        for entry in &command_entries {
            renderer.entry(&mut out, entry);
        }
        out.push('\n');
        let footer = [
            lang_pick(
                en,
                "取值、默认值和示例：ymp --help",
                "Values, defaults and examples: ymp --help",
            ),
            lang_pick(
                en,
                "配置：~/.config/ym/ymp/config.toml（旧 ~/.config/ymp/config 的 lang 自动迁移，旧文件保留）",
                "Config: ~/.config/ym/ymp/config.toml (lang from the legacy ~/.config/ymp/config is migrated automatically; the old file is kept)",
            ),
        ];
        for text in footer {
            for line in wrap_text(&text, env.width) {
                renderer.line(&mut out, 0, &line, TokenId::TextSecondary);
            }
        }
    }
    out
}

fn build_target() -> String {
    format!(
        "{}-{}",
        std::env::consts::ARCH,
        match std::env::consts::OS {
            "macos" => "apple-darwin",
            "linux" => "unknown-linux-gnu",
            other => other,
        }
    )
}

/// Render -v (long=false) or --version (long=true).
#[allow(dead_code)]
pub fn render_version(en: bool, long: bool) -> String {
    render_version_styled(en, long, &RenderEnv::plain())
}

/// Same renderer, with colour and width from a render environment
/// (design 7.8).
pub fn render_version_styled(en: bool, long: bool, env: &RenderEnv) -> String {
    if !long {
        return format!("{NAME} {VERSION}\n");
    }
    let tagline = if en { TAGLINE_EN } else { TAGLINE_CN };
    let no_entries: Vec<Entry> = Vec::new();
    let renderer = Renderer::new(*env, en, &no_entries);
    let mut out = String::new();
    let name = renderer.paint.paint(NAME, TokenId::AccentPrimary, true, false);
    let version = renderer.paint.paint(VERSION, TokenId::TextSecondary, false, false);
    let _ = writeln!(out, "{name} {version}");
    renderer.line(&mut out, 0, tagline, TokenId::TextSecondary);
    out.push('\n');
    renderer.kv_rows(&mut out, &version_rows(en, &build_target()));
    out
}

// ---------------------------------------------------------------------------
// Info outputs used by main
// ---------------------------------------------------------------------------

/// Hint line shared by every usage error (design 7.9).
fn usage_hint() -> &'static str {
    i18n::t(
        "用 ymp --help 查看全部参数",
        "run ymp --help for the full list",
    )
}

/// kitty_z decision for `--probe` (design 6.4 G5). Reads the config file
/// without migration side effects; a missing or invalid file uses defaults.
pub fn probe_kitty_z(caps: &Caps, paths: Option<&Paths>) -> KittyZDecision {
    graphics::resolve_kitty_z(&probe_graphics_config(paths), caps)
}

fn probe_graphics_config(paths: Option<&Paths>) -> GraphicsConfig {
    let Some(paths) = paths else {
        return GraphicsConfig::default();
    };
    let path = paths.config_file();
    let Ok(text) = std::fs::read_to_string(path) else {
        return GraphicsConfig::default();
    };
    config::parse_str(&text, &path.to_string_lossy())
        .map(|parsed| parsed.config.graphics)
        .unwrap_or_default()
}

pub fn print_probe(caps: &Caps, json: bool, paths: Option<&Paths>) {
    let decision = probe_kitty_z(caps, paths);
    if json {
        let mut value: serde_json::Value = serde_json::from_str(&caps.to_json_pretty())
            .unwrap_or_else(|_| serde_json::json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "audio_backend".to_string(),
                serde_json::json!("cpal/CoreAudio"),
            );
            obj.insert(
                "kitty_z".to_string(),
                serde_json::json!(decision.state.as_str()),
            );
            obj.insert("kitty_z_index".to_string(), serde_json::json!(decision.index));
            obj.insert(
                "kitty_z_reason".to_string(),
                serde_json::json!(decision.reason),
            );
            if let Some(paths) = paths {
                obj.insert(
                    "config_file".to_string(),
                    serde_json::json!(paths.config_file().to_string_lossy()),
                );
                obj.insert(
                    "session_run_dir".to_string(),
                    serde_json::json!(paths.run_dir().to_string_lossy()),
                );
                obj.insert(
                    "index_cache".to_string(),
                    serde_json::json!(paths.index_cache().to_string_lossy()),
                );
            }
        }
        let text = serde_json::to_string_pretty(&value)
            .unwrap_or_else(|_| "{}".to_string());
        println!("{text}");
    } else {
        crate::term::print_caps(caps);
        println!();
        println!(
            "  {} {}  {}",
            pad_display(i18n::t("负 z 分层", "kitty_z"), 18),
            decision.state.as_str(),
            decision.reason
        );
        println!(
            "{} cpal / CoreAudio",
            i18n::t("音频后端", "audio backend")
        );
        if let Some(paths) = paths {
            println!("{} {}", i18n::t("配置文件", "config"), paths.config_file().display());
            println!("{} {}", i18n::t("会话目录", "session dir"), paths.run_dir().display());
            println!("{} {}", i18n::t("索引缓存", "index cache"), paths.index_cache().display());
        }
    }
}

#[allow(dead_code)]
pub fn print_devices() {
    let devices = audio::list_output_devices();
    println!("{}", i18n::t("ymp 输出设备", "ymp output devices"));
    if devices.is_empty() {
        println!("  {}", i18n::t("未找到输出设备", "no output devices found"));
        return;
    }
    for device in devices {
        let mark = if device.is_default { "*" } else { " " };
        let uid = match device.uid.as_deref() {
            Some(uid) => format!("  [{uid}]"),
            None => String::new(),
        };
        println!(
            "  {mark} {}  {} Hz  {} ch{uid}",
            device.name, device.default_sample_rate, device.channels
        );
    }
}

pub fn print_terminal_guide(caps: &Caps) {
    let lang = i18n::lang();
    let content = guide::content(caps, lang);
    println!("{}", content.title);
    println!("  TERM          {}", content.term);
    println!("  TERM_PROGRAM  {}", content.term_program);
    println!(
        "  kitty={}  iterm={}  tmux={}  ssh={}",
        content.kitty, content.iterm, content.tmux, content.ssh
    );
    println!();
    println!("{}", content.explanation);
    println!();
    for terminal in content.terminals {
        println!("  {}  {}", terminal.name, terminal.brew);
        println!("     {}", terminal.url);
    }
    if let Some(note) = content.tmux_note {
        println!();
        println!("{note}");
        for hint in content.tmux_hints {
            println!("  {hint}");
        }
    }
    if let Some(note) = content.ssh_note {
        println!();
        println!("{note}");
    }
    println!();    for (key, desc) in content.actions {
        println!("  {key:<8} {desc}");
    }
}

// ---------------------------------------------------------------------------
// Control command execution
// ---------------------------------------------------------------------------

fn absolutize_cli_path(raw: &str) -> String {
    let path = Path::new(raw);
    if path.is_absolute() {
        raw.to_string()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path).to_string_lossy().into_owned(),
            Err(_) => raw.to_string(),
        }
    }
}

fn absolutize_cli_paths(paths: &[String]) -> Vec<String> {
    paths.iter().map(|p| absolutize_cli_path(p)).collect()
}

fn command_to_rpc(command: &Command) -> RpcCommand {
    match command {
        Command::Status { json } => RpcCommand::Status { json: *json },
        Command::Play { paths } => RpcCommand::Play {
            paths: absolutize_cli_paths(paths),
            autoplay: true,
        },
        Command::Pause => RpcCommand::Pause,
        Command::Toggle => RpcCommand::Toggle,
        Command::Next => RpcCommand::Next,
        Command::Prev => RpcCommand::Prev,
        Command::Seek { spec } => RpcCommand::Seek { target: *spec },
        Command::Volume { spec } => RpcCommand::Volume { value: *spec },
        Command::Sessions { json } => RpcCommand::Sessions { json: *json },
        Command::Quit { all } => RpcCommand::Quit { all: *all },
    }
}

fn no_session_line(session: &str, socket: &Path) -> String {
    i18n::p(
        format!(
            "ymp: 会话 {session:?} 未在运行（{}）；先运行 ymp 启动会话",
            socket.display()
        ),
        format!(
            "ymp: no running session {session:?} ({}); start ymp to create it",
            socket.display()
        ),
    )
}

fn print_json<T: serde::Serialize + ?Sized>(value: &T) {
    match serde_json::to_string(value) {
        Ok(text) => println!("{text}"),
        Err(e) => eprintln!("{NAME}: cannot encode JSON: {e}"),
    }
}

pub fn print_status(status: &StatusSnapshot, json: bool) {
    if json {
        print_json(status);
        return;
    }
    let label = |cn: &'static str, en: &'static str| i18n::t(cn, en);
    println!("{:<10} {}", label("session", "session"), status.session);
    println!("{:<10} {}", label("state", "state"), status.state.as_str());
    match &status.track {
        Some(track) => {
            let mut title = track.title.clone();
            if !track.artist.is_empty() {
                title = format!("{title} — {}", track.artist);
            }
            if !track.album.is_empty() {
                title = format!("{title} ({})", track.album);
            }
            println!("{:<10} {}", label("track", "track"), title);
            println!("{:<10} {}", label("path", "path"), track.path);
            println!(
                "{:<10} {} / {}",
                label("position", "position"),
                format_mm_ss(status.position_ms),
                format_mm_ss(track.duration_ms)
            );
        }
        None => {
            println!("{:<10} {}", label("track", "track"), label("（无）", "(none)"));
            println!(
                "{:<10} {}",
                label("position", "position"),
                format_mm_ss(status.position_ms)
            );
        }
    }
    println!(
        "{:<10} {}  {}= {}  {}={}  {}= {}",
        label("queue", "queue"),
        format!(
            "{}/{}",
            status.queue_pos.map(|p| p + 1).unwrap_or(0),
            status.queue_len
        ),
        label("order", "order"),
        status.order,
        label("repeat", "repeat"),
        status.repeat,
        label("shuffle", "shuffle"),
        status.shuffle
    );
    println!(
        "{:<10} {}  {}={}",
        label("volume", "volume"),
        status.volume,
        label("muted", "muted"),
        status.muted
    );
    println!(
        "{:<10} ui={}  pid={}",
        label("clients", "clients"),
        status.ui_clients,
        status.pid
    );
}

fn track_line(track: &TrackInfo) -> String {
    let mut title = track.title.clone();
    if !track.artist.is_empty() {
        title = format!("{title} — {}", track.artist);
    }
    if !track.album.is_empty() {
        title = format!("{title} ({})", track.album);
    }
    title
}

#[allow(dead_code)]
pub fn print_queue(queue: &QueueSnapshot, json: bool) {
    if json {
        print_json(queue);
        return;
    }
    println!(
        "{} {}  {}/{}  order={}  repeat={}",
        i18n::t("队列", "queue"),
        queue.session,
        queue.queue_pos.map(|p| p + 1).unwrap_or(0),
        queue.queue_len,
        queue.order,
        queue.repeat
    );
    if queue.items.is_empty() {
        println!("  {}", i18n::t("（空）", "(empty)"));
        return;
    }
    for item in &queue.items {
        let mark = if item.current { "*" } else { " " };
        println!(
            "  {mark} {:>3}  {}  {}  {}",
            item.index,
            format_mm_ss(item.track.duration_ms),
            track_line(&item.track),
            item.track.path
        );
    }
}

#[allow(dead_code)]
fn print_playlist_list(playlists: &[PlaylistInfo], json: bool) {
    if json {
        print_json(playlists);
        return;
    }
    if playlists.is_empty() {
        println!("{}", i18n::t("没有播放列表", "no playlists"));
        return;
    }
    for p in playlists {
        println!("  {} ({} tracks)", p.name, p.entries);
    }
}

#[allow(dead_code)]
fn playlist_entry_line(index: usize, entry: &PlaylistEntry) -> String {
    let mark = if entry.exists { " " } else { "!" };
    let title = entry.title.clone().unwrap_or_else(|| {
        Path::new(&entry.path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let duration = entry
        .duration_ms
        .map(format_mm_ss)
        .unwrap_or_else(|| "--:--".to_string());
    format!(
        "  {mark} {:>3}. {} [{}] {}",
        index, title, duration, entry.path
    )
}

#[allow(dead_code)]
fn print_playlist_show(detail: &PlaylistDetail, json: bool) {
    if json {
        print_json(detail);
        return;
    }
    println!(
        "{}  ({}, {} {})",
        detail.name,
        i18n::p(
            format!("{} 首", detail.entries.len()),
            format!("{} entries", detail.entries.len())
        ),
        detail.missing,
        i18n::t("缺失", "missing")
    );
    println!("  {}", detail.path);
    for (index, entry) in detail.entries.iter().enumerate() {
        println!("{}", playlist_entry_line(index, entry));    }
}

pub fn print_sessions(sessions: &[SessionInfo], json: bool) {
    if json {
        print_json(sessions);
        return;
    }
    if sessions.is_empty() {
        println!("{}", i18n::t("没有运行中的会话", "no running sessions"));
        return;
    }
    for s in sessions {
        println!(
            "  {}  pid={}  state={}  queue={}  ui={}  {}{}",
            s.name,
            s.pid,
            s.state.as_str(),
            s.queue_len,
            s.ui_clients,
            s.now.as_deref().unwrap_or("-"),
            if s.position_ms > 0 {
                format!(" @{}", format_mm_ss(s.position_ms))
            } else {
                String::new()
            }
        );
    }
}

fn print_result(result: RpcResult, json: bool) {
    match result {
        RpcResult::Status(status) => print_status(&status, json),
        RpcResult::Queue(queue) => print_queue(&queue, json),
        RpcResult::PlaylistList { playlists } => print_playlist_list(&playlists, json),
        RpcResult::PlaylistShow(detail) => print_playlist_show(&detail, json),
        RpcResult::Library(view) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&view).unwrap_or_else(|_| "{}".to_string())
                );
            } else {
                println!(
                    "{}: {} {}",
                    i18n::t("曲库", "library"),
                    view.tracks.len(),
                    i18n::t("首曲目", "track(s)")
                );
            }
        }
        RpcResult::Sessions { sessions } => print_sessions(&sessions, json),
        RpcResult::Ack { message } => {
            if let Some(message) = message {
                if !message.is_empty() {
                    println!("{message}");
                }
            }
        }
        // Online provider results are consumed by the TUI / RPC clients; the
        // CLI has no online subcommands, so JSON output is the only fallback.
        other => {
            if json {
                if let Ok(text) = serde_json::to_string_pretty(&other) {
                    println!("{text}");
                }
            }
        }
    }
}

fn quit_all_without_target(paths: &Paths, session: &str) -> i32 {
    let sessions = list_sessions(paths);
    if sessions.is_empty() {
        eprintln!(
            "{}",
            no_session_line(session, &paths.session_socket(session))
        );
        return exit_code::NO_SESSION;
    }
    let mut stopped = 0usize;
    for info in sessions {
        if let Ok(mut client) = SessionClient::connect_ctl(paths, &info.name) {
            if client
                .request_ack(RpcCommand::Quit { all: false })
                .is_ok()
            {
                stopped += 1;
            }
        }
    }
    if stopped == 0 {
        return exit_code::RUNTIME;
    }
    println!(
        "{}",
        i18n::p(
            format!("已停止 {stopped} 个会话"),
            format!("stopped {stopped} session(s)")
        )
    );
    exit_code::SUCCESS
}

/// Run a control subcommand against a running session. Never spawns a daemon;
/// returns the process exit code (0/1/2/3).
pub fn run_command(cli: &Cli, paths: &Paths) -> i32 {
    let Some(command) = &cli.command else {
        return exit_code::USAGE;
    };
    if let Command::Sessions { json } = command {
        let sessions = list_sessions(paths);
        print_sessions(&sessions, *json || cli.json);
        return exit_code::SUCCESS;
    }
    let mut client = match SessionClient::connect_ctl(paths, &cli.session) {
        Ok(client) => client,
        Err(ClientError::NoSession { socket, .. }) => {
            if matches!(command, Command::Quit { all: true }) {
                return quit_all_without_target(paths, &cli.session);
            }
            eprintln!("{}", no_session_line(&cli.session, &socket));
            return exit_code::NO_SESSION;
        }
        Err(error) => {
            eprintln!("{NAME}: {error}");
            return error.exit_code();
        }
    };
    let rpc = command_to_rpc(command);
    let json = cli.json
        || matches!(
            command,
            Command::Status { json: true } | Command::Sessions { json: true }
        );
    match client.request(rpc) {
        Ok(result) => {
            print_result(result, json);
            exit_code::SUCCESS
        }
        Err(error) => {
            eprintln!("{NAME}: {error}");
            error.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mode::Repeat;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn parse(list: &[&str]) -> Cli {
        parse_args(&args(list)).unwrap_or_else(|e| panic!("parse {list:?}: {}", e.message))
    }

    fn parse_err(list: &[&str]) -> ParseError {
        parse_args(&args(list)).err().expect("expected parse error")
    }

    #[test]
    fn parses_control_subcommands_and_global_flags() {
        let cli = parse(&["--session", "work.1", "status", "--json"]);
        assert_eq!(cli.session, "work.1");
        assert!(cli.json);
        assert_eq!(cli.command, Some(Command::Status { json: true }));

        let cli = parse(&["play", "a.flac", "b.flac"]);
        assert_eq!(
            cli.command,
            Some(Command::Play {
                paths: vec!["a.flac".into(), "b.flac".into()]
            })
        );

        assert_eq!(parse(&["pause"]).command, Some(Command::Pause));
        assert_eq!(parse(&["toggle"]).command, Some(Command::Toggle));
        assert_eq!(parse(&["next"]).command, Some(Command::Next));
        assert_eq!(parse(&["prev"]).command, Some(Command::Prev));
        assert_eq!(
            parse(&["seek", "+5"]).command,
            Some(Command::Seek {
                spec: SeekSpec::relative(5000)
            })
        );
        assert_eq!(
            parse(&["seek", "01:02"]).command,
            Some(Command::Seek {
                spec: SeekSpec::absolute(62_000)
            })
        );
        assert_eq!(
            parse(&["volume", "55"]).command,
            Some(Command::Volume {
                spec: VolumeSpec::set(55)
            })
        );
        assert_eq!(
            parse(&["volume", "-5"]).command,
            Some(Command::Volume {
                spec: VolumeSpec::adjust(-5)
            })
        );
        assert_eq!(
            parse(&["sessions", "--json"]).command,
            Some(Command::Sessions { json: true })
        );
        assert_eq!(
            parse(&["quit", "--all"]).command,
            Some(Command::Quit { all: true })
        );
        assert_eq!(
            parse(&["--quit"]).command,
            Some(Command::Quit { all: false })
        );
    }

    #[test]
    fn removed_commands_and_options_get_a_short_hint() {
        for name in ["queue", "playlist", "mute", "mode", "repeat", "stop"] {
            let err = parse_err(&[name, "x"]);
            assert!(err.message.contains("已精简移除"), "{name}: {}", err.message);
            assert!(err.message.contains("ymp --help"), "{name}: {}", err.message);
        }
        for option in [
            "--config-dir",
            "--replace-queue",
            "--no-recursive",
            "--device",
            "--cell-aspect",
            "--list-devices",
        ] {
            let err = parse_err(&[option, "x"]);
            assert!(err.message.contains("已精简移除"), "{option}: {}", err.message);
        }
        // A path literally named like a removed command still works via ./.
        let cli = parse(&["./queue"]);
        assert_eq!(cli.paths, vec![PathBuf::from("./queue")]);
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_ui_options_and_legacy_args() {
        let cli = parse(&[
            "--session=dev",
            "--config",
            "/tmp/c.toml",
            "-m",
            "shuffle",
            "--volume",
            "65",
            "--play",
            "-g",
            "blocks",
            "--no-guide",
            "--no-restore",
            "music",
            "more",
        ]);
        assert_eq!(cli.session, "dev");
        assert_eq!(cli.config.as_deref(), Some(Path::new("/tmp/c.toml")));
        assert_eq!(cli.mode_preset, Some(Preset::Shuffle));
        assert_eq!(cli.volume, Some(65));
        assert!(cli.play);
        assert_eq!(cli.graphics, Some(GraphicsArg::Blocks));
        assert!(cli.no_guide);
        assert!(cli.no_restore);
        assert_eq!(cli.paths, vec![PathBuf::from("music"), PathBuf::from("more")]);
        assert_eq!(cli.args.path, PathBuf::from("music"));
        assert_eq!(cli.args.mode, ModeArg::Shuffle);
        assert_eq!(cli.args.volume, 65);
        assert!(cli.args.play);
        assert_eq!(cli.args.graphics, GraphicsArg::Blocks);

        let cli = parse(&["--", "-play"]);
        assert_eq!(cli.paths, vec![PathBuf::from("-play")]);
        assert!(cli.command.is_none());
        assert_eq!(cli.args.path, PathBuf::from("-play"));

        let cli = parse(&["-m=one", "-gblocks"]);
        assert_eq!(cli.args.mode, ModeArg::One);
        assert_eq!(cli.args.graphics, GraphicsArg::Blocks);
    }

    #[test]
    fn rejects_bad_arguments_with_usage_errors() {
        assert!(parse_err(&["--session", "bad/name"]).message.contains("会话名"));
        assert!(parse_err(&["--volume", "101"]).message.contains("音量"));
        assert!(parse_err(&["--volume", "-1"]).message.contains("音量"));
        assert!(parse_err(&["--mode", "nope"]).message.contains("模式"));
        assert!(parse_err(&["-g", "sixel"]).message.contains("后端"));
        assert!(parse_err(&["seek"]).message.contains("seek"));
        assert!(parse_err(&["seek", "abc"]).message.contains("seek"));
        assert!(parse_err(&["volume"]).message.contains("volume"));
        assert!(parse_err(&["status", "extra"]).message.contains("status"));
        assert!(parse_err(&["--unknown"]).message.contains("未知参数"));
        assert!(parse_err(&["-x"]).message.contains("未知参数"));
        assert!(parse_err(&["--quit", "status"]).message.contains("--quit"));
    }

    #[test]
    fn parse_supports_lang_flag_for_pure_parser() {
        let cli = parse(&["--lang", "en", "status"]);
        assert_eq!(cli.lang, Some(Lang::En));
        let cli = parse(&["--language=cn", "play"]);
        assert_eq!(cli.lang, Some(Lang::Cn));
        assert!(parse_err(&["--lang", "fr"]).message.contains("语言"));
    }

    #[test]
    fn daemon_internal_keeps_positionals_as_roots() {
        let cli = parse(&["--daemon-internal", "--session", "s", "--no-restore", "status", "play"]);
        assert!(cli.daemon_internal);
        assert!(cli.no_restore);
        assert!(cli.command.is_none());
        assert_eq!(cli.paths, vec![PathBuf::from("status"), PathBuf::from("play")]);
    }

    #[test]
    fn help_and_version_are_bilingual_and_complete() {
        let cn_short = render_help(false, false);
        let cn_long = render_help(false, true);
        let en_short = render_help(true, false);
        let en_long = render_help(true, true);
        assert!(cn_short.contains("▌用法 USAGE"), "{cn_short}");
        assert!(cn_short.contains("配置：~/.config/ym/ymp/config.toml"), "{cn_short}");
        assert!(en_short.contains("▌USAGE"), "{en_short}");
        assert!(en_short.contains("Config: ~/.config/ym/ymp/config.toml"), "{en_short}");
        assert!(cn_long.contains("--session <NAME>"));
        assert!(cn_long.contains("~/.config/ym/ymp/config.toml"));
        assert!(cn_long.contains("旧 ~/.config/ymp/config"));
        assert!(cn_long.contains("sessions [--json]"));
        assert!(cn_long.contains("status [--json]"));
        for needed in [
            "--session",
            "--mode",
            "--volume",
            "--play",
            "--graphics",
            "--no-guide",
            "--terminal-guide",
            "--probe",
            "--lang",
            "status [--json]",
            "play [PATH...]",
            "pause | toggle",
            "next | prev",
            "seek <+5 | -5 | mm:ss>",
            "volume <0-100 | +5 | -5>",
            "sessions [--json]",
            "quit [--all]",
        ] {
            assert!(cn_long.contains(needed), "slim help must list {needed}: {cn_long}");
            assert!(en_long.contains(needed), "English slim help must list {needed}: {en_long}");
        }
        for removed in [
            "queue list",
            "playlist save",
            "--config-dir",
            "--config <FILE>",
            "--list-devices",
            "--device",
            "--cell-aspect",
            "--replace-queue",
            "--no-recursive",
            "--quit",
        ] {
            assert!(!cn_long.contains(removed), "slim help must not list {removed}: {cn_long}");
            assert!(!en_long.contains(removed), "slim help must not list {removed}: {en_long}");
            assert!(!cn_short.contains(removed), "short help must not list {removed}: {cn_short}");
            assert!(!en_short.contains(removed), "short help must not list {removed}: {en_short}");
        }        // --volume help matches the effective default: config playback.volume
        // (70), not a hard-coded 80.
        assert!(
            cn_long.contains("初始音量（默认取配置 70）"),
            "{cn_long}"
        );
        assert!(
            en_long.contains("starting volume (default: config playback.volume = 70)"),
            "{en_long}"
        );
        assert!(!cn_long.contains("默认 80") && !en_long.contains("default 80"));
        assert!(cn_long.contains("▌退出码 EXIT CODES"));
        assert!(en_long.contains("▌EXIT CODES"));
        assert!(en_long.contains("no running session"));
        assert!(en_long.len() > en_short.len());
        assert!(cn_long.len() > cn_short.len());
        assert!(!cn_long.contains("~/.config/ymp/config（$XDG_CONFIG_HOME 优先）"));

        assert_eq!(render_version(false, false), format!("ymp {VERSION}\n"));
        assert_eq!(render_version(true, false), format!("ymp {VERSION}\n"));
        let v = render_version(false, true);
        assert!(v.contains("构建目标"));
        assert!(v.contains("Symphonia"));
        assert!(v.contains("ALAC"));
        assert!(v.contains("CoreAudio"));
        assert!(v.contains("Kitty"));
        assert!(v.contains("MITNC-1.0"));
        assert!(v.contains("~/.config/ym/ymp/config.toml"));
        assert!(v.contains("旧 ~/.config/ymp/config"));
        assert!(!v.contains("Issues") && !v.contains("Pull Requests"));
        assert!(!v.contains("不提供") && !v.contains("no issue"));
        let ve = render_version(true, true);
        assert!(ve.contains("build"));
        assert!(ve.contains("licence"));
        assert!(ve.contains("MITNC-1.0"));
        assert!(ve.contains("macOS AudioToolbox"));
        assert!(ve.contains("~/.config/ym/ymp/config.toml"));
        assert!(!ve.contains("AI-generated") && !ve.contains("no issue/PR"));
    }

    #[test]
    fn render_env_resolves_colour_and_width() {
        assert!(resolve_color(true, Some("xterm-256color"), false, true));
        assert!(!resolve_color(true, Some("xterm-256color"), true, false));
        assert!(!resolve_color(false, Some("xterm-256color"), false, false));
        assert!(!resolve_color(true, Some("dumb"), false, false));
        assert!(!resolve_color(true, None, false, false));
        // CLICOLOR_FORCE overrides a non-TTY stdout and TERM=dumb, but
        // never NO_COLOR (design 7.1.3).
        assert!(resolve_color(false, Some("dumb"), false, true));
        assert!(!resolve_color(false, Some("dumb"), true, true));
        assert!(!resolve_color(true, Some("xterm-256color"), true, true));

        assert_eq!(resolve_width(None, Some(120), true), 100);
        assert_eq!(resolve_width(Some(60), Some(120), true), 58);
        assert_eq!(resolve_width(None, None, false), 78);
        assert_eq!(resolve_width(None, Some(40), true), 56);
        assert_eq!(resolve_width(Some(200), None, false), 100);
    }

    #[test]
    fn wrap_respects_display_width_and_kinsoku() {
        let text = "会话名只允许 [A-Za-z0-9._-]{1,64}；每个会话有独立的队列、状态与后台进程。";
        let lines = wrap_text(text, 20);
        assert!(lines.len() > 1, "{lines:?}");
        for line in &lines {
            assert!(i18n::width(line) <= 22, "{line:?}");
            if let Some(first) = line.chars().next() {
                assert!(
                    !NO_LINE_START.contains(first),
                    "line starts with {first:?}: {line:?}"
                );
            }
        }
        assert_eq!(
            lines.concat().replace(' ', ""),
            text.replace(' ', ""),
            "{lines:?}"
        );

        let hard = wrap_text("aaaaaaaaaaaaaaaaaaaaaaaa", 10);
        assert_eq!(hard.len(), 3);
        assert!(hard.iter().all(|line| line.chars().count() <= 10));

        assert_eq!(wrap_text("a\nb", 10), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn wrap_never_exceeds_the_requested_width() {
        let cjk = "0-100 的整数；会话中调整会写入会话快照，不回写配置。";
        for width in [8usize, 12, 20, 37, 56, 78] {            for line in wrap_text(cjk, width) {
                assert!(i18n::width(&line) <= width, "width={width} line={line:?}");
            }
        }
        let flags = "status [--json] | play [PATH...] | pause | toggle | next | prev | seek | volume | sessions | quit";
        for width in [20usize, 37, 56, 78, 100] {
            let lines = wrap_text(flags, width);
            assert!(!lines.is_empty(), "width={width}");
            for line in &lines {
                assert!(i18n::width(line) <= width, "width={width} line={line:?}");
            }
        }
        // Blank paragraphs survive; a break never leaves a stray empty line.
        assert_eq!(
            wrap_text("a\n\nb", 10),
            vec!["a".to_string(), String::new(), "b".to_string()]
        );
    }
    #[test]
    fn styled_help_colours_and_plain_help_keeps_structure() {
        let coloured = RenderEnv {
            color: true,
            width: 92,
            depth: ColorDepth::Truecolor,
            light: false,
        };
        let styled = render_help_styled(false, true, &coloured);
        let plain = render_help_styled(false, true, &RenderEnv::plain());
        assert!(styled.contains("\x1b["));
        assert!(!plain.contains("\x1b["));
        assert_eq!(styled.lines().count(), plain.lines().count());
        assert_eq!(styled.matches('▌').count(), plain.matches('▌').count());
        assert!(plain.contains("▌会话 SESSION"));
        assert!(styled.contains("\x1b[4m"), "paths must be underlined");

        let narrow = render_help_styled(
            false,
            false,
            &RenderEnv {
                color: false,
                width: 60,
                depth: ColorDepth::None,
                light: false,
            },
        );
        assert!(narrow.contains("  --session <NAME>\n"), "{narrow}");
    }

    #[test]
    fn subcommand_help_pages_and_request_detection() {
        let env = RenderEnv::plain();
        let status = render_subcommand_help("status", true, &env).expect("status help");
        assert!(status.contains("▌USAGE"));
        assert!(status.contains("status [--json]"));
        assert!(render_subcommand_help("queue", false, &env).is_none());
        assert!(render_subcommand_help("nope", false, &env).is_none());

        assert_eq!(
            subcommand_help_request(&args(&["play", "--help"])),
            Some("play".to_string())
        );
        assert_eq!(
            subcommand_help_request(&args(&["--session", "s", "volume", "-h"])),
            Some("volume".to_string())
        );
        assert!(subcommand_help_request(&args(&["--help"])).is_none());
        assert!(subcommand_help_request(&args(&["status", "--json"])).is_none());
    }

    #[test]
    fn probe_kitty_z_reads_config_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let caps = Caps {
            kitty: true,
            ..Caps::from_env_lookup(|_| None)
        };
        let decision = probe_kitty_z(&caps, Some(&paths));
        assert_eq!(decision.state, crate::graphics::KittyZState::Off);
        assert!(!paths.config_file().exists(), "probe must not write config");

        std::fs::create_dir_all(paths.config_root()).unwrap();
        std::fs::write(
            paths.config_file(),
            "[graphics]\nkitty_z = \"on\"\nkitty_z_index = -1200000000\n",
        )
        .unwrap();
        let decision = probe_kitty_z(&caps, Some(&paths));
        assert_eq!(decision.state, crate::graphics::KittyZState::On);
        assert_eq!(decision.z(), Some(-1_200_000_000));
    }

    #[test]
    fn error_block_is_greppable_and_plain() {
        let env = RenderEnv::plain();
        let text = render_error(
            "未知参数 / unknown option: --foobar",
            Some("run ymp --help for the full list"),
            2,
            true,
            &env,
        );
        assert_eq!(
            text.lines().next().unwrap(),
            "ymp: error: 未知参数 / unknown option: --foobar"
        );
        assert!(text.contains("      hint: run ymp --help for the full list"));
        assert!(text.contains("      exit code 2"));
        assert!(!text.contains("\x1b["));

        let cn = render_error(
            "未知的参数 --foobar",
            Some("用 ymp --help 查看全部参数"),
            2,
            false,
            &env,
        );
        assert_eq!(cn.lines().next().unwrap(), "ymp: 错误：未知的参数 --foobar");
        assert!(cn.contains("      提示：用 ymp --help 查看全部参数"));
        assert!(cn.contains("      退出码 2"));
    }

    #[test]
    fn probe_and_status_output_helpers_are_parsable() {
        let status = StatusSnapshot {
            session: "default".into(),
            state: crate::daemon::protocol::PlaybackState::Playing,
            track: Some(TrackInfo {
                path: "/Music/a.flac".into(),
                title: "A".into(),
                artist: "X".into(),
                album: "Y".into(),
                duration_ms: 222_000,
            }),
            position_ms: 12_345,
            volume: 80,
            muted: false,
            order: crate::core::PlaybackOrder::Seq,
            repeat: Repeat::Off,
            queue_len: 37,
            queue_pos: Some(2),
            shuffle: false,
            ui_clients: 1,
            pid: 12_345,
            buffering: false,
        };
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(
            json,
            r#"{"session":"default","state":"playing","track":{"path":"/Music/a.flac","title":"A","artist":"X","album":"Y","duration_ms":222000},"position_ms":12345,"volume":80,"muted":false,"order":"seq","repeat":"off","queue_len":37,"queue_pos":2,"shuffle":false,"ui_clients":1,"pid":12345,"buffering":false}"#
        );
        assert_eq!(
            crate::daemon::protocol::PlaybackState::Playing.as_str(),
            "playing"
        );
    }

    #[test]
    fn run_command_without_session_exits_3() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let cli = parse(&["status"]);
        assert_eq!(run_command(&cli, &paths), exit_code::NO_SESSION);
        let cli = parse(&["--session", "missing", "quit"]);
        assert_eq!(run_command(&cli, &paths), exit_code::NO_SESSION);
        let cli = parse(&["--quit"]);
        assert_eq!(run_command(&cli, &paths), exit_code::NO_SESSION);
    }

    #[test]
    fn lang_write_preserves_comments_and_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        std::fs::create_dir_all(paths.config_root()).unwrap();
        let original = "# my comment\nlang = \"cn\" # trailing\n\n[playback]\nvolume = 65 # keep\n";
        std::fs::write(paths.config_file(), original).unwrap();
        let written = config::write_lang_to_paths(&paths, Lang::En).unwrap();
        assert_eq!(written, paths.config_file());
        let text = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("# my comment"));
        assert!(text.contains("lang = \"en\" # trailing"));
        assert!(text.contains("volume = 65 # keep"));
    }

    #[test]
    fn legacy_config_migrates_through_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(dir.path());
        let legacy = paths.legacy_config_file().unwrap().to_path_buf();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "# old\nlang = en\n").unwrap();
        let loaded = config::load_from_paths(&paths).unwrap();
        assert_eq!(loaded.config.lang, Lang::En);
        assert_eq!(loaded.migrated_from.as_deref(), Some(legacy.as_path()));
        assert!(paths.config_file().exists());
        assert!(legacy.exists(), "legacy file must be kept");
        let text = std::fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("lang = \"en\""));
        assert_eq!(config::read_lang_from_paths(&paths), Some(Lang::En));
    }
}
