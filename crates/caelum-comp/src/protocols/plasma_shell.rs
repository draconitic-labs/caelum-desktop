//! `org_kde_plasma_shell` v8 (KWin's `PlasmaShellInterface` and
//! `XdgToplevelWindow::installPlasmaShellSurface`): Plasma's own windows
//! (KRunner, OSDs, applet popups through `libPlasmaQuick`) say what they
//! are and where they go.
//!
//! As in KWin, for an xdg toplevel:
//! - the role picks the stacking layer (desktop; above for panels and
//!   applet popups; popup for tooltips; OSD; notification; critical
//!   notification), puts every role but normal on all desktops, and keeps
//!   it out of the window switcher (`wantsTabFocus`);
//! - OSDs and tooltips never take focus, notifications and panels only
//!   with `set_panel_takes_focus`, which also activates the window;
//! - `set_position` is double-buffered and moves the frame's top-left
//!   corner there, `open_under_cursor` places it at the pointer kept
//!   inside the work area; either replaces the placement policy;
//! - `set_skip_switcher` keeps it out of the switcher and the overview,
//!   `set_skip_taskbar` out of the shell's window list and pager; both
//!   reach the shell in the IPC window info (KWin's `skipSwitcher` and
//!   `skipTaskbar`, what Plasma's task models read).
//!
//! `set_output` is a no-op in KWin too. Not done here: panel behaviours
//! and auto-hide (Caelum's panels are its own shell's layer surfaces; the
//! auto-hide requests are only checked).

use std::sync::Mutex;

use caelum_config::StackLayer;
use smithay::desktop::Window;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use smithay::utils::{Logical, Point};
use smithay::wayland::compositor::{add_post_commit_hook, with_states};
use smithay::wayland::seat::WaylandFocus;
use wayland_protocols_plasma::plasma_shell::server::org_kde_plasma_shell::{
    self, OrgKdePlasmaShell,
};
use wayland_protocols_plasma::plasma_shell::server::org_kde_plasma_surface::{
    self, OrgKdePlasmaSurface,
};

use crate::state::State;
use crate::wm::WmData;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, OrgKdePlasmaShell, _>(8, ());
}

/// The roles (`org_kde_plasma_surface.role`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Role {
    #[default]
    Normal,
    Desktop,
    Panel,
    Osd,
    Notification,
    Tooltip,
    CriticalNotification,
    AppletPopup,
}

/// `panel_behavior` values that allow the auto-hide requests.
const AUTO_HIDE: u32 = 2;
const WINDOWS_CAN_COVER: u32 = 3;

/// A surface's plasma-shell state.
#[derive(Debug, Default)]
struct Shell {
    /// A live `org_kde_plasma_surface` exists for it.
    exists: bool,
    role: Role,
    behavior: u32,
    skip_taskbar: bool,
    skip_switcher: bool,
    takes_focus: bool,
    under_cursor: bool,
    pending: Option<Point<i32, Logical>>,
    position: Option<Point<i32, Logical>>,
}

fn with_shell<T>(surface: &WlSurface, f: impl FnOnce(&mut Shell) -> T) -> T {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(|| Mutex::new(Shell::default()));
        let mut s = states
            .data_map
            .get::<Mutex<Shell>>()
            .unwrap()
            .lock()
            .unwrap();
        f(&mut s)
    })
}

/// Reads `w`'s state; `None` for windows without one.
fn read<T>(w: &Window, f: impl FnOnce(&Shell) -> T) -> Option<T> {
    let surface = w.wl_surface()?;
    with_states(&surface, |states| {
        let s = states.data_map.get::<Mutex<Shell>>()?;
        Some(f(&s.lock().unwrap()))
    })
}

/// The stacking layer `w`'s role asks for (KWin's `belongsToLayer`), if
/// any.
pub fn layer(w: &Window) -> Option<StackLayer> {
    match read(w, |s| s.role)? {
        Role::Normal => None,
        Role::Desktop => Some(StackLayer::Desktop),
        Role::Panel | Role::AppletPopup => Some(StackLayer::Above),
        Role::Tooltip => Some(StackLayer::Popup),
        Role::Osd => Some(StackLayer::Osd),
        Role::Notification => Some(StackLayer::Notification),
        Role::CriticalNotification => Some(StackLayer::CriticalNotification),
    }
}

/// Whether `w` stays out of the window switcher: a role other than
/// normal, or `set_skip_switcher`.
pub fn skips_switcher(w: &Window) -> bool {
    read(w, |s| s.skip_switcher || s.role != Role::Normal).unwrap_or(false)
}

/// The client's `set_skip_taskbar` and `set_skip_switcher`, as told to
/// the shell.
pub fn skip_flags(w: &Window) -> (bool, bool) {
    read(w, |s| (s.skip_taskbar, s.skip_switcher)).unwrap_or_default()
}

/// Whether `w` is on every desktop because of its role.
pub fn on_all_desktops(w: &Window) -> bool {
    read(w, |s| s.role != Role::Normal).unwrap_or(false)
}

/// KWin's `acceptsFocus` for plasma surfaces.
pub fn takes_focus(w: &Window) -> bool {
    read(w, |s| match s.role {
        Role::Osd | Role::Tooltip => false,
        Role::Notification | Role::CriticalNotification | Role::Panel => s.takes_focus,
        _ => true,
    })
    .unwrap_or(true)
}

/// Where a new window's frame goes instead of the placement policy: its
/// committed position, or under the pointer.
pub enum Placement {
    At(Point<i32, Logical>),
    UnderCursor,
}

