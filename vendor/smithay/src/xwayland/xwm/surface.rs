use crate::{
    backend::input::KeyState,
    input::{
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, MotionEvent, PointerTarget, RelativeMotionEvent,
        },
        touch::TouchTarget,
        Seat, SeatHandler,
    },
    utils::{user_data::UserDataMap, Client, IsAlive, Logical, Rectangle, Serial, Size},
    wayland::{compositor, seat::WaylandFocus},
};
#[cfg(feature = "desktop")]
use crate::{
    desktop::{utils::under_from_surface_tree, WindowSurfaceType},
    utils::Point,
};

use atomic_float::AtomicF64;
use encoding_rs::WINDOWS_1252;
use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};
use tracing::warn;
use wayland_server::protocol::wl_surface::WlSurface;

use x11rb::{
    connection::Connection as _,
    properties::{WmClass, WmHints, WmSizeHints},
    protocol::{
        res::{query_client_ids, ClientIdSpec},
        xproto::{
            Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask,
            InputFocus, PropMode, Window as X11Window,
        },
    },
    rust_connection::{ConnectionError, RustConnection},
    wrapper::ConnectionExt,
};
use x11rb::{errors::ReplyError, protocol::shape::{self, ConnectionExt as _}};

use super::{send_configure_notify, X11Wm, XwmId};

/// X11 window managed by an [`X11Wm`](super::X11Wm)
#[derive(Debug, Clone)]
pub struct X11Surface {
    xwm: Option<XwmId>,
    client_scale: Option<Arc<AtomicF64>>,
    window: X11Window,
    pub(super) conn: Weak<RustConnection>,
    pub(super) atoms: super::Atoms,
    pub(crate) state: Arc<Mutex<SharedSurfaceState>>,
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(super) xdnd_active: Arc<AtomicBool>,
    user_data: Arc<UserDataMap>,
}

/// Possible errors when calling [X11Surface::send_ping]
#[derive(Debug, thiserror::Error)]
pub enum PingError {
    /// Not supported
    #[error("Ping protocol is not supported for this window")]
    NotSupported,
    /// Invalid timestamp (must not be `0`/`CURRENT_TIME`)
    #[error("Invalid timestamp provided")]
    InvalidTimestamp,
    /// Another ping is already in flight.
    #[error("Ping with timestamp {0} is still in flight")]
    PingAlreadyPending(u32),
    /// Error on the underlying X11 Connection
    #[error(transparent)]
    Connection(#[from] ConnectionError),
}

const MWM_HINTS_FLAGS_FIELD: usize = 0;
const MWM_HINTS_DECORATIONS_FIELD: usize = 2;
const MWM_HINTS_DECORATIONS: u32 = 1 << 1;

#[derive(Debug)]
pub(crate) struct SharedSurfaceState {
    pub(super) alive: bool,
    pub(super) wl_surface_id: Option<u32>,
    pub(super) wl_surface_serial: Option<u64>,
    pub(super) mapped_onto: Option<X11Window>,
    pub(super) geometry: Rectangle<i32, Logical>,
    pub(super) override_redirect: bool,

    // The associated wl_surface.
    pub(crate) wl_surface: Option<WlSurface>,

    title: String,
    class: String,
    instance: String,
    startup_id: Option<String>,
    pid: Option<u32>,
    protocols: Protocols,
    hints: Option<WmHints>,
    normal_hints: Option<WmSizeHints>,
    transient_for: Option<X11Window>,
    net_state: HashSet<Atom>,
    motif_hints: Vec<u32>,
    window_type: Vec<Atom>,
    pub(super) pending_ping_timestamp: Option<u32>,
    requested_states: RequestedStates,
    // `_NET_WM_DESKTOP` as last written: `Some(None)` is all desktops
    desktop: Option<Option<u32>>,
    // `_NET_WM_WINDOW_OPACITY`, 0 (transparent) to `u32::MAX` (opaque)
    opacity: Option<u32>,
    // The client's bounding shape (SHAPE), in client coordinates
    bounding_shape: Option<Vec<Rectangle<i32, Client>>>,
    // `_NET_WM_STRUT_PARTIAL` (or `_NET_WM_STRUT` along whole edges)
    strut: Option<[u32; 12]>,
    // `_NET_WM_ICON`, a new list on every change
    icons: Option<Arc<Vec<WmIcon>>>,
    // `_GTK_FRAME_EXTENTS`: left, right, top, bottom
    gtk_frame_extents: [u32; 4],
    // `_NET_FRAME_EXTENTS` as last written
    net_frame_extents: Option<[u32; 4]>,
}

/// One image of a window's `_NET_WM_ICON` (EWMH): `width` × `height`
/// pixels, rows top first, each `0xAARRGGBB` with straight (not
/// premultiplied) alpha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmIcon {
    /// Width in pixels
    pub width: u32,
    /// Height in pixels
    pub height: u32,
    /// `width * height` ARGB pixels
    pub pixels: Vec<u32>,
}

/// The images of a `_NET_WM_ICON` value: width, height and that many
/// pixels, repeated. An image larger than 1024 pixels a side, or cut
/// short, ends the list.
pub(super) fn parse_net_wm_icon(mut data: &[u32]) -> Vec<WmIcon> {
    let mut icons = Vec::new();
    while let [width, height, rest @ ..] = data {
        let (width, height) = (*width, *height);
        if width == 0 || height == 0 || width > 1024 || height > 1024 {
            break;
        }
        let n = (width * height) as usize;
        if rest.len() < n {
            break;
        }
        icons.push(WmIcon {
            width,
            height,
            pixels: rest[..n].to_vec(),
        });
        data = &rest[n..];
    }
    icons
}

/// The states a client asked for in the `_NET_WM_STATE` it set before
/// mapping its window (EWMH: the WM reads them then and decides). See
/// [`X11Surface::requested_states`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RequestedStates {
    /// `_NET_WM_STATE_ABOVE`
    pub above: bool,
    /// `_NET_WM_STATE_BELOW`
    pub below: bool,
    /// `_NET_WM_STATE_DEMANDS_ATTENTION`
    pub demands_attention: bool,
    /// `_NET_WM_STATE_MAXIMIZED_HORZ`
    pub maximized_horizontal: bool,
    /// `_NET_WM_STATE_MAXIMIZED_VERT`
    pub maximized_vertical: bool,
    /// `_NET_WM_STATE_FULLSCREEN`
    pub fullscreen: bool,
}

pub(super) type Protocols = Vec<WMProtocol>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum WMProtocol {
    TakeFocus,
    DeleteWindow,
    NetWmPing,
}

/// https://x.org/releases/X11R7.6/doc/xorg-docs/specs/ICCCM/icccm.html#input_focus
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InputMode {
    None,
    Passive,
    LocallyActive,
    GloballyActive,
}

impl PartialEq for X11Surface {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let self_alive = self.state.lock().unwrap().alive;
        let other_alive = other.state.lock().unwrap().alive;
        self.xwm == other.xwm && self.window == other.window && self_alive && other_alive
    }
}

/// Errors that can happen for operations on an [`X11Surface`]
#[derive(Debug, thiserror::Error)]
pub enum X11SurfaceError {
    /// Error on the underlying X11 Connection
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    /// Operation was unsupported for an override_redirect window
    #[error("Operation was unsupported for an override_redirect window")]
    UnsupportedForOverrideRedirect,
}

/// Window types of [`X11Surface`]s
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum WmWindowType {
    DropdownMenu,
    Dialog,
    Menu,
    Notification,
    Normal,
    PopupMenu,
    Splash,
    Toolbar,
    Tooltip,
    Utility,
    /// `_NET_WM_WINDOW_TYPE_DOCK`: a panel or dock
    Dock,
    /// `_NET_WM_WINDOW_TYPE_DESKTOP`: the desktop background window
    Desktop,
    /// KDE's `_KDE_NET_WM_WINDOW_TYPE_ON_SCREEN_DISPLAY`
    OnScreenDisplay,
    /// KDE's `_KDE_NET_WM_WINDOW_TYPE_CRITICAL_NOTIFICATION`
    CriticalNotification,
    /// KDE's `_KDE_NET_WM_WINDOW_TYPE_APPLET_POPUP`
    AppletPopup,
}

