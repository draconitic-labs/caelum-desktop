//! `caelum-session`: the program the login screen runs for a Caelum session.
//!
//! ```text
//! caelum-session                 the real session (run by the login screen)
//! caelum-session --dry-run       print what it would do, do nothing
//! caelum-session --nested        rehearse the whole start and shutdown on a
//!                                private bus with stand-in systemd and logind
//!   --compositor "CMD ARGS"      compositor command (default caelum-comp)
//!   --locker "CMD ARGS"          lock screen command (default caelum-lock)
//!   --config FILE                read this config instead of ~/.config/caelum
//!   --shell-wait MS              how long calls to Plasma's session names
//!                                wait for the shell (default 30000)
//! ```

mod autostart;
mod bus;
mod child;
mod env;
mod fake;
mod log;
mod names;
mod session;
mod units;

use caelum_config::Config;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

enum Mode {
    Real,
    DryRun,
    Nested,
    /// Tests: use this bus for everything, with no stand-ins of our own.
    Bus(String),
}

struct Args {
    mode: Mode,
    compositor: Option<String>,
    locker: Option<String>,
    config: Option<PathBuf>,
    shell_wait: std::time::Duration,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        mode: Mode::Real,
        compositor: None,
        locker: None,
        config: None,
        shell_wait: session::SHELL_WAIT,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--dry-run" => a.mode = Mode::DryRun,
            "--nested" => a.mode = Mode::Nested,
            "--bus" => a.mode = Mode::Bus(val("--bus")?),
            "--compositor" => a.compositor = Some(val("--compositor")?),
            "--locker" => a.locker = Some(val("--locker")?),
            "--config" => a.config = Some(PathBuf::from(val("--config")?)),
            "--shell-wait" => {
                let ms = val("--shell-wait")?;
                let ms = ms
                    .parse()
                    .map_err(|_| format!("--shell-wait needs milliseconds, not {ms:?}"))?;
                a.shell_wait = std::time::Duration::from_millis(ms);
            }
            "-h" | "--help" => {
                println!(
                    "usage: caelum-session [--dry-run | --nested] [--compositor CMD] [--locker CMD] [--config FILE] [--shell-wait MS]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

/// The config. Only the real session may create `caelum.toml` (importing
/// Plasma's settings on the first login); the rehearsals read it or import
/// in memory.
fn load_config(path: Option<&Path>, may_write: bool) -> Config {
    let res = match path {
        Some(p) => Config::load_from(p).map(|c| (c, Vec::new())),
        None if may_write => Config::load_or_import(),
        None => {
            let p = caelum_config::paths::config_file();
            if p.exists() {
                Config::load_from(&p).map(|c| (c, Vec::new()))
            } else {
                let i = caelum_config::plasma::import_or_starter(&caelum_config::plasma::Sources::from_env());
                Ok((i.config, i.notes))
            }
        }
    };
    match res {
        Ok((c, notes)) => {
            for n in notes {
                log!("config: {n}");
            }
            c
        }
        Err(e) => {
            log!("config: {e}; using defaults");
            Config::default()
        }
    }
}

fn command(cmd: Option<&str>, default: &str, env: &env::Env) -> Vec<String> {
    let line = cmd.unwrap_or(default);
    let mut argv = autostart::exec_argv(line, "", None, Path::new(""))
        .unwrap_or_else(|| vec![default.to_owned()]);
    // Resolve against the session's PATH (which has ~/.local/bin).
    if let Some(p) = autostart::find_exec(
        &argv[0],
        env.get("PATH")
            .map(String::as_str)
            .unwrap_or("/usr/bin:/bin"),
    ) {
        argv[0] = p.to_string_lossy().into_owned();
    } else if !argv[0].contains('/')
        && let Some(sibling) = std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.join(&argv[0])))
        && sibling.is_file()
    {
        // Installed beside this binary but not on PATH.
        argv[0] = sibling.to_string_lossy().into_owned();
    }
    argv
}

/// Plasma's environment scripts (`plasma-workspace/env/*.sh`) over the
/// inherited environment, as `startplasma` sources them before its own
/// variables: only with KDE among the desktop names, and only in the real
/// session. The dry run and the nested rehearsal list them: a script may
/// act on the user's session (Fedora's `xinput.sh` starts a user unit).
fn plasma_env(
    base: Vec<(String, String)>,
    session: &caelum_config::Session,
    real: bool,
) -> Vec<(String, String)> {
    if !session.desktop_names.iter().any(|n| n == "KDE") {
        return base;
    }
    let get = |k: &str| base.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let scripts =
        env::plasma_env_scripts(&caelum_config::paths::config_home(), get("XDG_CONFIG_DIRS"));
    if scripts.is_empty() {
        return base;
    }
    if !real {
        for s in &scripts {
            log!(
                "plasma env script (sourced only in a real session): {}",
                s.display()
            );
        }
        return base;
    }
    let start = std::time::Instant::now();
    match env::source_scripts(&base, &scripts, env::SCRIPT_TIMEOUT) {
        Ok(vars) => {
            log!(
                "sourced {} plasma env scripts in {:?}",
                scripts.len(),
                start.elapsed()
            );
            env::overlay(base, vars)
        }
        Err(e) => {
            log!("plasma env scripts: {e}; going on without them");
            base
        }
    }
}

fn main() {
    log::start();
    // Before any thread exists, so every thread inherits the mask.
    let signals = match session::block_signals() {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("caelum-session: cannot set up signals: {e}");
            std::process::exit(1);
        }
    };
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("caelum-session: {e}");
            std::process::exit(2);
        }
    };
    let real = matches!(args.mode, Mode::Real);
    let state_dir = if real {
        caelum_config::paths::state_dir()
    } else {
        caelum_config::paths::cache_home()
            .join(format!("caelum-test/nested-{}", std::process::id()))
    };
    if real {
        match log::open_rotated(&state_dir, "session.log") {
            Ok(f) => {
                let _ = log::redirect_to(&f);
            }
            Err(e) => eprintln!(
                "caelum-session: cannot open the log in {}: {e}",
                state_dir.display()
            ),
        }
    }
    log!("caelum-session {} starting", env!("CARGO_PKG_VERSION"));

    let cfg = load_config(args.config.as_deref(), real);
    let env = env::build(
        plasma_env(env::inherited(), &cfg.session, real),
        &cfg.session,
        &cfg.theme,
        &env::Facts::probe(),
    );
    let opts = session::Opts {
        // On the hardware (the DRM backend) in a real session; in a window
        // of the desktop in nested mode.
        compositor: command(
            args.compositor.as_deref(),
            if !matches!(args.mode, Mode::Nested) {
                "caelum-comp --backend udev"
            } else {
                "caelum-comp --backend winit"
            },
            &env,
        ),
        locker: command(args.locker.as_deref(), "caelum-lock", &env),
        state_dir: state_dir.clone(),
        bus: None,
        nested: !real,
        log_files: real,
        shell_wait: args.shell_wait,
    };

    let code = match args.mode {
        Mode::DryRun => {
            session::dry_run(&cfg, &env, &opts);
            0
        }
        Mode::Real => run(opts, &cfg, env, signals),
        Mode::Bus(addr) => run(
            session::Opts {
                bus: Some(addr),
                ..opts
            },
            &cfg,
            env,
            signals,
        ),
        Mode::Nested => nested(opts, &cfg, env, signals, &state_dir),
    };
    log!("caelum-session exits with {code}");
    std::process::exit(code);
}