pub fn placement(w: &Window) -> Option<Placement> {
    read(w, |s| {
        s.position
            .map(Placement::At)
            .or(s.under_cursor.then_some(Placement::UnderCursor))
    })
    .flatten()
}

impl State {
    /// The role changed on a mapped window (KWin's `updateRole`).
    fn plasma_role_changed(&mut self, surface: &WlSurface) {
        let Some(w) = self.wm_window_for_toplevel(surface) else {
            return;
        };
        if on_all_desktops(&w) && WmData::get(&w).desktop.get().is_some() {
            self.wm_window_to_desktop(&w, None);
        }
        self.wm_update_layer(&w);
        self.wm_restack();
    }

    /// A skip flag changed: the shell's lists and an open overview follow.
    fn plasma_skip_changed(&mut self, surface: &WlSurface) {
        if let Some(w) = self.wm_window_for_toplevel(surface) {
            self.wm_skips_changed(&w);
        }
    }

    /// A committed position on a mapped window moves its frame there.
    fn plasma_position_committed(&mut self, surface: &WlSurface, at: Point<i32, Logical>) {
        let Some(w) = self.wm_window_for_toplevel(surface) else {
            return;
        };
        let th = crate::shell::decoration::titlebar_height(&self.config, &w);
        self.wm_place_at(&w, (at.x, at.y + th).into());
    }
}

impl GlobalDispatch<OrgKdePlasmaShell, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<OrgKdePlasmaShell>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<OrgKdePlasmaShell, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        resource: &OrgKdePlasmaShell,
        request: org_kde_plasma_shell::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let org_kde_plasma_shell::Request::GetSurface { id, surface } = request else {
            return;
        };
        let first = with_states(&surface, |states| {
            states.data_map.get::<Mutex<Shell>>().is_none()
        });
        let existed = with_shell(&surface, |s| {
            let e = s.exists;
            if !e {
                *s = Shell {
                    exists: true,
                    ..Shell::default()
                };
            }
            e
        });
        if existed {
            resource.post_error(0u32, "org_kde_plasma_shell_surface already exists");
            return;
        }
        if first {
            add_post_commit_hook::<State, _>(&surface, |state, _, surface| {
                let moved = with_shell(surface, |s| match s.pending.take() {
                    Some(p) if s.position != Some(p) => {
                        s.position = Some(p);
                        Some(p)
                    }
                    _ => None,
                });
                if let Some(p) = moved {
                    state.plasma_position_committed(surface, p);
                }
            });
        }
        data_init.init(id, surface.downgrade());
    }
}

impl Dispatch<OrgKdePlasmaSurface, Weak<WlSurface>> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &OrgKdePlasmaSurface,
        request: org_kde_plasma_surface::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use org_kde_plasma_surface::Request;
        let Ok(surface) = surface.upgrade() else {
            return;
        };
        match request {
            Request::SetPosition { x, y } => {
                with_shell(&surface, |s| s.pending = Some((x, y).into()));
            }
            Request::OpenUnderCursor => {
                let has_buffer = with_states(&surface, |states| {
                    states
                        .cached_state
                        .get::<smithay::wayland::compositor::SurfaceAttributes>()
                        .current()
                        .buffer
                        .is_some()
                });
                if has_buffer {
                    resource.post_error(u32::MAX, "open_under_cursor: surface has a buffer");
                }
                with_shell(&surface, |s| s.under_cursor = true);
            }
            Request::SetRole { role } => {
                let r = match role {
                    1 => Role::Desktop,
                    2 => Role::Panel,
                    3 => Role::Osd,
                    4 => Role::Notification,
                    5 => Role::Tooltip,
                    6 => Role::CriticalNotification,
                    7 => Role::AppletPopup,
                    _ => Role::Normal,
                };
                let changed = with_shell(&surface, |s| std::mem::replace(&mut s.role, r) != r);
                if changed {
                    state.plasma_role_changed(&surface);
                }
            }
            Request::SetPanelBehavior { flag } => {
                with_shell(&surface, |s| s.behavior = flag);
            }
            Request::SetSkipSwitcher { skip } => {
                let changed = with_shell(&surface, |s| {
                    std::mem::replace(&mut s.skip_switcher, skip != 0) != (skip != 0)
                });
                if changed {
                    state.plasma_skip_changed(&surface);
                }
            }
            Request::SetSkipTaskbar { skip } => {
                let changed = with_shell(&surface, |s| {
                    std::mem::replace(&mut s.skip_taskbar, skip != 0) != (skip != 0)
                });
                if changed {
                    state.plasma_skip_changed(&surface);
                }
            }
            Request::SetPanelTakesFocus { takes_focus } => {
                let now = with_shell(&surface, |s| {
                    let was = s.takes_focus;
                    s.takes_focus = takes_focus != 0;
                    !was && s.takes_focus
                });
                if now && let Some(w) = state.wm_window_for_toplevel(&surface) {
                    state.wm_activate(&w);
                }
            }
            Request::PanelAutoHideHide | Request::PanelAutoHideShow => {
                let hide = matches!(request, Request::PanelAutoHideHide);
                let ok = with_shell(&surface, |s| {
                    s.role == Role::Panel
                        && (s.behavior == AUTO_HIDE || (hide && s.behavior == WINDOWS_CAN_COVER))
                });
                if !ok {
                    resource.post_error(
                        org_kde_plasma_surface::Error::PanelNotAutoHide,
                        "Not an auto hide panel",
                    );
                }
            }
            Request::SetOutput { .. } | Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        _: &OrgKdePlasmaSurface,
        surface: &Weak<WlSurface>,
    ) {
        if let Ok(surface) = surface.upgrade() {
            with_shell(&surface, |s| s.exists = false);
        }
    }
}