/// Window properties of [`X11Surface`]s
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum WmWindowProperty {
    Title,
    Class,
    Protocols,
    Hints,
    NormalHints,
    TransientFor,
    WindowType,
    MotifHints,
    StartupId,
    Pid,
    Opacity,
    /// The bounding or input shape (SHAPE extension)
    Shape,
    /// `_NET_WM_STRUT_PARTIAL` or `_NET_WM_STRUT`
    Strut,
    /// `_NET_WM_ICON`
    Icon,
    /// `_GTK_FRAME_EXTENTS`
    GtkFrameExtents,
}

impl X11Surface {
    /// Create a new [`X11Surface`] usually handled by an [`X11Wm`](super::X11Wm)
    ///
    /// ## Arguments
    ///
    /// - `window` X11 window id
    /// - `override_redirect` set if the X11 window has the override redirect flag set
    /// - `conn` Weak reference on the X11 connection
    /// - `atoms` Atoms struct as defined by the [xwm module](super).
    /// - `geometry` Initial geometry of the window
    pub fn new(
        xwm: Option<&X11Wm>,
        window: u32,
        override_redirect: bool,
        conn: Weak<RustConnection>,
        atoms: super::Atoms,
        geometry: Rectangle<i32, Logical>,
        xdnd_active: Arc<AtomicBool>,
    ) -> X11Surface {
        X11Surface {
            xwm: xwm.map(|wm| wm.id),
            client_scale: xwm.map(|wm| wm.client_scale.clone()),
            window,
            conn,
            atoms,
            state: Arc::new(Mutex::new(SharedSurfaceState {
                alive: true,
                wl_surface_id: None,
                wl_surface_serial: None,
                wl_surface: None,
                mapped_onto: None,
                geometry,
                override_redirect,
                title: String::from(""),
                class: String::from(""),
                instance: String::from(""),
                startup_id: None,
                pid: None,
                protocols: Vec::new(),
                hints: None,
                normal_hints: None,
                transient_for: None,
                net_state: HashSet::new(),
                motif_hints: vec![0; 5],
                window_type: Vec::new(),
                pending_ping_timestamp: None,
                requested_states: RequestedStates::default(),
                desktop: None,
                opacity: None,
                bounding_shape: None,
                strut: None,
                icons: None,
                gtk_frame_extents: [0; 4],
                net_frame_extents: None,
            })),
            xdnd_active,
            user_data: Arc::new(UserDataMap::new()),
        }
    }

    /// Returns the id of the X11Wm responsible for this surface, if any
    pub fn xwm_id(&self) -> Option<XwmId> {
        self.xwm
    }

    /// X11 protocol id of the underlying window
    pub fn window_id(&self) -> X11Window {
        self.window
    }

    /// X11 protocol id of the reparented window, if any
    pub fn mapped_window_id(&self) -> Option<X11Window> {
        self.state.lock().unwrap().mapped_onto
    }

    /// Set the X11 windows as mapped/unmapped affecting its visibility.
    ///
    /// It is an error to call this function on override redirect windows
    pub fn set_mapped(&self, mapped: bool) -> Result<(), X11SurfaceError> {
        if self.is_override_redirect() {
            return Err(X11SurfaceError::UnsupportedForOverrideRedirect);
        }

        if let Some(conn) = self.conn.upgrade() {
            if let Some(frame) = self.state.lock().unwrap().mapped_onto {
                if mapped {
                    let property = [1u32 /*NormalState*/, 0 /*WINDOW_NONE*/];
                    conn.change_property32(
                        PropMode::REPLACE,
                        self.window,
                        self.atoms.WM_STATE,
                        self.atoms.WM_STATE,
                        &property,
                    )?;
                    conn.map_window(frame)?;
                } else {
                    let property = [3u32 /*IconicState*/, 0 /*WINDOW_NONE*/];
                    conn.change_property32(
                        PropMode::REPLACE,
                        self.window,
                        self.atoms.WM_STATE,
                        self.atoms.WM_STATE,
                        &property,
                    )?;
                    conn.unmap_window(frame)?;
                }
                conn.flush()?;
            }
        }
        Ok(())
    }

    /// Returns if this window has the override redirect flag set or not
    pub fn is_override_redirect(&self) -> bool {
        self.state.lock().unwrap().override_redirect
    }

    /// Returns if the window is currently mapped or not
    pub fn is_mapped(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.wl_surface.is_some()
    }

    /// Returns if the window is still alive
    #[inline]
    pub fn alive(&self) -> bool {
        self.state.lock().unwrap().alive && self.conn.strong_count() != 0
    }

    /// Send a configure to this window.
    ///
    /// If `rect` is provided the new state will be send to the window.
    /// If `rect` is `None` a synthetic configure event with the existing state will be send.
    pub fn configure(&self, rect: impl Into<Option<Rectangle<i32, Logical>>>) -> Result<(), X11SurfaceError> {
        let rect = rect.into();
        if self.is_override_redirect() && rect.is_some() {
            return Err(X11SurfaceError::UnsupportedForOverrideRedirect);
        }

        if let Some(conn) = self.conn.upgrade() {
            let mut state = self.state.lock().unwrap();
            let client_scale = self
                .client_scale
                .as_ref()
                .map(|s| s.load(Ordering::Acquire))
                .unwrap_or(1.);
            let logical_rect = rect.unwrap_or(state.geometry);
            let rect = logical_rect.to_client_precise_round(client_scale);
            let aux = ConfigureWindowAux::default()
                .x(rect.loc.x)
                .y(rect.loc.y)
                .width(rect.size.w as u32)
                .height(rect.size.h as u32)
                .border_width(0);
            if let Some(frame) = state.mapped_onto {
                let win_aux = ConfigureWindowAux::default()
                    .width(rect.size.w as u32)
                    .height(rect.size.h as u32)
                    .border_width(0);
                conn.configure_window(frame, &aux)?;
                conn.configure_window(self.window, &win_aux)?;
                send_configure_notify(&conn, &self.window, rect, false)?;
            } else {
                conn.configure_window(self.window, &aux)?;
            }
            conn.flush()?;

            state.geometry = logical_rect;
        }
        Ok(())
    }

    /// Returns the associated wl_surface.
    ///
    /// This will only return `Some` once:
    ///   - The `WL_SURFACE_SERIAL` has been set on the x11 window, and
    ///   - The wl_surface has been assigned the same serial using the [xwayland
    ///     shell](crate::wayland::xwayland_shell) protocol on the wayland side,
    ///     and then committed.
    #[inline]
    pub fn wl_surface(&self) -> Option<WlSurface> {
        self.state.lock().unwrap().wl_surface.clone()
    }

    /// Returns the associated `wl_surface` id, once it has been set by
    /// xwayland.
    ///
    /// Note that XWayland will only set this if it was unable to bind the
    /// [xwayland shell](crate::wayland::xwayland_shell) protocol on the wayland
    /// side.
    #[deprecated = "Since XWayland 23.1, the recommended approach is to use [wl_surface_serial] and the [xwayland shell](crate::wayland::xwayland_shell) protocol on the wayland side to match X11 windows."]
    pub fn wl_surface_id(&self) -> Option<u32> {
        self.state.lock().unwrap().wl_surface_id
    }

    /// Returns the associated `wl_surface` serial, once it has been set by
    /// xwayland.
    ///
    /// XWayland will set this if it has bound the [xwayland
    /// shell](crate::wayland::xwayland_shell) protocol on the wayland side.
    /// Otherwise, it will set [`wl_surface_id`][Self::wl_surface_id] instead.
    pub fn wl_surface_serial(&self) -> Option<u64> {
        self.state.lock().unwrap().wl_surface_serial
    }

    /// Returns the current geometry of the underlying X11 window
    pub fn geometry(&self) -> Rectangle<i32, Logical> {
        self.state.lock().unwrap().geometry
    }

    /// Returns the current title of the underlying X11 window
    pub fn title(&self) -> String {
        self.state.lock().unwrap().title.clone()
    }

    /// Returns the current window class of the underlying X11 window
    pub fn class(&self) -> String {
        self.state.lock().unwrap().class.clone()
    }

    /// Returns the current window instance of the underlying X11 window
    pub fn instance(&self) -> String {
        self.state.lock().unwrap().instance.clone()
    }