fn run(opts: session::Opts, cfg: &Config, env: env::Env, signals: std::os::fd::OwnedFd) -> i32 {
    let ex = async_executor::LocalExecutor::new();
    async_io::block_on(ex.run(session::run(&ex, &opts, cfg, env, signals)))
}

/// A private bus with stand-ins for systemd and logind; afterwards checks
/// that the stand-in manager's environment is back to where it started.
fn nested(
    opts: session::Opts,
    cfg: &Config,
    mut env: env::Env,
    signals: std::os::fd::OwnedFd,
    dir: &Path,
) -> i32 {
    let bus = match fake::PrivateBus::start(dir) {
        Ok(b) => b,
        Err(e) => {
            log!("cannot start a private dbus-daemon: {e}");
            return 1;
        }
    };
    log!("private bus {}", bus.address);
    // The nested compositor, locker and anything they start talk to the
    // private bus, never the desktop's.
    env.insert("DBUS_SESSION_BUS_ADDRESS".into(), bus.address.clone());
    // ... and keep their config, state and data in this run's directory,
    // never the user's: the compositor writes its activities' desktops at
    // every start (`wm/restore.rs`) and, as the session's compositor, a
    // snapshot of Plasma's settings and System Settings' changes to its
    // config. They read a copy of the config this rehearsal uses.
    let config = dir.join("config/caelum/caelum.toml");
    if let Err(e) = cfg.save_to(&config) {
        log!("cannot write the nested config: {e}");
        return 1;
    }
    for (k, sub) in SCRATCH_XDG {
        let p = dir.join(sub);
        if let Err(e) = std::fs::create_dir_all(&p) {
            log!("cannot create {}: {e}", p.display());
            return 1;
        }
        env.insert(k.into(), p.to_string_lossy().into_owned());
    }
    let initial: BTreeMap<String, String> = [
        "HOME",
        "LANG",
        "LOGNAME",
        "PATH",
        "SHELL",
        "USER",
        "XDG_RUNTIME_DIR",
    ]
    .iter()
    .filter_map(|k| Some(((*k).to_owned(), std::env::var(k).ok()?)))
    .collect();
    let journal: fake::Journal = Arc::new(Mutex::new(Vec::new()));
    let ex = async_executor::LocalExecutor::new();
    let opts = session::Opts {
        bus: Some(bus.address.clone()),
        ..opts
    };
    let code = async_io::block_on(ex.run(async {
        let fakes = match fake::serve(&bus.address, initial.clone(), journal.clone()).await {
            Ok(c) => c,
            Err(e) => {
                log!("cannot serve the stand-ins: {e}");
                return 1;
            }
        };
        let code = session::run(&ex, &opts, cfg, env, signals).await;
        let after: Option<Vec<String>> = async {
            let p = zbus::Proxy::new(
                &fakes,
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
            )
            .await
            .ok()?;
            p.get_property("Environment").await.ok()
        }
        .await;
        let want: Vec<String> = initial.iter().map(|(k, v)| format!("{k}={v}")).collect();
        match after {
            Some(a) if a == want => log!(
                "nested: the stand-in manager's environment is back to its {} starting variables",
                want.len()
            ),
            Some(a) => log!(
                "nested: environment NOT restored: {} variables, expected {}",
                a.len(),
                want.len()
            ),
            None => log!("nested: could not read the stand-in manager's environment"),
        }
        code
    }));
    drop(bus);
    for (_, sub) in SCRATCH_XDG {
        let _ = std::fs::remove_dir_all(dir.join(sub));
    }
    let _ = std::fs::remove_dir(dir);
    code
}

/// The nested session's own config, state and data directories, under its
/// run directory (`tests/nested.rs` clears the same names after a kill).
const SCRATCH_XDG: [(&str, &str); 3] = [
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_DATA_HOME", "data"),
];
