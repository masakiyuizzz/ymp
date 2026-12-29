#[allow(dead_code)]
mod app;
mod audio;
mod backend;
mod cli;
mod config;
mod core;
mod daemon;
mod graphics;
mod guide;
mod i18n;
#[allow(dead_code)]
mod model;
#[allow(dead_code)]
mod online;
#[allow(dead_code)]
mod scan;
#[allow(dead_code)]
mod spectrum;
mod selftest;
mod term;
mod theme;
mod tui;
#[allow(dead_code)]
mod ui;

use std::path::PathBuf;

use cli::Cli;

fn main() {
    let cli = cli::parse();
    let code = run(cli);
    if code != 0 {
        std::process::exit(code);
    }
}

fn run(cli: Cli) -> i32 {
    // Hidden daemon entry is always first: no legacy UI, no terminal access.
    if cli.daemon_internal {
        return run_daemon_internal(&cli);
    }

    if cli.args.selftest {
        if let Err(e) = selftest::run(&cli.args) {
            eprintln!("ymp selftest: {e}");
            return 1;
        }
        return 0;
    }

    if cli.print_default_config {
        print!("{}", config::default_config_toml());
        return 0;
    }

    let paths_opt = cli.resolve_paths();

    if cli.probe {
        let caps = term::probe();
        cli::print_probe(&caps, cli.json, paths_opt.as_ref());
        return 0;
    }

    if cli.terminal_guide {
        let caps = term::probe();
        cli::print_terminal_guide(&caps);
        return 0;
    }

    let Some(paths) = paths_opt else {
        eprintln!("ymp: cannot determine config directory: HOME is not set");
        return daemon::exit_code::USAGE;
    };

    // Config is validated first (exit 2 with file:line: key) and warnings are
    // printed once, for control commands and for the interactive UI alike.
    let loaded = match config::load_from_paths(&paths) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("ymp: {error}");
            return daemon::exit_code::USAGE;
        }
    };
    loaded.print_warnings();

    if cli.command.is_some() {
        return cli::run_command(&cli, &paths);
    }

    // Offscreen frame of the new TUI (no terminal, no daemon, no escapes).
    if cli.args.render {
        let w = std::env::var("YMP_RENDER_W")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        let h = std::env::var("YMP_RENDER_H")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(34);
        let lang = cli.lang.unwrap_or(loaded.config.lang);
        return tui::render_offscreen(&paths, loaded.config, lang, w, h);
    }

    // Interactive entry: the Midnight Broadcast TUI on a daemon session.
    tui::app::run(tui::launch(&cli, &paths, loaded.config))
}

fn run_daemon_internal(cli: &Cli) -> i32 {
    let Some(paths) = cli.resolve_paths() else {
        eprintln!("ymp daemon: cannot determine config directory: HOME is not set");
        return daemon::exit_code::USAGE;
    };
    let loaded = match config::load_from_paths(&paths) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("ymp daemon: {error}");
            return daemon::exit_code::USAGE;
        }
    };
    loaded.print_warnings();
    let mut cfg = loaded.config;
    if let Some(preset) = cli.mode_preset {
        cfg.playback.default_mode = preset;
    }
    if let Some(volume) = cli.volume {
        cfg.playback.volume = volume.min(100);
    }
    let restore = !cli.no_restore;
    let roots: Vec<PathBuf> = cli
        .paths
        .iter()
        .map(|p| daemon::absolutize(p))
        .collect();
    let backend = backend::RealSessionBackend::from_config(
        cfg.clone(),
        paths.clone(),
        cli.session.clone(),
        roots.clone(),
    );
    let startup = if cli.play {
        Some(daemon::StartupPlay {
            autoplay: true,
            paths: roots.clone(),
        })
    } else {
        None
    };
    daemon::run_daemon_session_with_backend(
        &paths,
        &cli.session,
        cfg,
        restore,
        roots,
        backend,
        startup,
    )
}