    /// Returns the startup id of the underlying X11 window
    pub fn startup_id(&self) -> Option<String> {
        self.state.lock().unwrap().startup_id.clone()
    }

    /// Returns the PID of the underlying X11 window
    pub fn pid(&self) -> Option<u32> {
        self.state.lock().unwrap().pid
    }

    /// Returns the window's `_NET_WM_WINDOW_OPACITY` as a factor from 0.0
    /// (transparent) to 1.0 (opaque, also without the property).
    pub fn opacity(&self) -> f64 {
        self.state
            .lock()
            .unwrap()
            .opacity
            .map_or(1.0, |o| o as f64 / u32::MAX as f64)
    }

    /// Returns the window's bounding shape (SHAPE extension) as rectangles
    /// relative to its top-left corner, or `None` while it is not shaped.
    ///
    /// Xwayland gives the compositor only the input shape, so the parts
    /// outside these rectangles are drawn from whatever the buffer holds
    /// (black, usually) unless the compositor clips them.
    pub fn bounding_shape(&self) -> Option<Vec<Rectangle<i32, Logical>>> {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let state = self.state.lock().unwrap();
        state.bounding_shape.as_ref().map(|rects| {
            rects
                .iter()
                .map(|r| r.to_f64().to_logical(client_scale).to_i32_round())
                .collect()
        })
    }

