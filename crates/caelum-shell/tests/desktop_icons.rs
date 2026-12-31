//! The desktop icons layer under `wisp::Headless`: a scratch folder, the
//! grid, selection by click, band and keys, a drag that saves cells, the
//! context menu, inline rename, and no work for a redraw that changes
//! nothing.

use caelum_config::{Config, Panel, WidgetConfig};
use caelum_shell::desktop_icons::IconsMsg;
use caelum_shell::desktop_icons::grid::Grid;
use caelum_shell::{Msg, Shell};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wisp::event::{Key, KeyEvent, MouseButton, PointerKind};
use wisp::{Headless, Layer, Point, SurfaceRole, WindowId};

fn scratch(name: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    let d = home
        .join(".cache/caelum-desktop-tests")
        .join(format!("{}-{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn wait(h: &mut Headless<Shell>, what: &str, ok: impl Fn(&Shell) -> bool) {
    let start = Instant::now();
    while !ok(h.app()) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
        h.settle();
    }
}

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        text: None,
        mods: Default::default(),
        repeat: false,
    }
}

fn shell(dir: &std::path::Path) -> (Headless<Shell>, WindowId) {
    let mut config = Config::default();
    config.panels.clear();
    config.desktop.icons.directory = dir.to_owned();
    config.desktop.icons.positions = BTreeMap::from([("a.txt".to_owned(), [3, 2])]);
    let mut h = Headless::without_window(Shell::new(config, None).with_desktop_icons(), 1.0);
    wait(&mut h, "the scan", |s| s.icons().entries().len() == 3);
    let w = h
        .app()
        .icons()
        .window()
        .expect("the layer opens with the outputs");
    (h, w)
}

fn centre(g: &Grid, cell: (u32, u32)) -> Point {
    let [x, y, w, h] = g.icon_rect(cell);
    Point::new(x + w / 2.0, y + h / 2.0)
}

/// Plasma's `ActivateWhenTypingOnDesktop`.
#[test]
fn typing_on_the_desktop_opens_the_search() {
    let mut config = Config {
        panels: vec![Panel {
            widgets: vec![WidgetConfig::new("launcher")],
            ..Panel::default()
        }],
        ..Config::default()
    };
    config.desktop.icons.directory = scratch("typing");
    let mut h = Headless::without_window(Shell::new(config, None).with_desktop_icons(), 1.0);
    wait(&mut h, "the layer", |s| s.icons().window().is_some());
    let w = h.app().icons().window().unwrap();
    h.type_text(w, "k");
    wait(&mut h, "the search", |s| s.open_popup().is_some());
}

