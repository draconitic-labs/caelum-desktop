//! KDE's server-decoration palette
//! (`org_kde_kwin_server_decoration_palette_manager` v1), with KWin's
//! semantics: a toplevel names a colour scheme for its title bar. KDE's
//! platform theme sends the path of the app's own scheme (Dolphin's or
//! Konsole's "Colour scheme" menu, `KDE_COLOR_SCHEME_PATH`); the title bar
//! then takes its colours from that file instead of the global theme.
//!
//! The colours are read as KWin's `DecorationPalette` reads them
//! (`caelum_config::decoration_palette`). An empty name or `kdeglobals`
//! means the global theme, which Caelum draws from `config.theme` (imported
//! from `kdeglobals` by the same rules). Not ported: reloading when the
//! scheme file changes later.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use caelum_config::kconfig::KConfig;
use smithay::desktop::Window;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use smithay::wayland::compositor::with_states;
use smithay::wayland::seat::WaylandFocus;
use wayland_protocols_plasma::server_decoration_palette::server::org_kde_kwin_server_decoration_palette::{
    self, OrgKdeKwinServerDecorationPalette,
};
use wayland_protocols_plasma::server_decoration_palette::server::org_kde_kwin_server_decoration_palette_manager::{
    self, OrgKdeKwinServerDecorationPaletteManager,
};

use crate::state::State;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, OrgKdeKwinServerDecorationPaletteManager, _>(1, ());
}

pub use caelum_config::decoration_palette::{DecoColors, Palette};

/// Where a palette name points: an absolute path as given, else a file in
/// the config directory (`KSharedConfig::openConfig` with a relative name);
/// `None` for the global scheme.
fn scheme_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name == "kdeglobals" {
        return None;
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Some(path.to_owned());
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join(path))
}

/// A surface's palette and the object that set it.
#[derive(Debug, Default)]
struct SurfacePalette(Mutex<Option<(ObjectId, Arc<Palette>)>>);

fn set(surface: &WlSurface, value: Option<(ObjectId, Arc<Palette>)>) {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(SurfacePalette::default);
        let slot = states.data_map.get::<SurfacePalette>().expect("inserted");
        *slot.0.lock().unwrap() = value;
    });
}

/// Clears `surface`'s palette if `object` set it (a newer palette object
/// for the same surface replaces an older one, as in KWin).
fn clear(surface: &WlSurface, object: &ObjectId) {
    with_states(surface, |states| {
        if let Some(slot) = states.data_map.get::<SurfacePalette>() {
            let mut slot = slot.0.lock().unwrap();
            if slot.as_ref().is_some_and(|(id, _)| id == object) {
                *slot = None;
            }
        }
    });
}

/// The decoration colours `w` asked for, for its state; `None`: the
/// global theme's.
pub fn colors(w: &Window, active: bool) -> Option<DecoColors> {
    let surface = w.wl_surface()?;
    with_states(&surface, |states| {
        let slot = states.data_map.get::<SurfacePalette>()?;
        let p = slot.0.lock().unwrap().as_ref()?.1.clone();
        Some(if active { p.active } else { p.inactive })
    })
}

impl GlobalDispatch<OrgKdeKwinServerDecorationPaletteManager, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<OrgKdeKwinServerDecorationPaletteManager>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<OrgKdeKwinServerDecorationPaletteManager, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &OrgKdeKwinServerDecorationPaletteManager,
        request: org_kde_kwin_server_decoration_palette_manager::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        if let org_kde_kwin_server_decoration_palette_manager::Request::Create { id, surface } =
            request
        {
            data_init.init(id, surface.downgrade());
        }
    }
}

impl Dispatch<OrgKdeKwinServerDecorationPalette, Weak<WlSurface>> for State {
    fn request(
        state: &mut State,
        _: &Client,
        object: &OrgKdeKwinServerDecorationPalette,
        request: org_kde_kwin_server_decoration_palette::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        let Ok(surface) = surface.upgrade() else {
            return;
        };
        match request {
            org_kde_kwin_server_decoration_palette::Request::SetPalette { palette } => {
                let loaded = scheme_path(&palette)
                    .map(|p| Arc::new(Palette::from_scheme(&KConfig::open(&p))));
                match loaded {
                    Some(p) => set(&surface, Some((object.id(), p))),
                    None => clear(&surface, &object.id()),
                }
                state.queue_redraw_all();
            }
            org_kde_kwin_server_decoration_palette::Request::Release => {
                clear(&surface, &object.id());
                state.queue_redraw_all();
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        object: &OrgKdeKwinServerDecorationPalette,
        surface: &Weak<WlSurface>,
    ) {
        if let Ok(surface) = surface.upgrade() {
            clear(&surface, &object.id());
            state.queue_redraw_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(scheme_path(""), None);
        assert_eq!(scheme_path("kdeglobals"), None);
        assert_eq!(
            scheme_path("/usr/share/color-schemes/BreezeDark.colors"),
            Some(PathBuf::from("/usr/share/color-schemes/BreezeDark.colors"))
        );
    }
}