    /// Follows the window's shapes from now on (`ShapeNotify`) and reads
    /// them: called once at mapping.
    pub(super) fn select_shape(&self) -> Result<(), ReplyError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        conn.shape_select_input(self.window, true)?;
        self.update_shape()
    }

    /// Re-reads the window's bounding and input shapes. A reparented
    /// window's frame gets their intersection as its input shape, or none
    /// while the window is unshaped: the frame is what Xwayland gives a
    /// `wl_surface`, and it forwards only that surface's input shape
    /// (`xwl_window_set_input_region`), so without this a window with an
    /// empty input shape still takes every click on its rectangle.
    pub(super) fn update_shape(&self) -> Result<(), ReplyError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let extents = conn.shape_query_extents(self.window)?.reply()?;
        let geo = conn.get_geometry(self.window)?.reply()?;
        let input = conn.shape_get_rectangles(self.window, shape::SK::INPUT)?.reply()?;
        // An unshaped window's input shape is its rectangle.
        let input_shaped = !matches!(
            input.rectangles.as_slice(),
            [r] if r.x == 0 && r.y == 0 && r.width == geo.width && r.height == geo.height
        );
        let bounding = if extents.bounding_shaped {
            let reply = conn.shape_get_rectangles(self.window, shape::SK::BOUNDING)?.reply()?;
            Some(
                reply
                    .rectangles
                    .iter()
                    .map(|r| Rectangle::new((r.x as i32, r.y as i32).into(), (r.width as i32, r.height as i32).into()))
                    .collect::<Vec<Rectangle<i32, Client>>>(),
            )
        } else {
            None
        };
        let frame = {
            let mut state = self.state.lock().unwrap();
            state.bounding_shape = bounding;
            state.mapped_onto
        };
        if let Some(frame) = frame {
            if input_shaped || extents.bounding_shaped {
                conn.shape_combine(
                    shape::SO::SET,
                    shape::SK::INPUT,
                    shape::SK::INPUT,
                    frame,
                    0,
                    0,
                    self.window,
                )?;
                if extents.bounding_shaped {
                    conn.shape_combine(
                        shape::SO::INTERSECT,
                        shape::SK::INPUT,
                        shape::SK::BOUNDING,
                        frame,
                        0,
                        0,
                        self.window,
                    )?;
                }
            } else {
                conn.shape_mask(shape::SO::SET, shape::SK::INPUT, frame, 0, 0, x11rb::NONE)?;
            }
            conn.flush()?;
        }
        Ok(())
    }

    /// Returns if the window is considered to be a popup.
    ///
    /// Corresponds to the internal `_NET_WM_STATE_MODAL` state of the underlying X11 window.
    pub fn is_popup(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.net_state.contains(&self.atoms._NET_WM_STATE_MODAL)
    }

    /// Returns if the underlying window is transient to another window.
    ///
    /// This might be used as a hint to manage windows in a group.
    pub fn is_transient_for(&self) -> Option<X11Window> {
        self.state.lock().unwrap().transient_for
    }

    /// Returns the hints for the underlying X11 window
    pub fn hints(&self) -> Option<WmHints> {
        self.state.lock().unwrap().hints
    }

    /// Returns the size hints for the underlying X11 window
    pub fn size_hints(&self) -> Option<WmSizeHints> {
        self.state.lock().unwrap().normal_hints
    }

    /// Returns the suggested minimum size of the underlying X11 window
    pub fn min_size(&self) -> Option<Size<i32, Logical>> {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let state = self.state.lock().unwrap();
        state
            .normal_hints
            .as_ref()
            .and_then(|hints| hints.min_size)
            .map(Size::<i32, Client>::from)
            .map(|s| s.to_f64().to_logical(client_scale).to_i32_round())
    }

    /// Returns the suggested minimum size of the underlying X11 window
    pub fn max_size(&self) -> Option<Size<i32, Logical>> {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let state = self.state.lock().unwrap();
        state
            .normal_hints
            .as_ref()
            .and_then(|hints| hints.max_size)
            .map(Size::<i32, Client>::from)
            .map(|s| s.to_f64().to_logical(client_scale).to_i32_round())
    }

    /// Returns the suggested base size of the underlying X11 window
    pub fn base_size(&self) -> Option<Size<i32, Logical>> {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let state = self.state.lock().unwrap();
        let res = state
            .normal_hints
            .as_ref()
            .and_then(|hints| hints.base_size)
            .map(Size::<i32, Client>::from)
            .map(|s| s.to_f64().to_logical(client_scale).to_i32_round());
        std::mem::drop(state);
        res.or_else(|| self.min_size())
    }

    /// Returns if the window is in the maximized state
    pub fn is_maximized(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.net_state.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_HORZ)
            && state.net_state.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_VERT)
    }

    /// Returns on which axes the window is maximized: whether its state
    /// holds `_NET_WM_STATE_MAXIMIZED_HORZ` and `_NET_WM_STATE_MAXIMIZED_VERT`.
    pub fn maximized_axes(&self) -> (bool, bool) {
        let state = self.state.lock().unwrap();
        (
            state.net_state.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_HORZ),
            state.net_state.contains(&self.atoms._NET_WM_STATE_MAXIMIZED_VERT),
        )
    }

    /// Returns if the window is in the fullscreen state
    pub fn is_fullscreen(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .net_state
            .contains(&self.atoms._NET_WM_STATE_FULLSCREEN)
    }

    /// Returns if the window is in the minimized state
    pub fn is_minimized(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .net_state
            .contains(&self.atoms._NET_WM_STATE_HIDDEN)
    }

    /// Returns if the window is in the activated state
    pub fn is_activated(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .net_state
            .contains(&self.atoms._NET_WM_STATE_FOCUSED)
    }

    /// Returns if the window asks to be left out of taskbars
    /// (`_NET_WM_STATE_SKIP_TASKBAR`)
    pub fn is_skip_taskbar(&self) -> bool {
        self.has_net_state(self.atoms._NET_WM_STATE_SKIP_TASKBAR)
    }

    /// Returns if the window asks to be left out of pagers
    /// (`_NET_WM_STATE_SKIP_PAGER`)
    pub fn is_skip_pager(&self) -> bool {
        self.has_net_state(self.atoms._NET_WM_STATE_SKIP_PAGER)
    }

    /// Returns if the window asks to be left out of window switchers
    /// (KDE's `_KDE_NET_WM_STATE_SKIP_SWITCHER`)
    pub fn is_skip_switcher(&self) -> bool {
        self.has_net_state(self.atoms._KDE_NET_WM_STATE_SKIP_SWITCHER)
    }

    fn has_net_state(&self, atom: Atom) -> bool {
        self.state.lock().unwrap().net_state.contains(&atom)
    }

    fn skip_atoms(&self) -> [Atom; 3] {
        [
            self.atoms._NET_WM_STATE_SKIP_TASKBAR,
            self.atoms._NET_WM_STATE_SKIP_PAGER,
            self.atoms._KDE_NET_WM_STATE_SKIP_SWITCHER,
        ]
    }

    /// Takes `_NET_WM_STATE_MODAL` from `states`, the `_NET_WM_STATE` the
    /// client set before mapping the window (replacing an earlier map's).
    pub(super) fn set_initial_modal(&self, mut states: impl Iterator<Item = Atom>) {
        let modal = self.atoms._NET_WM_STATE_MODAL;
        let on = states.any(|a| a == modal);
        let mut state = self.state.lock().unwrap();
        if on {
            state.net_state.insert(modal);
        } else {
            state.net_state.remove(&modal);
        }
    }

    /// Takes the skip states among `states`, the `_NET_WM_STATE` the client
    /// set before mapping the window (replacing those of an earlier map),
    /// and keeps the other states it asked for as [`RequestedStates`].
    pub(super) fn set_initial_skip_states(&self, states: impl Iterator<Item = Atom>) {
        let skips = self.skip_atoms();
        let a = &self.atoms;
        let states: Vec<Atom> = states.collect();
        let mut state = self.state.lock().unwrap();
        state.net_state.retain(|a| !skips.contains(a));
        state.net_state.extend(states.iter().copied().filter(|a| skips.contains(a)));
        state.requested_states = RequestedStates {
            above: states.contains(&a._NET_WM_STATE_ABOVE),
            below: states.contains(&a._NET_WM_STATE_BELOW),
            demands_attention: states.contains(&a._NET_WM_STATE_DEMANDS_ATTENTION),
            maximized_horizontal: states.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ),
            maximized_vertical: states.contains(&a._NET_WM_STATE_MAXIMIZED_VERT),
            fullscreen: states.contains(&a._NET_WM_STATE_FULLSCREEN),
        };
    }

    /// The states the client asked for before it last mapped the window,
    /// for the WM to grant or refuse when it manages it. The WM's own
    /// decisions are in the window's state (`is_maximized`, ...), which
    /// replaces the client's `_NET_WM_STATE` once the WM sets any.
    pub fn requested_states(&self) -> RequestedStates {
        self.state.lock().unwrap().requested_states
    }

    /// The state after a `_NET_WM_STATE` request's `action` (0 removes,
    /// 1 adds, 2 toggles) on `atom`, if the request names it.
    pub(super) fn requested_state(&self, action: u32, atoms: &[Atom], atom: Atom) -> Option<bool> {
        if !atoms.contains(&atom) {
            return None;
        }
        let now = self.has_net_state(atom);
        match action {
            0 => Some(false),
            1 => Some(true),
            2 => Some(!now),
            _ => None,
        }
    }

    /// Applies a `_NET_WM_STATE` request (`action` 0 removes, 1 adds,
    /// 2 toggles) to the skip states among `atoms`; true if one changed.
    pub(super) fn change_skip_states(&self, action: u32, atoms: &[Atom]) -> Result<bool, ConnectionError> {
        let skips = self.skip_atoms();
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        for &atom in atoms.iter().filter(|a| skips.contains(a)) {
            match (action, self.has_net_state(atom)) {
                (1 | 2, false) => added.push(atom),
                (0 | 2, true) => removed.push(atom),
                _ => {}
            }
        }
        if added.is_empty() && removed.is_empty() {
            return Ok(false);
        }
        self.change_net_state(&added, &removed)?;
        Ok(true)
    }

    /// Applies a `_NET_WM_STATE` request (`action` 0 removes, 1 adds,
    /// 2 toggles) to `_NET_WM_STATE_MODAL`, if it is among `atoms`; true if
    /// that changed.
    pub(super) fn change_modal(&self, action: u32, atoms: &[Atom]) -> Result<bool, ConnectionError> {
        let modal = self.atoms._NET_WM_STATE_MODAL;
        match self.requested_state(action, atoms, modal) {
            Some(on) if on != self.has_net_state(modal) => {
                let (added, removed): (&[Atom], &[Atom]) = if on { (&[modal], &[]) } else { (&[], &[modal]) };
                self.change_net_state(added, removed)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Returns true if the window is client-side decorated
    pub fn is_decorated(&self) -> bool {
        let state = self.state.lock().unwrap();
        if (state.motif_hints[MWM_HINTS_FLAGS_FIELD] & MWM_HINTS_DECORATIONS) != 0 {
            return state.motif_hints[MWM_HINTS_DECORATIONS_FIELD] == 0;
        }
        false
    }

    /// Sets the window as maximized or not.
    ///
    /// Allows the client to reflect this state in their UI.
    pub fn set_maximized(&self, maximized: bool) -> Result<(), ConnectionError> {
        if maximized {
            self.change_net_state(
                &[
                    self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                    self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                ],
                &[],
            )?;
        } else {
            self.change_net_state(
                &[],
                &[
                    self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                    self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                ],
            )?;
        }
        Ok(())
    }

    /// Sets the window as maximized on each axis.
    ///
    /// Allows the client to reflect this state in their UI.
    pub fn set_maximized_axes(&self, horizontal: bool, vertical: bool) -> Result<(), ConnectionError> {
        let (h, v) = (
            self.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
            self.atoms._NET_WM_STATE_MAXIMIZED_VERT,
        );
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        if horizontal { added.push(h) } else { removed.push(h) }
        if vertical { added.push(v) } else { removed.push(v) }
        self.change_net_state(&added, &removed)
    }

    /// Sets the window as fullscreen or not.
    ///
    /// Allows the client to reflect this state in their UI.
    pub fn set_fullscreen(&self, fullscreen: bool) -> Result<(), ConnectionError> {
        if fullscreen {
            self.change_net_state(&[self.atoms._NET_WM_STATE_FULLSCREEN], &[])?;
        } else {
            self.change_net_state(&[], &[self.atoms._NET_WM_STATE_FULLSCREEN])?;
        }
        Ok(())
    }

    /// Sets the window as suspended/hidden or not.
    ///
    /// Allows the client to e.g. stop rendering.
    pub fn set_suspended(&self, suspended: bool) -> Result<(), ConnectionError> {
        if suspended {
            self.change_net_state(&[self.atoms._NET_WM_STATE_HIDDEN], &[])?;
        } else {
            self.change_net_state(&[], &[self.atoms._NET_WM_STATE_HIDDEN])?;
        }
        Ok(())
    }

    /// Reports whether the window is kept above others
    /// (`_NET_WM_STATE_ABOVE`).
    pub fn set_keep_above(&self, above: bool) -> Result<(), ConnectionError> {
        self.set_net_state(self.atoms._NET_WM_STATE_ABOVE, above)
    }

    /// Reports whether the window is kept below others
    /// (`_NET_WM_STATE_BELOW`).
    pub fn set_keep_below(&self, below: bool) -> Result<(), ConnectionError> {
        self.set_net_state(self.atoms._NET_WM_STATE_BELOW, below)
    }

    /// Reports whether the window demands attention
    /// (`_NET_WM_STATE_DEMANDS_ATTENTION`).
    pub fn set_demands_attention(&self, demands: bool) -> Result<(), ConnectionError> {
        self.set_net_state(self.atoms._NET_WM_STATE_DEMANDS_ATTENTION, demands)
    }

    fn set_net_state(&self, atom: Atom, on: bool) -> Result<(), ConnectionError> {
        if on {
            self.change_net_state(&[atom], &[])
        } else {
            self.change_net_state(&[], &[atom])
        }
    }

    /// Reports the window's virtual desktop, `None` for all desktops
    /// (`_NET_WM_DESKTOP`, `0xFFFFFFFF`); written when it changes.
    pub fn set_desktop(&self, desktop: Option<u32>) -> Result<(), ConnectionError> {
        let mut state = self.state.lock().unwrap();
        if state.desktop == Some(desktop) {
            return Ok(());
        }
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        conn.change_property32(
            PropMode::REPLACE,
            self.window,
            self.atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL,
            &[desktop.unwrap_or(u32::MAX)],
        )?;
        conn.flush()?;
        state.desktop = Some(desktop);
        Ok(())
    }

    /// Returns the desktop the window's `_NET_WM_DESKTOP` names, which a
    /// client may set before mapping and EWMH has the WM honour then:
    /// `Some(None)` is all desktops (`0xFFFFFFFF`). Read from the server.
    pub fn requested_desktop(&self) -> Result<Option<Option<u32>>, ConnectionError> {
        let desktop = self.read_window_property_u32(self.atoms._NET_WM_DESKTOP)?;
        Ok(desktop.map(|d| (d != u32::MAX).then_some(d)))
    }

    /// Sets the window as activated or not.
    ///
    /// Allows the client to reflect this state in their UI.
    pub fn set_activated(&self, activated: bool) -> Result<(), ConnectionError> {
        if activated {
            self.change_net_state(&[self.atoms._NET_WM_STATE_FOCUSED], &[])?;
        } else {
            self.change_net_state(&[], &[self.atoms._NET_WM_STATE_FOCUSED])?;
        }
        Ok(())
    }

    /// Returns the reported window type of the underlying X11 window if set.
    ///
    /// Windows without a window type set should be considered to be of type `Normal` for
    /// backwards compatibility.
    pub fn window_type(&self) -> Option<WmWindowType> {
        self.state
            .lock()
            .unwrap()
            .window_type
            .iter()
            .find_map(|atom| match atom {
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_DROPDOWN_MENU => Some(WmWindowType::DropdownMenu),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_DIALOG => Some(WmWindowType::Dialog),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_MENU => Some(WmWindowType::Menu),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_NOTIFICATION => Some(WmWindowType::Notification),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_NORMAL => Some(WmWindowType::Normal),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_POPUP_MENU => Some(WmWindowType::PopupMenu),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_SPLASH => Some(WmWindowType::Splash),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_TOOLBAR => Some(WmWindowType::Toolbar),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_TOOLTIP => Some(WmWindowType::Tooltip),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_UTILITY => Some(WmWindowType::Utility),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_DOCK => Some(WmWindowType::Dock),
                x if *x == self.atoms._NET_WM_WINDOW_TYPE_DESKTOP => Some(WmWindowType::Desktop),
                x if *x == self.atoms._KDE_NET_WM_WINDOW_TYPE_ON_SCREEN_DISPLAY => {
                    Some(WmWindowType::OnScreenDisplay)
                }
                x if *x == self.atoms._KDE_NET_WM_WINDOW_TYPE_CRITICAL_NOTIFICATION => {
                    Some(WmWindowType::CriticalNotification)
                }
                x if *x == self.atoms._KDE_NET_WM_WINDOW_TYPE_APPLET_POPUP => Some(WmWindowType::AppletPopup),
                _ => None,
            })
    }

    /// Returns the images of the window's `_NET_WM_ICON`, `None` without
    /// one. Each change of the property gives a new list.
    pub fn icons(&self) -> Option<Arc<Vec<WmIcon>>> {
        self.state.lock().unwrap().icons.clone()
    }

    /// Returns whether the window's type list holds KDE's
    /// `_KDE_NET_WM_WINDOW_TYPE_OVERRIDE`, which asks for no border (KWin's
    /// `detectNoBorder`). It is a flag beside the window's type, which
    /// [`Self::window_type`] skips.
    pub fn is_override_type(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.window_type.contains(&self.atoms._KDE_NET_WM_WINDOW_TYPE_OVERRIDE)
    }

    /// Returns the space the window reserves at the X screen's edges, as
    /// EWMH's `_NET_WM_STRUT_PARTIAL` orders it (left, right, top, bottom
    /// widths, then the start and end of each: left y, right y, top x,
    /// bottom x), in logical coordinates of the X screen. A window with
    /// only `_NET_WM_STRUT` reserves along whole edges.
    pub fn strut(&self) -> Option<[i32; 12]> {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let strut = self.state.lock().unwrap().strut?;
        Some(strut.map(|v| (v.min(i32::MAX as u32) as f64 / client_scale).round() as i32))
    }

    /// Returns the margins of the window's client-side shadows
    /// (`_GTK_FRAME_EXTENTS`, GTK 3's): left, right, top, bottom, in
    /// logical coordinates; zero without the property.
    pub fn gtk_frame_extents(&self) -> [i32; 4] {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let extents = self.state.lock().unwrap().gtk_frame_extents;
        extents.map(|v| (v.min(i32::MAX as u32) as f64 / client_scale).round() as i32)
    }

    /// Tells the client the size of the decoration the compositor draws
    /// around it (`_NET_FRAME_EXTENTS`): left, right, top, bottom, in
    /// logical coordinates. Written only when it changed.
    pub fn set_frame_extents(&self, extents: [i32; 4]) -> Result<(), ConnectionError> {
        let client_scale = self
            .client_scale
            .as_ref()
            .map(|s| s.load(Ordering::Acquire))
            .unwrap_or(1.);
        let extents = extents.map(|v| (v.max(0) as f64 * client_scale).round() as u32);
        let mut state = self.state.lock().unwrap();
        if state.net_frame_extents == Some(extents) {
            return Ok(());
        }
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        conn.change_property32(
            PropMode::REPLACE,
            self.window,
            self.atoms._NET_FRAME_EXTENTS,
            AtomEnum::CARDINAL,
            &extents,
        )?;
        conn.flush()?;
        state.net_frame_extents = Some(extents);
        Ok(())
    }

    fn change_net_state(&self, added: &[Atom], removed: &[Atom]) -> Result<(), ConnectionError> {
        let mut state = self.state.lock().unwrap();

        let mut changed = false;
        for atom in removed {
            changed |= state.net_state.remove(atom);
        }
        for atom in added {
            changed |= state.net_state.insert(*atom);
        }

        if changed {
            let new_props = Vec::from_iter(state.net_state.iter().copied());

            let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
            conn.grab_server()?;
            let _guard = scopeguard::guard((), |_| {
                let _ = conn.ungrab_server();
                let _ = conn.flush();
            });

            conn.change_property32(
                PropMode::REPLACE,
                self.window,
                self.atoms._NET_WM_STATE,
                AtomEnum::ATOM,
                &new_props,
            )?;
        }

        Ok(())
    }

    fn input_mode(&self) -> InputMode {
        let state = self.state.lock().unwrap();
        match (
            state.hints.as_ref().and_then(|hints| hints.input).unwrap_or(true),
            state.protocols.contains(&WMProtocol::TakeFocus),
        ) {
            (false, false) => InputMode::None,
            (true, false) => InputMode::Passive, // the default
            (true, true) => InputMode::LocallyActive,
            (false, true) => InputMode::GloballyActive,
        }
    }

    /// Returns the ICCCM input hint: whether the window wants the
    /// compositor to give it the input focus (`WM_HINTS.input`, true when
    /// unset). A window without it takes no input at all, unless it also
    /// supports `WM_TAKE_FOCUS` ([`Self::supports_take_focus`]): then it
    /// takes the focus itself when asked (ICCCM's globally active model,
    /// Java's windows).
    pub fn accepts_input(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.hints.as_ref().and_then(|hints| hints.input).unwrap_or(true)
    }

    /// Returns whether the window lists `WM_TAKE_FOCUS` in `WM_PROTOCOLS`.
    pub fn supports_take_focus(&self) -> bool {
        self.state.lock().unwrap().protocols.contains(&WMProtocol::TakeFocus)
    }

    /// Asks the window to take the input focus (`WM_TAKE_FOCUS`). A
    /// globally active window then sets the focus itself if it wants it,
    /// which [`XwmHandler::focus_in`](super::XwmHandler::focus_in) reports.
    pub fn send_take_focus(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let event = ClientMessageEvent::new(
            32,
            self.window,
            self.atoms.WM_PROTOCOLS,
            [self.atoms.WM_TAKE_FOCUS, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        conn.send_event(false, self.window, EventMask::NO_EVENT, event)?;
        conn.flush()
    }

    /// Returns the window's `_NET_WM_USER_TIME`, read now, from its
    /// `_NET_WM_USER_TIME_WINDOW` when it names one (GTK's). 0 asks the
    /// window manager not to focus the window when it maps (EWMH).
    pub fn user_time(&self) -> Result<Option<u32>, ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let read = |window: X11Window, atom: Atom, ty: AtomEnum| -> Result<Option<u32>, ConnectionError> {
            match conn.get_property(false, window, atom, ty, 0, 1)?.reply_unchecked() {
                Ok(Some(reply)) => Ok(reply.value32().and_then(|mut v| v.next())),
                Ok(None) | Err(ConnectionError::ParseError(_)) => Ok(None),
                Err(err) => Err(err),
            }
        };
        let window = read(self.window, self.atoms._NET_WM_USER_TIME_WINDOW, AtomEnum::WINDOW)?
            .filter(|w| *w != 0)
            .unwrap_or(self.window);
        read(window, self.atoms._NET_WM_USER_TIME, AtomEnum::CARDINAL)
    }

    pub(super) fn update_properties(&self) -> Result<(), ConnectionError> {
        self.update_title()?;
        self.update_class()?;
        self.update_protocols()?;
        self.update_hints()?;
        self.update_normal_hints()?;
        self.update_transient_for()?;
        // NET_WM_STATE is managed by the WM, we don't need to update it unless explicitly asked to
        self.update_net_window_type()?;
        self.update_motif_hints()?;
        self.update_startup_id()?;
        self.update_pid()?;
        self.update_opacity()?;
        self.update_strut()?;
        self.update_icons()?;
        self.update_gtk_frame_extents()?;
        Ok(())
    }

    pub(super) fn update_property(&self, atom: Atom) -> Result<Option<WmWindowProperty>, ConnectionError> {
        match atom {
            atom if atom == self.atoms._NET_WM_NAME || atom == AtomEnum::WM_NAME.into() => {
                self.update_title()?;
                Ok(Some(WmWindowProperty::Title))
            }
            atom if atom == AtomEnum::WM_CLASS.into() => {
                self.update_class()?;
                Ok(Some(WmWindowProperty::Class))
            }
            atom if atom == self.atoms.WM_PROTOCOLS => {
                self.update_protocols()?;
                Ok(Some(WmWindowProperty::Protocols))
            }
            atom if atom == self.atoms.WM_HINTS => {
                self.update_hints()?;
                Ok(Some(WmWindowProperty::Hints))
            }
            atom if atom == AtomEnum::WM_NORMAL_HINTS.into() => {
                self.update_normal_hints()?;
                Ok(Some(WmWindowProperty::NormalHints))
            }
            atom if atom == AtomEnum::WM_TRANSIENT_FOR.into() => {
                self.update_transient_for()?;
                Ok(Some(WmWindowProperty::TransientFor))
            }
            atom if atom == self.atoms._NET_WM_WINDOW_TYPE => {
                self.update_net_window_type()?;
                Ok(Some(WmWindowProperty::WindowType))
            }
            atom if atom == self.atoms._MOTIF_WM_HINTS => {
                self.update_motif_hints()?;
                Ok(Some(WmWindowProperty::MotifHints))
            }
            atom if atom == self.atoms._NET_STARTUP_ID => {
                self.update_startup_id()?;
                Ok(Some(WmWindowProperty::StartupId))
            }
            atom if atom == self.atoms._NET_WM_PID => {
                self.update_pid()?;
                Ok(Some(WmWindowProperty::Pid))
            }
            atom if atom == self.atoms._NET_WM_WINDOW_OPACITY => {
                self.update_opacity()?;
                Ok(Some(WmWindowProperty::Opacity))
            }
            atom if atom == self.atoms._NET_WM_ICON => {
                self.update_icons()?;
                Ok(Some(WmWindowProperty::Icon))
            }
            atom if atom == self.atoms._NET_WM_STRUT_PARTIAL || atom == self.atoms._NET_WM_STRUT => {
                self.update_strut()?;
                Ok(Some(WmWindowProperty::Strut))
            }
            atom if atom == self.atoms._GTK_FRAME_EXTENTS => {
                self.update_gtk_frame_extents()?;
                Ok(Some(WmWindowProperty::GtkFrameExtents))
            }

            _ => Ok(None), // unknown
        }
    }

    fn update_class(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let (class, instance) = match WmClass::get(&*conn, self.window)?.reply_unchecked() {
            Ok(Some(wm_class)) => (
                WINDOWS_1252.decode(wm_class.class()).0.to_string(),
                WINDOWS_1252.decode(wm_class.instance()).0.to_string(),
            ),
            Ok(None) | Err(ConnectionError::ParseError(_)) => (Default::default(), Default::default()), // Getting the property failed
            Err(err) => return Err(err),
        };

        let mut state = self.state.lock().unwrap();
        state.class = class;
        state.instance = instance;

        Ok(())
    }

    fn update_hints(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let mut state = self.state.lock().unwrap();
        state.hints = match WmHints::get(&*conn, self.window)?.reply_unchecked() {
            Ok(hints) => hints,
            Err(ConnectionError::ParseError(_)) => None,
            Err(err) => return Err(err),
        };
        Ok(())
    }

    fn update_normal_hints(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let mut state = self.state.lock().unwrap();
        state.normal_hints = match WmSizeHints::get_normal_hints(&*conn, self.window)?.reply_unchecked() {
            Ok(hints) => hints,
            Err(ConnectionError::ParseError(_)) => None,
            Err(err) => return Err(err),
        };
        Ok(())
    }

    fn update_motif_hints(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let Some(hints) = (match conn
            .get_property(
                false,
                self.window,
                self.atoms._MOTIF_WM_HINTS,
                AtomEnum::ANY,
                0,
                2048,
            )?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply.value32().map(|vals| vals.collect::<Vec<_>>()),
            Ok(None) | Err(ConnectionError::ParseError(_)) => return Ok(()),
            Err(err) => return Err(err),
        }) else {
            return Ok(());
        };

        if hints.len() < 5 {
            return Ok(());
        }

        let mut state = self.state.lock().unwrap();
        state.motif_hints = hints;
        Ok(())
    }

    fn update_startup_id(&self) -> Result<(), ConnectionError> {
        if let Some(startup_id) = self.read_window_property_string(self.atoms._NET_STARTUP_ID)? {
            let mut state = self.state.lock().unwrap();
            state.startup_id = Some(startup_id);
        }
        Ok(())
    }

    fn update_pid(&self) -> Result<(), ConnectionError> {
        if let Some(pid) = self.read_window_property_u32(self.atoms._NET_WM_PID)? {
            let mut state = self.state.lock().unwrap();
            state.pid = Some(pid);
        }
        Ok(())
    }

    fn update_icons(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        // At most 4 MiB (a 1024 × 1024 image).
        let icons = match conn
            .get_property(false, self.window, self.atoms._NET_WM_ICON, AtomEnum::CARDINAL, 0, 1 << 20)?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply.value32().map(|v| parse_net_wm_icon(&v.collect::<Vec<_>>())),
            Ok(None) | Err(ConnectionError::ParseError(_)) => None,
            Err(err) => return Err(err),
        };
        self.state.lock().unwrap().icons = icons.filter(|i| !i.is_empty()).map(Arc::new);
        Ok(())
    }

    fn update_gtk_frame_extents(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let extents = match conn
            .get_property(false, self.window, self.atoms._GTK_FRAME_EXTENTS, AtomEnum::CARDINAL, 0, 4)?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply.value32().map(|v| v.collect::<Vec<u32>>()),
            Ok(None) | Err(ConnectionError::ParseError(_)) => None,
            Err(err) => return Err(err),
        };
        self.state.lock().unwrap().gtk_frame_extents =
            extents.and_then(|v| v.get(..4)?.try_into().ok()).unwrap_or([0; 4]);
        Ok(())
    }

    fn update_strut(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let read = |atom: Atom| -> Result<Option<Vec<u32>>, ConnectionError> {
            match conn
                .get_property(false, self.window, atom, AtomEnum::CARDINAL, 0, 12)?
                .reply_unchecked()
            {
                Ok(Some(reply)) => Ok(reply.value32().map(|v| v.collect())),
                Ok(None) | Err(ConnectionError::ParseError(_)) => Ok(None),
                Err(err) => Err(err),
            }
        };
        // `_NET_WM_STRUT_PARTIAL` wins; `_NET_WM_STRUT` covers whole edges
        // (X coordinates are 16 bits).
        let strut = match read(self.atoms._NET_WM_STRUT_PARTIAL)? {
            Some(v) if v.len() >= 12 => v[..12].try_into().ok(),
            _ => read(self.atoms._NET_WM_STRUT)?
                .filter(|v| v.len() >= 4)
                .map(|v| [v[0], v[1], v[2], v[3], 0, 0x7fff, 0, 0x7fff, 0, 0x7fff, 0, 0x7fff]),
        };
        self.state.lock().unwrap().strut = strut.filter(|s: &[u32; 12]| s[..4].iter().any(|w| *w > 0));
        Ok(())
    }

    fn update_opacity(&self) -> Result<(), ConnectionError> {
        // A deleted property makes the window opaque again.
        let opacity = self.read_window_property_u32(self.atoms._NET_WM_WINDOW_OPACITY)?;
        self.state.lock().unwrap().opacity = opacity;
        Ok(())
    }

    fn update_protocols(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let Some(protocols) = (match conn
            .get_property(
                false,
                self.window,
                self.atoms.WM_PROTOCOLS,
                AtomEnum::ATOM,
                0,
                2048,
            )?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply.value32().map(|vals| vals.collect::<Vec<_>>()),
            Ok(None) | Err(ConnectionError::ParseError(_)) => return Ok(()),
            Err(err) => return Err(err),
        }) else {
            return Ok(());
        };

        let mut state = self.state.lock().unwrap();
        state.protocols = protocols
            .into_iter()
            .filter_map(|atom| match atom {
                x if x == self.atoms.WM_TAKE_FOCUS => Some(WMProtocol::TakeFocus),
                x if x == self.atoms.WM_DELETE_WINDOW => Some(WMProtocol::DeleteWindow),
                x if x == self.atoms._NET_WM_PING => Some(WMProtocol::NetWmPing),
                _ => None,
            })
            .collect::<Vec<_>>();
        Ok(())
    }

    fn update_transient_for(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let reply = match conn
            .get_property(
                false,
                self.window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                0,
                2048,
            )?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply,
            Ok(None) | Err(ConnectionError::ParseError(_)) => return Ok(()),
            Err(err) => return Err(err),
        };
        let window = reply
            .value32()
            .and_then(|mut iter| iter.next())
            .filter(|w| *w != 0);

        let mut state = self.state.lock().unwrap();
        state.transient_for = window;
        Ok(())
    }

    fn update_title(&self) -> Result<(), ConnectionError> {
        let title = self
            .read_window_property_string(self.atoms._NET_WM_NAME)?
            .or(self.read_window_property_string(AtomEnum::WM_NAME)?)
            .unwrap_or_default();

        let mut state = self.state.lock().unwrap();
        state.title = title;
        Ok(())
    }

    fn update_net_window_type(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let atoms = match conn
            .get_property(
                false,
                self.window,
                self.atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                0,
                1024,
            )?
            .reply_unchecked()
        {
            Ok(atoms) => atoms,
            Err(ConnectionError::ParseError(_)) => return Ok(()),
            Err(err) => return Err(err),
        };

        let mut state = self.state.lock().unwrap();
        state.window_type = atoms
            .and_then(|atoms| Some(atoms.value32()?.collect::<Vec<_>>()))
            .unwrap_or_default();
        Ok(())
    }

    fn read_window_property_string(&self, atom: impl Into<Atom>) -> Result<Option<String>, ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let reply = match conn
            .get_property(false, self.window, atom, AtomEnum::ANY, 0, 2048)?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply,
            Ok(None) | Err(ConnectionError::ParseError(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        let Some(bytes) = reply.value8() else {
            return Ok(None);
        };
        let bytes = bytes.collect::<Vec<u8>>();

        match reply.type_ {
            x if x == AtomEnum::STRING.into() => Ok(Some(WINDOWS_1252.decode(&bytes).0.to_string())),
            x if x == self.atoms.UTF8_STRING => Ok(String::from_utf8(bytes).ok()),
            // `COMPOUND_TEXT`, which Xlib writes for text that is not all
            // Latin-1 (asked by name: it is rare, and not in `Atoms`).
            other => {
                let name = conn.get_atom_name(other)?.reply_unchecked()?;
                Ok(name
                    .filter(|n| n.name == b"COMPOUND_TEXT")
                    .map(|_| super::compound_text::decode(&bytes)))
            }
        }
    }

    fn read_window_property_u32(&self, atom: impl Into<Atom>) -> Result<Option<u32>, ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let reply = match conn
            .get_property(false, self.window, atom, AtomEnum::CARDINAL, 0, 1)?
            .reply_unchecked()
        {
            Ok(Some(reply)) => reply,
            Ok(None) | Err(ConnectionError::ParseError(_)) => return Ok(None),
            Err(err) => return Err(err),
        };

        if let Some(mut value32) = reply.value32() {
            if let Some(value) = value32.next() {
                return Ok(Some(value));
            }
        }

        Ok(None)
    }

    /// Retrieve user_data associated with this X11 window
    pub fn user_data(&self) -> &UserDataMap {
        &self.user_data
    }

    /// Sends a `_NET_WM_PING` message to the window.
    ///
    /// The passed `timestamp` must be unique, as older clients may only send the timestamp in the
    /// ping reply for use in matching the reply to the correct window.  In particular, do not pass
    /// `x11rb::CURRENT_TIME`.
    ///
    /// You can implement the
    /// [`XwmHandler::ping_acked()`](crate::xwayland::xwm::XwmHandler::ping_acked) trait item in
    /// order to be notified when the client responds.
    pub fn send_ping(&self, timestamp: u32) -> Result<(), PingError> {
        if timestamp == x11rb::CURRENT_TIME {
            Err(PingError::InvalidTimestamp)
        } else {
            let mut state = self.state.lock().unwrap();
            if let Some(timestamp) = &state.pending_ping_timestamp {
                Err(PingError::PingAlreadyPending(*timestamp))
            } else {
                let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
                if state.protocols.contains(&WMProtocol::NetWmPing) && timestamp != x11rb::CURRENT_TIME {
                    let event = ClientMessageEvent::new(
                        32,
                        self.window,
                        self.atoms.WM_PROTOCOLS,
                        [self.atoms._NET_WM_PING, timestamp, self.window, 0, 0],
                    );
                    conn.send_event(false, self.window, EventMask::NO_EVENT, event)?;
                    conn.flush()?;
                    state.pending_ping_timestamp = Some(timestamp);
                    Ok(())
                } else {
                    Err(PingError::NotSupported)
                }
            }
        }
    }

    /// Send a close request to this window.
    ///
    /// Will outright destroy windows that don't support the `NET_DELETE_WINDOW` protocol.
    pub fn close(&self) -> Result<(), ConnectionError> {
        let conn = self.conn.upgrade().ok_or(ConnectionError::UnknownError)?;
        let state = self.state.lock().unwrap();
        if state.protocols.contains(&WMProtocol::DeleteWindow) {
            let event = ClientMessageEvent::new(
                32,
                self.window,
                self.atoms.WM_PROTOCOLS,
                [self.atoms.WM_DELETE_WINDOW, 0, 0, 0, 0],
            );
            conn.send_event(false, self.window, EventMask::NO_EVENT, event)?;
        } else {
            conn.destroy_window(self.window)?;
        }
        conn.flush()
    }

    /// Get the client PID associated with the X11 window.
    pub fn get_client_pid(&self) -> Result<u32, Box<dyn std::error::Error>> {
        if let Some(connection) = self.conn.upgrade() {
            let window = self.window;

            match query_client_ids(
                &connection,
                &[ClientIdSpec {
                    client: window,
                    mask: x11rb::protocol::res::ClientIdMask::LOCAL_CLIENT_PID,
                }],
            ) {
                Ok(cookie) => {
                    let reply = cookie.reply()?;

                    if let Some(id_value) = reply.ids.first() {
                        if let Some(pid) = id_value.value.first().copied() {
                            return Ok(pid);
                        } else {
                            return Err(Box::new(std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "No matching client ID found",
                            )));
                        }
                    }
                }
                Err(_) => {
                    return Ok(0);
                }
            }
        }
        Ok(0)
    }

    /// Returns the topmost (sub-)surface under a given position of the surface.
    ///
    /// In case the window is not mapped or is unmanaged while an XDND operation is ongoing [`None`] is returned.
    ///
    /// - `point` has to be the position to query, relative to (0, 0) of the given surface + `location`.
    /// - `location` can be used to offset the returned point.
    /// - `surface_type` can be used to filter the underlying surface tree
    #[cfg(feature = "desktop")]
    pub fn surface_under(
        &self,
        point: Point<f64, Logical>,
        location: impl Into<Point<i32, Logical>>,
        surface_type: WindowSurfaceType,
    ) -> Option<(WlSurface, Point<i32, Logical>)> {
        if !surface_type.contains(WindowSurfaceType::TOPLEVEL) {
            return None;
        }
        if self.xdnd_active.load(Ordering::Acquire) && self.is_override_redirect() {
            return None;
        }
        if let Some(surface) = X11Surface::wl_surface(self).as_ref() {
            return under_from_surface_tree(surface, point, location, surface_type);
        }

        None
    }
}

