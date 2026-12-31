//! The wallpaper: one background layer surface per output on a Wayland
//! connection of its own, showing a colour, an image or Deskloop's frames
//! in place.

pub mod client;
pub mod deskloop;
pub mod dmabuf;
pub mod engine;
pub mod image;
pub mod mailbox;
pub mod schedule;

use crate::desktop::Desktop;
use crate::widget::Msg;
use caelum_config::Wallpaper;
use client::{Control, Note};
use std::rc::Rc;

/// The shell's end of the wallpaper: what it tells the wallpaper and what
/// the wallpaper told it.
#[derive(Default)]
pub struct Wall {
    control: Option<Rc<Control>>,
    /// Deskloop's message for the desktop, shown by the icons layer.
    pub banner: Option<String>,
    /// `kind = "shader"`: the engine drawing above the fallback.
    engine: Option<engine::Engine>,
    proxy: Option<wisp::Proxy<Msg>>,
}

impl Wall {
    /// Puts the wallpaper on every output of the compositor in
    /// `WAYLAND_DISPLAY`, as a source on the current thread's wisp loop.
    pub fn start(&mut self, config: &Wallpaper, desktop: &Desktop, proxy: wisp::Proxy<Msg>) {
        let control = Rc::new(Control::default());
        sync(&control, desktop);
        self.proxy = Some(proxy.clone());
        match client::Source::connect(config, control.clone(), move |n| {
            proxy.send(Msg::Wallpaper(n))
        }) {
            Ok(source) => {
                wisp::ext::add_loop_source(source);
                self.control = Some(control);
            }
            Err(e) => eprintln!("caelum-shell: no wallpaper: {e}"),
        }
    }

    /// Starts, reconfigures or stops the shader engine for `config`
    /// (after `start`).
    pub fn engine(&mut self, config: &caelum_config::Config, desktop: &Desktop) {
        let spec = engine::Spec::from(&config.desktop.wallpaper);
        if spec.is_some()
            && self.engine.is_none()
            && let Some(p) = self.proxy.clone()
        {
            let e = engine::Engine::new(config, move |n| p.send(Msg::Wallpaper(n)));
            e.sync(desktop);
            self.engine = Some(e);
        }
        if let Some(e) = &self.engine {
            e.set(spec);
        }
    }

    /// After the compositor's state changed.
    pub fn sync(&self, desktop: &Desktop) {
        if let Some(c) = &self.control {
            sync(c, desktop);
        }
        if let Some(e) = &self.engine {
            e.sync(desktop);
        }
    }

    /// Shows `config` instead of the current wallpaper.
    pub fn set(&self, config: &Wallpaper) {
        if let Some(c) = &self.control {
            *c.config.borrow_mut() = Some(config.clone());
        }
    }

    pub fn note(&mut self, note: Note) {
        match note {
            Note::Banner(b) => self.banner = b,
        }
    }

    /// The pointer over the desktop of `output`, `x` and `y` in 0..1.
    pub fn pointer(&self, output: &str, x: f64, y: f64, click: bool) {
        if let Some(c) = &self.control {
            *c.pointer.borrow_mut() = Some((output.to_owned(), x, y, click));
        }
        if let Some(e) = &self.engine {
            e.pointer(output, x, y, click);
        }
    }

    /// What the icons layer calls with the pointer over the desktop of
    /// `output` (`None` while the wallpaper is not running).
    pub fn pointer_sink(&self, output: &str) -> Option<crate::desktop_icons::view::PointerSink> {
        let c = self.control.clone()?;
        let e = self.engine.clone();
        let output = output.to_owned();
        Some(Rc::new(move |x, y, click| {
            *c.pointer.borrow_mut() = Some((output.clone(), x, y, click));
            if let Some(e) = &e {
                e.pointer(&output, x, y, click);
            }
        }))
    }

    pub fn running(&self) -> bool {
        self.control.is_some()
    }
}

fn sync(c: &Control, desktop: &Desktop) {
    c.connected.set(desktop.connected);
    // It plays while some of it is on screen, whichever window has the
    // focus. A covered or turned-off screen holds it.
    let shown = desktop.background.is_empty() || desktop.background.iter().any(|(_, v)| *v);
    c.on_screen.set(shown);
    c.locked.set(desktop.locked);
    let hidden: Vec<String> = desktop
        .background
        .iter()
        .filter(|(_, v)| !v)
        .map(|(o, _)| o.clone())
        .collect();
    if *c.hidden.borrow() != hidden {
        *c.hidden.borrow_mut() = hidden;
    }
}
