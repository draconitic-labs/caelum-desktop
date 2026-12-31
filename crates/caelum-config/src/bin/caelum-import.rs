//! `caelum-import`: reads the current KDE Plasma setup and prints the
//! equivalent Caelum config. With `--write`, saves it as
//! `~/.config/caelum/caelum.toml` (keeping any existing file as `.bak`).

use caelum_config::{paths, plasma};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("usage: caelum-import [--write]\n\nPrints a Caelum config built from KDE Plasma's settings.\n--write saves it to {}", paths::config_file().display());
        return ExitCode::SUCCESS;
    }
    let imported = plasma::import_or_starter(&plasma::Sources::from_env());
    for note in &imported.notes {
        eprintln!("note: {note}");
    }
    if args.iter().any(|a| a == "--write") {
        let path = paths::config_file();
        if path.exists() {
            let bak = path.with_extension("toml.bak");
            if let Err(e) = std::fs::copy(&path, &bak) {
                eprintln!("caelum-import: could not back up {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
            eprintln!("kept the previous config as {}", bak.display());
        }
        match imported.config.save_to(&path) {
            Ok(()) => eprintln!("wrote {}", path.display()),
            Err(e) => {
                eprintln!("caelum-import: {e}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }
    match imported.config.to_toml() {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("caelum-import: {e}");
            ExitCode::FAILURE
        }
    }
}