/// Trait for objects, that represent an x11 window in some shape or form
/// and can be tested for equality.
pub trait X11Relatable {
    /// Returns if this object is considered to represent the same underlying x11 window as provided
    fn is_window(&self, window: &X11Surface) -> bool;
}

impl X11Relatable for X11Surface {
    fn is_window(&self, window: &X11Surface) -> bool {
        self == window
    }
}

impl X11Relatable for WlSurface {
    fn is_window(&self, window: &X11Surface) -> bool {
        let serial = compositor::with_states(self, |states| {
            states
                .cached_state
                .get::<crate::wayland::xwayland_shell::XWaylandShellCachedState>()
                .current()
                .serial
        });

        window.wl_surface_serial() == serial
    }
}

impl IsAlive for X11Surface {
    #[inline]
    fn alive(&self) -> bool {
        self.state.lock().unwrap().alive
    }
}

impl<D: SeatHandler + 'static> KeyboardTarget<D> for X11Surface {
    fn enter(&self, seat: &Seat<D>, data: &mut D, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        let (set_input_focus, send_take_focus) = match self.input_mode() {
            InputMode::None => return,
            InputMode::Passive => (true, false),
            InputMode::LocallyActive => (true, true),
            InputMode::GloballyActive => (false, true),
        };

        if let Some(conn) = self.conn.upgrade() {
            if set_input_focus {
                if let Err(err) = conn.set_input_focus(InputFocus::NONE, self.window, x11rb::CURRENT_TIME) {
                    warn!("Unable to set focus for X11Surface ({:?}): {}", self.window, err);
                }
            }

            if send_take_focus {
                let event = ClientMessageEvent::new(
                    32,
                    self.window,
                    self.atoms.WM_PROTOCOLS,
                    [self.atoms.WM_TAKE_FOCUS, x11rb::CURRENT_TIME, 0, 0, 0],
                );
                if let Err(err) = conn.send_event(false, self.window, EventMask::NO_EVENT, event) {
                    warn!(
                        "Unable to send take focus event for X11Surface ({:?}): {}",
                        self.window, err
                    );
                }
                let _ = conn.flush();
            }

            let _ = conn.flush();
        }

        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            KeyboardTarget::enter(surface, seat, data, keys, serial);
        }
    }

    fn leave(&self, seat: &Seat<D>, data: &mut D, serial: Serial) {
        if self.input_mode() == InputMode::None {
            return;
        } else if let Some(conn) = self.conn.upgrade() {
            if let Err(err) = conn.set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME) {
                warn!("Unable to unfocus X11Surface ({:?}): {}", self.window, err);
            }
            let _ = conn.flush();
        }

        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            KeyboardTarget::leave(surface, seat, data, serial);
        }
    }

    fn key(
        &self,
        seat: &Seat<D>,
        data: &mut D,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        if self.input_mode() == InputMode::None {
            return;
        }

        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            KeyboardTarget::key(surface, seat, data, key, state, serial, time)
        }
    }

    fn modifiers(&self, seat: &Seat<D>, data: &mut D, modifiers: ModifiersState, serial: Serial) {
        if self.input_mode() == InputMode::None {
            return;
        }

        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            KeyboardTarget::modifiers(surface, seat, data, modifiers, serial);
        }
    }
}