#[test]
fn the_desktop_folder_as_plasma_shows_it() {
    let dir = scratch("icons-layer");
    std::fs::write(dir.join("a.txt"), "hello").unwrap();
    std::fs::write(dir.join(".hidden"), "").unwrap();
    std::fs::create_dir(dir.join("Folder")).unwrap();
    std::fs::write(
        dir.join("app.desktop"),
        "[Desktop Entry]\nType=Application\nName=App\nIcon=utilities-terminal\nExec=true\n",
    )
    .unwrap();
    std::fs::set_permissions(
        dir.join("app.desktop"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let (mut h, w) = shell(&dir);
    // Screenshots stay after the run, for a look.
    let shots = dir.parent().unwrap().join("shots-icons");
    std::fs::create_dir_all(&shots).unwrap();

    let o = h.window_options(w).unwrap();
    match &o.role {
        SurfaceRole::Layer(l) => assert_eq!(l.layer, Layer::Bottom),
        r => panic!("{r:?}"),
    }
    let names: Vec<&str> = h
        .app()
        .icons()
        .entries()
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["Folder", "a.txt", "app.desktop"]);
    let g = Grid::new(48, 1920, 1080);
    // Let the theme's icons load, then look at the result.
    std::thread::sleep(Duration::from_millis(300));
    h.settle();
    h.save_png(w, shots.join("icons.png")).unwrap();

    // a.txt is in its saved cell; the others fill the first free cells.
    let [fx, fy, _, _] = g.frame_rect((3, 2), 20.0);
    let corner = |h: &Headless<Shell>| h.pixel(w, fx as i32 + 3, fy as i32 + 2).unwrap();
    assert_eq!(corner(&h).a, 0, "no frame before hover or selection");
    h.click(w, centre(&g, (3, 2)));
    assert_eq!(
        h.app().icons().selected().iter().collect::<Vec<_>>(),
        ["a.txt"]
    );
    assert!(corner(&h).a > 0, "the selection frame");
    h.save_png(w, shots.join("selected.png")).unwrap();

    // Ctrl-less click on empty space clears; a band selects what it covers.
    h.click(w, Point::new(g.cell_w * 10.5, g.cell_h * 6.5));
    assert!(h.app().icons().selected().is_empty());
    let from = Point::new(g.cell_w * 2.5, g.cell_h * 1.5);
    h.pointer(w, PointerKind::Move, from);
    h.pointer(w, PointerKind::Down(MouseButton::Left), from);
    for k in 1..=10 {
        let t = k as f32 / 10.0;
        let p = Point::new(
            from.x + (g.cell_w * 0.5 - from.x) * t,
            from.y + (g.cell_h * 0.5 - from.y) * t,
        );
        h.pointer(w, PointerKind::Move, p);
    }
    h.save_png(w, shots.join("band.png")).unwrap();
    h.pointer(
        w,
        PointerKind::Up(MouseButton::Left),
        Point::new(g.cell_w * 0.5, g.cell_h * 0.5),
    );
    let mut sel: Vec<_> = h.app().icons().selected().iter().cloned().collect();
    sel.sort();
    assert_eq!(sel, ["Folder", "app.desktop"]);

    // Keys: Home, then Right, as Plasma's folder view.
    h.key(w, key(Key::Home));
    assert_eq!(
        h.app().icons().selected().iter().collect::<Vec<_>>(),
        ["Folder"]
    );
    h.key(w, key(Key::Right));
    assert_eq!(
        h.app().icons().selected().iter().collect::<Vec<_>>(),
        ["app.desktop"]
    );

    // Drag a.txt two cells right: every cell is saved, a.txt's moved.
    let start = centre(&g, (3, 2));
    h.pointer(w, PointerKind::Move, start);
    h.pointer(w, PointerKind::Down(MouseButton::Left), start);
    for k in 1..=8 {
        h.pointer(
            w,
            PointerKind::Move,
            Point::new(start.x + g.cell_w * 2.0 * k as f32 / 8.0, start.y),
        );
    }
    h.pointer(
        w,
        PointerKind::Up(MouseButton::Left),
        Point::new(start.x + g.cell_w * 2.0, start.y),
    );
    let p = h.app().icons().positions();
    assert_eq!(p.get("a.txt"), Some(&[5, 2]));
    assert_eq!(p.get("Folder"), Some(&[0, 0]));
    assert_eq!(p.get("app.desktop"), Some(&[1, 0]));

    // The context menu on an item, closed with Escape.
    h.pointer(w, PointerKind::Down(MouseButton::Right), centre(&g, (0, 0)));
    let menu = h.app().icons().menu_window().expect("a menu");
    match &h.window_options(menu).unwrap().role {
        SurfaceRole::Layer(l) => assert_eq!(l.layer, Layer::Overlay),
        r => panic!("{r:?}"),
    }
    h.save_png(menu, shots.join("menu.png")).unwrap();
    h.key(menu, key(Key::Escape));
    assert!(h.app().icons().menu_window().is_none());

    // F2 renames inline: Escape cancels, Enter (a commit) renames the file.
    h.key(w, key(Key::F(2)));
    assert_eq!(
        h.app().icons().renaming(),
        Some(&("Folder".to_owned(), "Folder".to_owned()))
    );
    h.save_png(w, shots.join("rename.png")).unwrap();
    h.key(w, key(Key::Escape));
    assert!(h.app().icons().renaming().is_none());
    h.key(w, key(Key::F(2)));
    h.send(Msg::Icons(IconsMsg::RenameText("Projects".into())));
    h.send(Msg::Icons(IconsMsg::RenameCommit));
    wait(&mut h, "the rename", |_| dir.join("Projects").is_dir());
    wait(&mut h, "the cell to follow the name", |s| {
        s.icons().positions().get("Projects") == Some(&[0, 0])
    });
    h.send(Msg::Icons(IconsMsg::Changed));
    wait(&mut h, "the rescan", |s| {
        s.icons().entries().iter().any(|e| e.name == "Projects")
    });

    // A new name typed replaces the old one, but not its extension.
    h.click(w, centre(&g, (5, 2)));
    h.key(w, key(Key::F(2)));
    h.settle();
    h.type_text(w, "my notes");
    assert_eq!(
        h.app().icons().renaming(),
        Some(&("a.txt".to_owned(), "my notes.txt".to_owned()))
    );
    h.key(w, key(Key::Escape));
    h.click(w, Point::new(g.cell_w * 10.5, g.cell_h * 6.5));

    // A redraw that changes nothing makes no image and paints nothing.
    h.settle();
    let _ = h.app().icons().take_images_made();
    let before = h.pixmap(w).unwrap().to_png();
    let t = Instant::now();
    let n = 200;
    for _ in 0..n {
        h.send(Msg::Redraw);
    }
    let per = t.elapsed() / n;
    assert_eq!(h.app().icons().take_images_made(), 0);
    assert_eq!(h.pixmap(w).unwrap().to_png(), before);
    println!("rebuild of the icons layer with nothing changed: {per:?} per message (debug build)");
    std::fs::remove_dir_all(&dir).unwrap();
}
