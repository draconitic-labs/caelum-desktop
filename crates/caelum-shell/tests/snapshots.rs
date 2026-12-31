//! Renders the panel and each widget's popup headless to PNG files, for
//! looking at. Ignored by default:
//!
//! ```text
//! CAELUM_SNAPSHOT_CONFIG=~/.cache/caelum-shell-test/caelum.toml \
//! CAELUM_SNAPSHOT_DIR=~/.cache/caelum-shell-test/snap \
//!     cargo test -p caelum-shell --test snapshots -- --ignored
//! ```

use caelum_config::Config;
use caelum_shell::Shell;
use std::path::PathBuf;
use wisp::{Headless, Point};

#[test]
#[ignore]
fn panel_and_popups() {
    let config = std::env::var_os("CAELUM_SNAPSHOT_CONFIG")
        .map(|p| Config::load_from(&PathBuf::from(p)).unwrap())
        .unwrap_or_default();
    let dir = std::env::var_os("CAELUM_SNAPSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("snapshots"));
    std::fs::create_dir_all(&dir).unwrap();
    caelum_shell::theme::export_fonts(&config.theme);
    let kinds: Vec<String> = config
        .panels
        .iter()
        .flat_map(|p| p.widgets.iter().map(|w| w.kind.clone()))
        .collect();
    let mut h = Headless::without_window(Shell::new(config, None), 1.0);
    let panel = h.app().panel_windows()[0].expect("a panel");
    h.save_png(panel, dir.join("panel.png")).unwrap();
    for (slot, kind) in kinds.iter().enumerate() {
        let r = h.app().slot_rect(slot).unwrap();
        h.click(panel, Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0));
        if let Some((s, popup, _)) = h.app().open_popup() {
            assert_eq!(s, slot);
            h.save_png(popup, dir.join(format!("popup-{slot:02}-{kind}.png")))
                .unwrap();
            h.send(caelum_shell::Msg::ClosePopup);
        }
    }
    println!("snapshots in {}", dir.display());
}