impl<D: SeatHandler + 'static> PointerTarget<D> for X11Surface {
    fn enter(&self, seat: &Seat<D>, data: &mut D, event: &MotionEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::enter(surface, seat, data, event);
        }
    }

    fn motion(&self, seat: &Seat<D>, data: &mut D, event: &MotionEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::motion(surface, seat, data, event);
        }
    }

    fn relative_motion(&self, seat: &Seat<D>, data: &mut D, event: &RelativeMotionEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::relative_motion(surface, seat, data, event);
        }
    }

    fn button(&self, seat: &Seat<D>, data: &mut D, event: &ButtonEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::button(surface, seat, data, event);
        }
    }

    fn axis(&self, seat: &Seat<D>, data: &mut D, frame: AxisFrame) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::axis(surface, seat, data, frame);
        }
    }

    fn frame(&self, seat: &Seat<D>, data: &mut D) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::frame(surface, seat, data);
        }
    }

    fn leave(&self, seat: &Seat<D>, data: &mut D, serial: Serial, time: u32) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::leave(surface, seat, data, serial, time);
        }
    }

    fn gesture_swipe_begin(&self, seat: &Seat<D>, data: &mut D, event: &GestureSwipeBeginEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_swipe_begin(surface, seat, data, event);
        }
    }

    fn gesture_swipe_update(&self, seat: &Seat<D>, data: &mut D, event: &GestureSwipeUpdateEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_swipe_update(surface, seat, data, event);
        }
    }

    fn gesture_swipe_end(&self, seat: &Seat<D>, data: &mut D, event: &GestureSwipeEndEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_swipe_end(surface, seat, data, event);
        }
    }

    fn gesture_pinch_begin(&self, seat: &Seat<D>, data: &mut D, event: &GesturePinchBeginEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_pinch_begin(surface, seat, data, event)
        }
    }

    fn gesture_pinch_update(&self, seat: &Seat<D>, data: &mut D, event: &GesturePinchUpdateEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_pinch_update(surface, seat, data, event)
        }
    }

    fn gesture_pinch_end(&self, seat: &Seat<D>, data: &mut D, event: &GesturePinchEndEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_pinch_end(surface, seat, data, event)
        }
    }

    fn gesture_hold_begin(&self, seat: &Seat<D>, data: &mut D, event: &GestureHoldBeginEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_hold_begin(surface, seat, data, event)
        }
    }

    fn gesture_hold_end(&self, seat: &Seat<D>, data: &mut D, event: &GestureHoldEndEvent) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            PointerTarget::gesture_hold_end(surface, seat, data, event)
        }
    }
}

