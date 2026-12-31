//! Surface roles: wl_compositor and wl_shm (`compositor`), xdg-shell
//! toplevels and popups (`xdg`), xdg-decoration and the Breeze title bar
//! (`decoration`), and wlr-layer-shell (`layer`).

pub mod compositor;
pub mod decoration;
pub mod layer;
pub mod xdg;

use std::sync::atomic::{AtomicU64, Ordering};

use smithay::desktop::{PopupKind, Window, find_popup_root_surface, layer_map_for_output};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Rectangle};
use smithay::wayland::compositor::get_parent;

use crate::state::State;

/// Caelum's data on every toplevel, in the window's user data.
pub struct WindowData {
    /// Stable for the window's lifetime and never reused (the IPC id).
    pub id: u64,
}

static NEXT_WINDOW_ID: AtomicU64 = AtomicU64::new(1);

impl WindowData {
    pub fn attach(window: &Window) {
        window.user_data().insert_if_missing(|| WindowData {
            id: NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed),
        });
    }

    pub fn get(window: &Window) -> &WindowData {
        // Every window gets its data when it is created (`xdg::new_toplevel`).
        window
            .user_data()
            .get::<WindowData>()
            .expect("window without WindowData")
    }
}

/// The window's IPC id.
pub fn window_id(window: &Window) -> u64 {
    WindowData::get(window).id
}

/// The root of a surface tree (the surface itself if it has no parent).
pub fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

/// What a root surface is.
pub enum SurfaceKind {
    Window(Window),
    Layer(Output),
    Other,
}

impl State {
    /// The managed window (shown or hidden by the WM) whose toplevel is `surface`.
    pub fn window_for_surface(&self, surface: &WlSurface) -> Option<Window> {
        self.wm_window_for_toplevel(surface)
    }

    pub fn window_by_id(&self, id: u64) -> Option<Window> {
        self.wm_window_by_id(id)
    }

    /// Classifies a root surface (following popups to their root).
    pub fn surface_kind(&self, root: &WlSurface) -> SurfaceKind {
        if let Some(w) = self.window_for_surface(root) {
            return SurfaceKind::Window(w);
        }
        for o in &self.outputs {
            if layer_map_for_output(&o.output)
                .layer_for_surface(root, smithay::desktop::WindowSurfaceType::TOPLEVEL)
                .is_some()
            {
                return SurfaceKind::Layer(o.output.clone());
            }
        }
        if let Some(popup) = self.popups.find_popup(root)
            && let Ok(parent_root) = find_popup_root_surface(&popup)
            && &parent_root != root
        {
            return self.surface_kind(&parent_root);
        }
        SurfaceKind::Other
    }

    /// The outputs a surface tree is shown on (for redraw queueing).
    pub fn outputs_for_surface(&self, surface: &WlSurface) -> Vec<Output> {
        let root = root_surface(surface);
        match self.surface_kind(&root) {
            SurfaceKind::Window(w) => self.space.outputs_for_element(&w),
            SurfaceKind::Layer(o) => vec![o],
            SurfaceKind::Other => {
                if let Some(o) = self.lock_surface_output(&root) {
                    vec![o]
                } else if self.cursor.is_cursor_surface(&root)
                    || self.dnd_icon.as_ref() == Some(&root)
                {
                    self.output_at(self.pointer.current_location())
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// The window's frame (title bar included) in global coordinates.
    pub fn window_frame(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        let mut geo = self.space.element_geometry(window)?;
        let th = decoration::titlebar_height(&self.config, window);
        geo.loc.y -= th;
        geo.size.h += th;
        Some(geo)
    }

    /// The popup that `surface` is, if it is one.
    pub fn popup_for_surface(&self, surface: &WlSurface) -> Option<PopupKind> {
        self.popups.find_popup(surface)
    }
}