impl<D: SeatHandler + 'static> TouchTarget<D> for X11Surface {
    fn down(&self, seat: &Seat<D>, data: &mut D, event: &crate::input::touch::DownEvent, seq: Serial) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::down(surface, seat, data, event, seq)
        }
    }

    fn up(&self, seat: &Seat<D>, data: &mut D, event: &crate::input::touch::UpEvent, seq: Serial) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::up(surface, seat, data, event, seq)
        }
    }

    fn motion(&self, seat: &Seat<D>, data: &mut D, event: &crate::input::touch::MotionEvent, seq: Serial) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::motion(surface, seat, data, event, seq)
        }
    }

    fn frame(&self, seat: &Seat<D>, data: &mut D, seq: Serial) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::frame(surface, seat, data, seq)
        }
    }

    fn cancel(&self, seat: &Seat<D>, data: &mut D, seq: Serial) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::cancel(surface, seat, data, seq)
        }
    }

    fn shape(&self, seat: &Seat<D>, data: &mut D, event: &crate::input::touch::ShapeEvent, seq: Serial) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::shape(surface, seat, data, event, seq)
        }
    }

    fn orientation(
        &self,
        seat: &Seat<D>,
        data: &mut D,
        event: &crate::input::touch::OrientationEvent,
        seq: Serial,
    ) {
        if let Some(surface) = self.state.lock().unwrap().wl_surface.as_ref() {
            TouchTarget::orientation(surface, seat, data, event, seq)
        }
    }
}

impl WaylandFocus for X11Surface {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        X11Surface::wl_surface(self).map(Cow::Owned)
    }
}
