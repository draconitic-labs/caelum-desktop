//!
//! Xwayland Window Manager module
//!
//! Provides an [`X11Wm`] type, which will register itself as a window manager
//! for a previously spawned Xwayland instances, allowing
//! backwards-compatibility by seamlessly integrating X11 windows into a wayland
//! compositor.
//!
//! To use this functionality you must first spawn an
//! [`XWayland`](super::XWayland) instance to attach a [`X11Wm`] to.
//!
//! # Associating an [`X11Surface`] with a [`WlSurface`][wayland_server::protocol::wl_surface::WlSurface]
//!
//! When an X11 window is created, XWayland will associate it with a
//! `wl_surface` that it creates via the wayland connection. This happens in two
//! steps:
//!
//!  - Via the [xwayland shell](crate::wayland::xwayland_shell) protocol, a
//!    serial number is set on the surface, and it is given the
//!    "xwayland_shell" role.
//!  - Via the X11 connection, a matching `WL_SURFACE_SERIAL` atom is set on the
//!    X11 window, which can be queried with
//!    [`X11Surface::wl_surface_serial()`].
//!
//! Note that these two steps can happen in any order.
//!
//! # Example
//!
//! ```no_run
//! #  use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
//! #  use smithay::wayland::selection::{SelectionTarget, SelectionHandler, data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler}};
//! #  use smithay::xwayland::{XWayland, XWaylandEvent, X11Wm, X11Surface, XwmHandler, xwm::{XwmId, ResizeEdge, Reorder}};
//! #  use smithay::utils::{Rectangle, Logical};
//! #  use std::os::unix::io::OwnedFd;
//! #  use std::process::Stdio;
//! #
//! struct State { /* ... */ }
//! # impl XWaylandShellHandler for State {
//! #     fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
//! #         unreachable!()
//! #     }
//! # }
//! impl XwmHandler for State {
//!     fn xwm_state(&mut self, xwm: XwmId) -> Option<&mut X11Wm> {
//!         // ...
//! #       unreachable!()
//!     }
//!     fn new_window(&mut self, xwm: XwmId, window: X11Surface) { /* ... */ }
//!     fn new_override_redirect_window(&mut self, xwm: XwmId, window: X11Surface) { /* ... */ }
//!     fn map_window_request(&mut self, xwm: XwmId, window: X11Surface) { /* ... */ }
//!     fn mapped_override_redirect_window(&mut self, xwm: XwmId, window: X11Surface) { /* ... */ }
//!     fn unmapped_window(&mut self, xwm: XwmId, window: X11Surface) { /* ... */ }
//!     fn destroyed_window(&mut self, xwm: XwmId, window: X11Surface) { /* ... */ }
//!     fn configure_request(&mut self, xwm: XwmId, window: X11Surface, x: Option<i32>, y: Option<i32>, w: Option<u32>, h: Option<u32>, reorder: Option<Reorder>) { /* ... */ }
//!     fn configure_notify(&mut self, xwm: XwmId, window: X11Surface, geometry: Rectangle<i32, Logical>, above: Option<u32>) { /* ... */ }
//!     fn resize_request(&mut self, xwm: XwmId, window: X11Surface, button: u32, resize_edge: ResizeEdge) { /* ... */ }
//!     fn move_request(&mut self, xwm: XwmId, window: X11Surface, button: u32) { /* ... */ }
//!     fn send_selection(&mut self, xwm: XwmId, selection: SelectionTarget, mime_type: String, fd: OwnedFd) { /* ... */ }
//! }
//! #
//! # let dh = unreachable!();
//! # let handle: smithay::reexports::calloop::LoopHandle<'static, State> = unreachable!();
//!
//! let (xwayland, client) = XWayland::spawn(
//!     &dh,
//!     None,
//!     std::iter::empty::<(String, String)>(),
//!     true,
//!     Stdio::null(),
//!     Stdio::null(),
//!     |_| (),
//! )
//! .expect("failed to start XWayland");

//! let ret = handle.insert_source(xwayland, move |event, _, data| match event {
//!     XWaylandEvent::Ready {
//!         x11_socket,
//!         display_number: _,
//!     } => {
//!         let wm = X11Wm::start_wm(
//!             handle.clone(),
//!             &dh,
//!             x11_socket,
//!             client.clone(),
//!         )
//!         .expect("Failed to attach X11 Window Manager");
//!         
//!         // store the WM somewhere
//!     }
//!     XWaylandEvent::Error => eprintln!("XWayland failed to start!"),
//! }); if let Err(e) = ret { tracing::error!( "Failed to insert the
//! XWaylandSource into the event loop: {}", e ); }
//! ```

use crate::{
    input::{
        dnd::{DndFocus, DndGrabHandler},
        SeatHandler,
    },
    output::Output,
    utils::{x11rb::X11Source, Client, Logical, Point, Rectangle, Size},
    wayland::{
        selection::SelectionTarget,
        xwayland_shell::{self, XWaylandShellHandler},
    },
};
use atomic_float::AtomicF64;
use calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use rustix::fs::OFlags;
use std::{
    cmp::Reverse,
    cell::RefCell,
    collections::{BinaryHeap, HashMap},
    fmt,
    ops::Deref,
    os::unix::{
        io::{AsFd, OwnedFd},
        net::UnixStream,
    },
    sync::{atomic::Ordering, Arc, Weak},
};
use tracing::{debug, debug_span, error, info, trace, warn};
use wayland_server::{DisplayHandle, Resource};

pub use x11rb::protocol::xproto::Window as X11Window;
use x11rb::{
    connection::Connection as _,
    errors::{ReplyError, ReplyOrIdError},
    protocol::{
        composite::{ConnectionExt as _, Redirect},
        randr::{ConnectionExt as _, Notify, NotifyMask},
        render::{ConnectionExt as _, CreatePictureAux, PictureWrapper},
        xfixes::ConnectionExt as _,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, Colormap, ColormapAlloc, ConfigWindow, ConfigureNotifyEvent,
            ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, CursorWrapper, EventMask,
            FontWrapper, GcontextWrapper, ImageFormat, PixmapWrapper, PropMode, Property, QueryExtensionReply,
            Screen, StackMode, Visualid, WindowClass, CONFIGURE_NOTIFY_EVENT,
        },
        ErrorKind, Event,
    },
    rust_connection::{ConnectionError, DefaultStream, RustConnection},
    wrapper::ConnectionExt as _,
};

mod compound_text;
mod dnd;
pub mod settings;
use settings::{NameError, Value, XSettings};
mod selection;
mod surface;
use self::dnd::XWmDnd;
pub use self::dnd::XwmOfferData;
use self::selection::*;
pub use self::surface::*;

#[allow(missing_docs)]
mod atoms {
    x11rb::atom_manager! {
        /// Atoms used by the XWM and X11Surface types
        pub Atoms:
        AtomsCookie {
            // wayland-stuff
            WL_SURFACE_ID,
            WL_SURFACE_SERIAL,

            // private
            _SMITHAY_CLOSE_CONNECTION,

            // data formats
            UTF8_STRING,
            TEXT,

            // client -> server
            WM_NAME,
            WM_HINTS,
            WM_PROTOCOLS,
            WM_TAKE_FOCUS,
            WM_DELETE_WINDOW,
            WM_CHANGE_STATE,
            _NET_WM_NAME,
            _NET_WM_MOVERESIZE,
            _NET_WM_PID,
            _NET_WM_WINDOW_TYPE,
            _NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
            _NET_WM_WINDOW_TYPE_DIALOG,
            _NET_WM_WINDOW_TYPE_MENU,
            _NET_WM_WINDOW_TYPE_NOTIFICATION,
            _NET_WM_WINDOW_TYPE_NORMAL,
            _NET_WM_WINDOW_TYPE_POPUP_MENU,
            _NET_WM_WINDOW_TYPE_SPLASH,
            _NET_WM_WINDOW_TYPE_TOOLBAR,
            _NET_WM_WINDOW_TYPE_TOOLTIP,
            _NET_WM_WINDOW_TYPE_UTILITY,
            _NET_WM_WINDOW_TYPE_DOCK,
            _NET_WM_WINDOW_TYPE_DESKTOP,
            _KDE_NET_WM_WINDOW_TYPE_ON_SCREEN_DISPLAY,
            _KDE_NET_WM_WINDOW_TYPE_CRITICAL_NOTIFICATION,
            _KDE_NET_WM_WINDOW_TYPE_APPLET_POPUP,
            _KDE_NET_WM_WINDOW_TYPE_OVERRIDE,
            _NET_WM_STRUT,
            _NET_WM_STRUT_PARTIAL,
            _NET_WM_ICON,
            _NET_WM_STATE_MODAL,
            _MOTIF_WM_HINTS,
            _NET_STARTUP_ID,
            _NET_WM_WINDOW_OPACITY,
            _NET_WM_USER_TIME,
            _NET_WM_USER_TIME_WINDOW,
            _GTK_FRAME_EXTENTS,

            // server -> client
            _NET_FRAME_EXTENTS,
            WM_S0,
            WM_STATE,
            _NET_WM_CM_S0,
            _NET_SUPPORTED,
            _NET_ACTIVE_WINDOW,
            _NET_CLIENT_LIST,
            _NET_CLIENT_LIST_STACKING,
            _NET_WM_PING,
            _NET_WM_STATE,
            _NET_WM_STATE_MAXIMIZED_VERT,
            _NET_WM_STATE_MAXIMIZED_HORZ,
            _NET_WM_STATE_HIDDEN,
            _NET_WM_STATE_FULLSCREEN,
            _NET_WM_STATE_FOCUSED,
            _NET_WM_STATE_SKIP_TASKBAR,
            _NET_WM_STATE_SKIP_PAGER,
            _KDE_NET_WM_STATE_SKIP_SWITCHER,
            _NET_WM_STATE_ABOVE,
            _NET_WM_STATE_BELOW,
            _NET_WM_STATE_DEMANDS_ATTENTION,
            _NET_CLOSE_WINDOW,
            _NET_WM_DESKTOP,
            _NET_NUMBER_OF_DESKTOPS,
            _NET_CURRENT_DESKTOP,
            _NET_DESKTOP_NAMES,
            _NET_DESKTOP_GEOMETRY,
            _NET_DESKTOP_VIEWPORT,
            _NET_WORKAREA,
            _NET_SUPPORTING_WM_CHECK,
            _XSETTINGS_SETTINGS,

            // selection
            _WL_SELECTION,
            _WL_TARGETS0,
            _WL_TARGETS1,
            _WL_TARGETS2,
            _WL_TARGETS3,
            CLIPBOARD_MANAGER,
            CLIPBOARD,
            PRIMARY,
            TARGETS,
            TIMESTAMP,
            INCR,
            DELETE,
            _XSETTINGS_S0,

            // dnd
            XdndSelection,
            XdndAware,
            XdndStatus,
            XdndPosition,
            XdndEnter,
            XdndLeave,
            XdndDrop,
            XdndFinished,
            XdndProxy,
            XdndTypeList,
            XdndActionMove,
            XdndActionCopy,
            XdndActionAsk,
            XdndActionPrivate,
        }
    }
}
pub use self::atoms::Atoms;

use super::XWaylandClientData;

crate::utils::ids::id_gen!(xwm_id);

/// Id of an X11 WM
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct XwmId(usize);

/// Window asks to be re-stacked
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reorder {
    /// to the top of the stack
    Top,
    /// directly above the given window id
    Above(X11Window),
    /// directly below the given window id
    Below(X11Window),
    /// to the bottom of the stack
    Bottom,
}

enum StackingDirection {
    Downwards,
    Upwards,
}

impl StackingDirection {
    fn pos_comparator(&self, pos: usize, last_pos: usize) -> bool {
        match self {
            Self::Downwards => last_pos < pos,
            Self::Upwards => last_pos > pos,
        }
    }

    fn stack_mode(&self) -> StackMode {
        match self {
            Self::Downwards => StackMode::BELOW,
            Self::Upwards => StackMode::ABOVE,
        }
    }
}

/// Handler trait for X11Wm interactions
pub trait XwmHandler {
    /// [`X11Wm`] getter for a given ID.
    ///
    /// `None` once that WM is gone (after [`XwmHandler::disconnected`]):
    /// event-loop sources, offers and drag focus can outlive it, and each
    /// caller then drops what it was doing.
    fn xwm_state(&mut self, xwm: XwmId) -> Option<&mut X11Wm>;

    /// A new X11 window was created.
    ///
    /// New windows are not mapped yet, but various information is already accessible.
    /// In general new windows will either stay in this state, if they serve secondary purposes
    /// or request to be mapped shortly afterwards.
    fn new_window(&mut self, xwm: XwmId, window: X11Surface);
    /// A new X11 window with the override redirect flag.
    ///
    /// New override_redirect windows are not mapped yet, but can become any time.
    /// Window manager are not supposed to manage these windows and thus cannot intercept
    /// most operations (including mapping).
    ///
    /// It is best to replicate their state in smithay as faithfully as possible (e.g. positioning)
    /// and don't touch their state in any way.
    fn new_override_redirect_window(&mut self, xwm: XwmId, window: X11Surface);
    /// Window requests to be mapped.
    ///
    /// To grant the wish you have to call `X11Surface::set_mapped(true)` for the window to become visible.
    fn map_window_request(&mut self, xwm: XwmId, window: X11Surface);
    /// Notification a window was mapped sucessfully
    fn map_window_notify(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Override redirect window was mapped.
    ///
    /// This is a notification. The XWM cannot prohibit override redirect windows to become mapped.
    fn mapped_override_redirect_window(&mut self, xwm: XwmId, window: X11Surface);
    /// Window was unmapped.
    fn unmapped_window(&mut self, xwm: XwmId, window: X11Surface);
    /// Window was destroyed
    fn destroyed_window(&mut self, xwm: XwmId, window: X11Surface);

    /// Window asks to be positioned or sized differently.
    ///
    /// Requests can be granted by calling [`X11Surface::configure`] with updated values.
    #[allow(clippy::too_many_arguments)]
    fn configure_request(
        &mut self,
        xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        reorder: Option<Reorder>,
    );
    /// Window was reconfigured.
    ///
    /// This call will be done as a notification for both normal and override-redirect windows.
    /// Override-redirect windows can modify their size, position and stack order at any time and the compositor
    /// should properly reflect these new values to avoid bugs.
    fn configure_notify(
        &mut self,
        xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        above: Option<X11Window>,
    );
    /// A window property has changed.
    fn property_notify(&mut self, xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        let _ = (xwm, window, property);
    }
    /// Window requests to be maximized.
    fn maximize_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window requests to be unmaximized.
    fn unmaximize_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window requests to be maximized on one axis: a `_NET_WM_STATE`
    /// request naming one of `_NET_WM_STATE_MAXIMIZED_HORZ` and
    /// `_NET_WM_STATE_MAXIMIZED_VERT`. `horizontal` and `vertical` are the
    /// state the window asks for on each axis. Ignored by default.
    fn maximize_axes_request(&mut self, xwm: XwmId, window: X11Surface, horizontal: bool, vertical: bool) {
        let _ = (xwm, window, horizontal, vertical);
    }
    /// The window changed one of its skip states with a `_NET_WM_STATE`
    /// request, which the WM has applied: read them with
    /// [`X11Surface::is_skip_taskbar`], [`X11Surface::is_skip_pager`] and
    /// [`X11Surface::is_skip_switcher`]. Ignored by default.
    fn skip_state_changed(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// The mapped window became modal, or no longer is
    /// ([`X11Surface::is_popup`]), by a `_NET_WM_STATE` request, which the WM
    /// has applied. Ignored by default.
    fn modal_state_changed(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window asks to be activated (`_NET_ACTIVE_WINDOW`). `source` is the
    /// EWMH source indication (1: an application, 2: a pager or other
    /// tool, 0: a client older than the indication); `timestamp` is the
    /// client's (0: none); `currently_active` is the window the client
    /// names as its own active one. Ignored by default.
    fn active_window_request(
        &mut self,
        xwm: XwmId,
        window: X11Surface,
        source: u32,
        timestamp: u32,
        currently_active: Option<X11Surface>,
    ) {
        let _ = (xwm, window, source, timestamp, currently_active);
    }
    /// Window asks for `_NET_WM_STATE_ABOVE` on or off (the state after the
    /// request's remove, add or toggle of the one the WM last set). The WM
    /// reports what it decided with [`X11Surface::set_keep_above`]. Ignored
    /// by default.
    fn keep_above_request(&mut self, xwm: XwmId, window: X11Surface, above: bool) {
        let _ = (xwm, window, above);
    }
    /// Window asks for `_NET_WM_STATE_BELOW` on or off, as
    /// [`XwmHandler::keep_above_request`]; reported with
    /// [`X11Surface::set_keep_below`]. Ignored by default.
    fn keep_below_request(&mut self, xwm: XwmId, window: X11Surface, below: bool) {
        let _ = (xwm, window, below);
    }
    /// Window asks for `_NET_WM_STATE_DEMANDS_ATTENTION` on or off;
    /// reported with [`X11Surface::set_demands_attention`]. Ignored by
    /// default.
    fn demands_attention_request(&mut self, xwm: XwmId, window: X11Surface, demands: bool) {
        let _ = (xwm, window, demands);
    }
    /// A pager or tool asks to close the window (`_NET_CLOSE_WINDOW`).
    /// Ignored by default.
    fn close_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window asks to go to virtual desktop `desktop`, `None` for all of
    /// them (`_NET_WM_DESKTOP`); reported with [`X11Surface::set_desktop`].
    /// Ignored by default.
    fn desktop_request(&mut self, xwm: XwmId, window: X11Surface, desktop: Option<u32>) {
        let _ = (xwm, window, desktop);
    }
    /// A client asks to switch to virtual desktop `desktop`
    /// (`_NET_CURRENT_DESKTOP`); reported with [`X11Wm::set_desktops`].
    /// Ignored by default.
    fn current_desktop_request(&mut self, xwm: XwmId, desktop: u32) {
        let _ = (xwm, desktop);
    }
    /// Window requests to be fullscreened.
    fn fullscreen_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window requests to be unfullscreened.
    fn unfullscreen_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window requests to be minimized.
    fn minimize_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }
    /// Window requests to be unminimized.
    fn unminimize_request(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }

    /// Window requests to be resized.
    ///
    /// The window will be holding a grab on the mouse button provided and requests
    /// to be resized on the edges passed.
    fn resize_request(&mut self, xwm: XwmId, window: X11Surface, button: u32, resize_edge: ResizeEdge);
    /// Window requests to be moved.
    ///
    /// The window will be holding a grab on the mouse button provided.
    fn move_request(&mut self, xwm: XwmId, window: X11Surface, button: u32);

    /// Window has responded to a `_NET_WM_PING` request.
    fn ping_acked(&mut self, xwm: XwmId, window: X11Surface, timestamp: u32) {
        let _ = (xwm, window, timestamp);
    }

    /// The X input focus moved into a managed window, its own or a child
    /// (`FocusIn`; not the focus the pointer or a grab moves). A window in
    /// ICCCM's globally active model (no input hint, `WM_TAKE_FOCUS`) takes
    /// the focus itself once asked ([`X11Surface::send_take_focus`]); this
    /// is how the compositor learns that it did.
    fn focus_in(&mut self, xwm: XwmId, window: X11Surface) {
        let _ = (xwm, window);
    }

    /// Window requests access to the given selection.
    fn allow_selection_access(&mut self, xwm: XwmId, selection: SelectionTarget) -> bool {
        let _ = (xwm, selection);
        false
    }

    /// The given selection is being read by an X client and needs to be written to the provided file descriptor
    fn send_selection(&mut self, xwm: XwmId, selection: SelectionTarget, mime_type: String, fd: OwnedFd) {
        let _ = (xwm, selection, mime_type, fd);
        panic!("`allow_selection_access` returned true without `send_selection` implementation to handle transfers.");
    }

    /// A new selection was set by an X client with provided mime_types
    fn new_selection(&mut self, xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        let _ = (xwm, selection, mime_types);
    }

    /// A proviously set selection of an X client got cleared
    fn cleared_selection(&mut self, xwm: XwmId, selection: SelectionTarget) {
        let _ = (xwm, selection);
    }

    /// The primary output of the randr protocol state was updated
    fn randr_primary_output_change(&mut self, xwm: XwmId, output_name: Option<String>) {
        let _ = (xwm, output_name);
    }

    /// WM has lost connection to X server
    fn disconnected(&mut self, _xwm: XwmId) {}
}

/// The runtime state of an reparenting XWayland window manager.
#[derive(Debug)]
pub struct X11Wm {
    id: XwmId,
    conn: Arc<RustConnection>,
    client_scale: Arc<AtomicF64>,
    screen: Screen,
    wm_window: OwnedX11Window,
    atoms: Atoms,
    xsettings: XSettings,
    randr_primary: u32,

    pub(crate) unpaired_surfaces: HashMap<u64, X11Window>,
    sequences_to_ignore: BinaryHeap<Reverse<u16>>,
    colormaps: RefCell<HashMap<Visualid, Colormap>>,

    // selections
    _xfixes_data: QueryExtensionReply,
    clipboard: XWmSelection,
    primary: XWmSelection,
    dnd: XWmDnd,

    pub(crate) windows: Vec<X11Surface>,
    // oldest mapped -> newest
    client_list: Vec<X11Window>,
    // bottom -> top
    client_list_stacking: Vec<X11Window>,

    // the root's desktop properties as last written (`set_desktops`)
    desktops: Option<Desktops>,
    active_window: Option<X11Window>,

    span: tracing::Span,
}

/// The virtual desktops as [`X11Wm::set_desktops`] reports them on the root
/// window (`_NET_NUMBER_OF_DESKTOPS`, `_NET_CURRENT_DESKTOP`,
/// `_NET_DESKTOP_NAMES`, `_NET_DESKTOP_GEOMETRY`, `_NET_DESKTOP_VIEWPORT`,
/// `_NET_WORKAREA`), in the compositor's logical coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desktops {
    /// One name per desktop (at least one desktop).
    pub names: Vec<String>,
    /// The current desktop.
    pub current: u32,
    /// The size of the whole screen.
    pub geometry: Size<i32, Logical>,
    /// The work area (the screen minus panels), the same on every desktop.
    pub work_area: Rectangle<i32, Logical>,
}

impl Drop for X11Wm {
    fn drop(&mut self) {
        xwm_id::remove(self.id.0);
    }
}

/// Edge values for resizing
///
// These values are used to indicate which edge of a surface is being dragged in a resize operation.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    TopLeft,
    BottomLeft,
    Right,
    TopRight,
    BottomRight,
}

/// Errors generated working with Xwm Selections
#[derive(thiserror::Error, Debug)]
pub enum SelectionError {
    /// X11 Error occured setting the selection
    #[error(transparent)]
    X11Error(#[from] ReplyOrIdError),
    /// Calloop error occured trying to register transfer with event loop
    #[error(transparent)]
    Calloop(#[from] calloop::Error),
    /// Unable to determine internal Atom for given mime-type
    #[error("Unable to determine ATOM matching mime-type")]
    UnableToDetermineAtom,
}

impl From<ConnectionError> for SelectionError {
    #[inline]
    fn from(err: ConnectionError) -> Self {
        SelectionError::X11Error(err.into())
    }
}

/// Errors generated updating XSETTINGS
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// X11 Error occured updating XSETTINGS
    #[error(transparent)]
    X11Error(#[from] ConnectionError),
    /// A provided name isn't allowed
    #[error("Name '{name}' isn't valid: {error}")]
    NameError {
        /// Name that failed to parse
        name: String,
        #[source]
        /// Validation error
        error: NameError,
    },
}

/// Errors generated updating the primary output
#[derive(Debug, thiserror::Error)]
pub enum PrimaryOutputError {
    /// X11 Error occured updating xrandr primary output
    #[error(transparent)]
    X11Error(#[from] ReplyError),
    /// The output was unknown to Xwayland
    #[error("The provided output wasn't known to Xwayland")]
    OutputUnknown,
}

impl From<ConnectionError> for PrimaryOutputError {
    fn from(value: ConnectionError) -> Self {
        PrimaryOutputError::X11Error(value.into())
    }
}

#[derive(Debug, Clone)]
struct OwnedX11Window {
    conn: Weak<RustConnection>,
    window: Arc<X11Window>,
}

impl OwnedX11Window {
    fn new(window: X11Window, conn: &Arc<RustConnection>) -> Self {
        OwnedX11Window {
            conn: Arc::downgrade(conn),
            window: Arc::new(window),
        }
    }
}

impl PartialEq for OwnedX11Window {
    fn eq(&self, other: &Self) -> bool {
        *self.window == *other.window
    }
}

impl PartialEq<X11Window> for OwnedX11Window {
    fn eq(&self, other: &X11Window) -> bool {
        *self.window == *other
    }
}

impl Deref for OwnedX11Window {
    type Target = X11Window;

    fn deref(&self) -> &Self::Target {
        &self.window
    }
}

impl Drop for OwnedX11Window {
    fn drop(&mut self) {
        if let Some(window) = Arc::get_mut(&mut self.window) {
            if let Some(conn) = self.conn.upgrade() {
                if let Err(err) = conn.destroy_window(*window) {
                    warn!("Failed to destroy window: {}", err);
                }
                let _ = conn.flush();
            }
        }
    }
}

impl X11Wm {
    /// Start a new window manager for a given Xwayland connection
    ///
    /// ## Arguments
    /// - `handle` is an eventloop handle used to queue up and handle incoming X11 events
    /// - `dh` is the corresponding display handle to the wayland connection of the Xwayland instance
    /// - `connection` is the corresponding x11 client connection of the Xwayland instance
    /// - `client` is the wayland client instance of the Xwayland instance
    pub fn start_wm<D>(
        handle: LoopHandle<'static, D>,
        dh: &DisplayHandle,
        connection: UnixStream,
        client: wayland_server::Client,
    ) -> Result<Self, Box<dyn std::error::Error>>
    where
        D: XwmHandler,
        D: xwayland_shell::XWaylandShellHandler,
        D: SeatHandler,
        D: DndGrabHandler,
        <D as SeatHandler>::PointerFocus: DndFocus<D>,
        <D as SeatHandler>::TouchFocus: DndFocus<D>,
        D: 'static,
    {
        let id = XwmId(xwm_id::next());
        let span = debug_span!("xwayland_wm", id = id.0);
        let _guard = span.enter();

        // Create an X11 connection. XWayland only uses screen 0.
        let screen = 0;
        let stream = DefaultStream::from_unix_stream(connection)?.0;
        let conn = RustConnection::connect_to_stream(stream, screen)?;
        let atoms = Atoms::new(&conn)?.reply()?;
        let screen = conn.setup().roots[0].clone();
        let randr_primary = conn.randr_get_output_primary(screen.root)?.reply()?.output;

        {
            let font = FontWrapper::open_font(&conn, "cursor".as_bytes())?;
            let cursor = CursorWrapper::create_glyph_cursor(
                &conn,
                font.font(),
                font.font(),
                68,
                69,
                0,
                0,
                0,
                u16::MAX,
                u16::MAX,
                u16::MAX,
            )?;

            // Actually become the WM by redirecting some operations
            conn.change_window_attributes(
                screen.root,
                &ChangeWindowAttributesAux::default()
                    .event_mask(
                        EventMask::SUBSTRUCTURE_REDIRECT
                            | EventMask::SUBSTRUCTURE_NOTIFY
                            | EventMask::PROPERTY_CHANGE
                            | EventMask::FOCUS_CHANGE,
                    )
                    // and also set a default root cursor in case downstream doesn't
                    .cursor(cursor.cursor()),
            )?;
            // Watch for primary output changes
            conn.randr_select_input(screen.root, NotifyMask::OUTPUT_CHANGE | NotifyMask::SCREEN_CHANGE)?;
        }

        let win = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            win,
            screen.root,
            // x, y, width, height, border width
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &Default::default(),
        )?;
        conn.set_selection_owner(win, atoms._NET_WM_CM_S0, x11rb::CURRENT_TIME)?;
        conn.composite_redirect_subwindows(screen.root, Redirect::MANUAL)?;

        // Set some EWMH properties
        conn.change_property32(
            PropMode::REPLACE,
            screen.root,
            atoms._NET_SUPPORTED,
            AtomEnum::ATOM,
            &[
                atoms._NET_WM_STATE,
                atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                atoms._NET_WM_STATE_MAXIMIZED_VERT,
                atoms._NET_WM_STATE_HIDDEN,
                atoms._NET_WM_STATE_FULLSCREEN,
                atoms._NET_WM_STATE_MODAL,
                atoms._NET_WM_STATE_FOCUSED,
                atoms._NET_WM_STATE_SKIP_TASKBAR,
                atoms._NET_WM_STATE_SKIP_PAGER,
                atoms._KDE_NET_WM_STATE_SKIP_SWITCHER,
                atoms._NET_WM_STATE_ABOVE,
                atoms._NET_WM_STATE_BELOW,
                atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                atoms._NET_ACTIVE_WINDOW,
                atoms._NET_WM_MOVERESIZE,
                atoms._NET_CLIENT_LIST,
                atoms._NET_CLIENT_LIST_STACKING,
                atoms._NET_WM_PING,
                atoms._NET_CLOSE_WINDOW,
                atoms._NET_WM_DESKTOP,
                atoms._NET_NUMBER_OF_DESKTOPS,
                atoms._NET_CURRENT_DESKTOP,
                atoms._NET_DESKTOP_NAMES,
                atoms._NET_DESKTOP_GEOMETRY,
                atoms._NET_DESKTOP_VIEWPORT,
                atoms._NET_WORKAREA,
                atoms._NET_WM_WINDOW_TYPE,
                atoms._NET_WM_WINDOW_TYPE_DOCK,
                atoms._NET_WM_WINDOW_TYPE_DESKTOP,
                atoms._NET_WM_WINDOW_TYPE_SPLASH,
                atoms._NET_WM_WINDOW_TYPE_NOTIFICATION,
                atoms._NET_WM_STRUT,
                atoms._NET_WM_STRUT_PARTIAL,
                // GTK 3 draws its windows' shadows on X11 only when
                // these are listed.
                atoms._GTK_FRAME_EXTENTS,
                atoms._NET_FRAME_EXTENTS,
            ],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            screen.root,
            atoms._NET_CLIENT_LIST,
            AtomEnum::WINDOW,
            &[],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            screen.root,
            atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW,
            &[],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            screen.root,
            atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW,
            &[0],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            screen.root,
            atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
            &[win],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
            &[win],
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            "Smithay X WM".as_bytes(),
        )?;
        debug!(window = win, "Created WM Window");

        let conn = Arc::new(conn);
        let xsettings = XSettings::new(&conn, screen.root_depth, screen.root, &atoms)?;
        conn.flush()?;

        let source = X11Source::new(Arc::clone(&conn), win, atoms._SMITHAY_CLOSE_CONNECTION);

        let client_data = client.get_data::<XWaylandClientData>().unwrap();
        let client_scale = client_data.compositor_state.clone_client_scale();

        // We need this for the commit hook.
        client_data.user_data().insert_if_missing(|| id);

        let _xfixes_data = conn
            .query_extension(x11rb::protocol::xfixes::X11_EXTENSION_NAME.as_bytes())?
            .reply_unchecked()?
            .ok_or(ConnectionError::UnsupportedExtension)?;
        if !_xfixes_data.present {
            return Err(ConnectionError::UnsupportedExtension.into());
        }
        conn.xfixes_query_version(1, 0)?.reply_unchecked()?; // we just need version 1 for clipboard monitoring

        let clipboard = XWmSelection::new(&conn, &screen, &atoms, atoms.CLIPBOARD)?;
        let primary = XWmSelection::new(&conn, &screen, &atoms, atoms.PRIMARY)?;
        let dnd = XWmDnd::new(&conn, &screen, &atoms)?;

        // Tell XWayland that we are the WM by acquiring the WM_S0 selection. No X11 clients are accepted before this,
        // so it comes last: one that waited (see `X11Display`) finds everything in place, and one that manages the
        // XSETTINGS takes them over from us and not the other way around.
        conn.set_selection_owner(win, atoms.WM_S0, x11rb::CURRENT_TIME)?;
        conn.flush()?;
        let wm_window = OwnedX11Window::new(win, &conn);

        drop(_guard);
        let wm = Self {
            id,
            conn,
            client_scale,
            screen,
            atoms,
            xsettings,
            randr_primary,
            wm_window,
            _xfixes_data,
            clipboard,
            primary,
            dnd,
            unpaired_surfaces: Default::default(),
            sequences_to_ignore: Default::default(),
            colormaps: Default::default(),
            windows: Vec::new(),
            client_list: Vec::new(),
            client_list_stacking: Vec::new(),
            desktops: None,
            active_window: None,
            span,
        };

        let event_handle = handle.clone();
        let dh = dh.clone();
        handle.insert_source(source, move |event, _, data| match event {
            calloop::channel::Event::Msg(event) => {
                if let Err(err) = handle_event(&event_handle, &dh, data, id, event) {
                    // Its window is gone by now: its DestroyNotify is on the way.
                    let gone = matches!(
                        err.downcast_ref(),
                        Some(ReplyError::X11Error(e))
                            if matches!(e.error_kind, ErrorKind::Window | ErrorKind::Drawable)
                    );
                    if gone {
                        debug!(id = id.0, err = ?err, "X11 event of a window that is gone");
                    } else {
                        warn!(id = id.0, err = ?err, "Failed to handle X11 event");
                    }
                }
            }
            calloop::channel::Event::Closed => {
                data.disconnected(id);
            }
        })?;
        Ok(wm)
    }

    /// Id of this X11 WM
    pub fn id(&self) -> XwmId {
        self.id
    }

    /// Restacks an override-redirect window, which the WM's own stacking
    /// order leaves out: next to `sibling` as `mode` says, or above or
    /// below every window without one.
    pub fn restack_override_redirect(
        &self,
        window: &X11Surface,
        sibling: Option<&X11Surface>,
        mode: StackMode,
    ) -> Result<(), ConnectionError> {
        let id = |s: &X11Surface| s.mapped_window_id().unwrap_or_else(|| s.window_id());
        let mut aux = ConfigureWindowAux::new().stack_mode(mode);
        aux.sibling = sibling.map(id);
        self.conn.configure_window(id(window), &aux)?;
        self.conn.flush()
    }

    /// Raises a window in the internal X11 state
    ///
    /// Needs to be called to match raising of windows inside the compositor to keep the stacking order
    /// in sync with the compositor to avoid erroneous behavior.
    pub fn raise_window<'a, W: X11Relatable + 'a>(&mut self, window: &'a W) -> Result<(), ConnectionError> {
        if let Some(elem) = self.windows.iter().find(|s| window.is_window(s)) {
            if self.client_list_stacking.last() == Some(&elem.window_id()) {
                return Ok(());
            }

            let _guard = scopeguard::guard((), |_| {
                let _ = self.conn.ungrab_server();
                let _ = self.conn.flush();
            });
            self.conn.grab_server()?;
            self.conn.configure_window(
                elem.mapped_window_id().unwrap_or_else(|| elem.window_id()),
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?;
            self.client_list_stacking.retain(|e| *e != elem.window_id());
            self.client_list_stacking.push(elem.window_id());
            self.conn.change_property32(
                PropMode::REPLACE,
                self.screen.root,
                self.atoms._NET_CLIENT_LIST_STACKING,
                AtomEnum::WINDOW,
                &self.client_list_stacking,
            )?;
        }
        Ok(())
    }

    fn update_stacking_order_impl<'a, W: X11Relatable + 'a>(
        &mut self,
        order: impl Iterator<Item = &'a W>,
        direction: StackingDirection,
    ) -> Result<(), ConnectionError> {
        let _guard = scopeguard::guard((), |_| {
            let _ = self.conn.ungrab_server();
            let _ = self.conn.flush();
        });
        self.conn.grab_server()?;

        let mut last_pos = None;
        let mut changed = false;

        for relatable in order {
            let stacking_ordered_elems: Vec<&X11Surface> = self
                .client_list_stacking
                .iter()
                .filter_map(|w| self.windows.iter().find(|s| s.window_id() == *w))
                .collect();
            let pos = stacking_ordered_elems.iter().position(|w| relatable.is_window(w));
            if let (Some(pos), Some(last_pos)) = (pos, last_pos) {
                if direction.pos_comparator(pos, last_pos) {
                    let sibling = stacking_ordered_elems[last_pos];
                    let sibling_id = self.client_list_stacking[last_pos];
                    let elem = stacking_ordered_elems[pos];
                    let elem_id = self.client_list_stacking.remove(pos);
                    self.conn.configure_window(
                        elem.mapped_window_id().unwrap_or(elem_id),
                        &ConfigureWindowAux::new()
                            .sibling(sibling.mapped_window_id().unwrap_or(sibling_id))
                            .stack_mode(direction.stack_mode()),
                    )?;
                    self.client_list_stacking.insert(last_pos, elem_id);
                    changed = true;
                    continue;
                }
            }

            if pos.is_some() {
                last_pos = pos;
            }
        }

        if changed {
            self.conn.change_property32(
                PropMode::REPLACE,
                self.screen.root,
                self.atoms._NET_CLIENT_LIST_STACKING,
                AtomEnum::WINDOW,
                &self.client_list_stacking,
            )?;
        }
        Ok(())
    }

    /// Updates the stacking order by matching provided windows downwards.
    ///
    /// This function reorders provided x11 windows in such a way,
    /// that windows inside the internal X11 stack follow the provided `order`
    /// without moving other windows around as much as possible. The internal stack
    /// stores windows bottom -> top, so order here is also bottom -> top.
    ///
    /// Window IDs unknown to this XWM will be ignored.
    /// The first window in `order` found will not be moved.
    ///
    /// If a window is encountered in `order` that is stacked below the first window,
    /// it will be moved to be directly above the previous window in `order`.
    /// E.g. Windows `C -> A -> B -> E` given in order with an internal stack of `D -> A -> B -> C`,
    /// will be reordered as `D -> C -> A -> B`. First `A` is moved to be directly
    /// above `C`, then `B`is moved to be directly above `A`.
    ///
    /// Windows in the internal stack, that are not present in `order`
    /// will be skipped over in the process.
    ///
    /// So if windows `A -> C` are given in order and the internal stack is `A -> B -> C`,
    /// no reordering will occur.
    ///
    /// See [`X11Wm::update_stacking_order_upwards`] for a variant of this algorithm,
    /// which works from the bottom up or [`X11Wm::raise_window`] for an easier but
    /// much more limited way to reorder.
    pub fn update_stacking_order_downwards<'a, W: X11Relatable + 'a>(
        &mut self,
        order: impl Iterator<Item = &'a W>,
    ) -> Result<(), ConnectionError> {
        self.update_stacking_order_impl(order, StackingDirection::Downwards)
    }

    /// Updates the stacking order by moving provided windows upwards.
    ///
    /// This function reorders provided x11 windows in such a way,
    /// that windows inside the internal X11 stack follow the provided `order`
    /// in reverse without moving other windows around as much as possible. The
    /// internal stack stores windows bottom -> top, so due to the reversal, order
    /// here is top -> bottom.
    ///
    /// Window IDs unknown to this XWM will be ignored.
    /// The first window in `order` found will not be moved.
    ///
    /// If a window is encountered in `order` that is stacked above the first window,
    /// it will be moved to be directly below the previous window in `order`.
    /// E.g. Windows C -> A -> B given in order with an internal stack of `D -> A -> B -> C`,
    /// will be reordered as `D -> B -> A -> C`. `A` is below `C`, so it isn't moved,
    /// then `B` is moved to be directly below `A`.
    ///
    /// Windows in the internal stack, that are not present in `order`
    /// will be skipped over in the process.
    ///
    /// So if windows `A -> C` are given in order and the internal stack is `C -> B -> A`,
    /// no reordering will occur.
    ///  
    /// See [`X11Wm::update_stacking_order_downwards`] for a variant of this algorithm,
    /// which works from the top down or [`X11Wm::raise_window`] for an easier but
    /// much more limited way to reorder.
    pub fn update_stacking_order_upwards<'a, W: X11Relatable + 'a>(
        &mut self,
        order: impl Iterator<Item = &'a W>,
    ) -> Result<(), ConnectionError> {
        self.update_stacking_order_impl(order, StackingDirection::Upwards)
    }

    /// A new record for `window`, a child of the root, with its geometry and
    /// properties as they are now; added to `windows`.
    fn track_window(
        &mut self,
        window: X11Window,
        override_redirect: bool,
    ) -> Result<X11Surface, Box<dyn std::error::Error>> {
        let geo = self.conn.get_geometry(window)?.reply()?;
        let geometry = Rectangle::<i32, Client>::new(
            (geo.x as i32, geo.y as i32).into(),
            (geo.width as i32, geo.height as i32).into(),
        )
        .to_logical(self.client_scale.load(Ordering::Acquire) as i32);
        let surface = X11Surface::new(
            Some(self),
            window,
            override_redirect,
            Arc::downgrade(&self.conn),
            self.atoms,
            geometry,
            self.dnd.xdnd_active.clone(),
        );
        surface.update_properties()?;
        self.windows.push(surface.clone());
        Ok(surface)
    }

    /// Takes the records of `window` out of the books: its window is gone,
    /// or left the root for a window of its client's, without a
    /// DestroyNotify the WM would see. A frame still standing is destroyed
    /// and the window leaves the client lists. Returns the records, each
    /// with whether it was mapped, for [`bury`].
    fn forget_window_id(&mut self, window: X11Window) -> Result<Vec<(X11Surface, bool)>, ConnectionError> {
        let mut gone = Vec::new();
        while let Some(pos) = self.windows.iter().position(|s| s.window_id() == window) {
            gone.push(self.windows.remove(pos));
        }
        if gone.is_empty() {
            return Ok(Vec::new());
        }
        if self.client_list.contains(&window) || self.client_list_stacking.contains(&window) {
            self.client_list.retain(|w| *w != window);
            self.client_list_stacking.retain(|w| *w != window);
            let root = self.screen.root;
            let wins = AtomEnum::WINDOW;
            let list = self.atoms._NET_CLIENT_LIST;
            self.conn.change_property32(PropMode::REPLACE, root, list, wins, &self.client_list)?;
            let list = self.atoms._NET_CLIENT_LIST_STACKING;
            let stacking = &self.client_list_stacking;
            self.conn.change_property32(PropMode::REPLACE, root, list, wins, stacking)?;
        }
        let mut records = Vec::with_capacity(gone.len());
        for surface in gone {
            let mut state = surface.state.lock().unwrap();
            let mapped = state.mapped_onto.is_some() || state.wl_surface.is_some();
            if let Some(frame) = state.mapped_onto.take() {
                self.conn.destroy_window(frame)?;
            }
            drop(state);
            records.push((surface, mapped));
        }
        debug!(window, records = records.len(), "forgot an X11 window the WM saw no DestroyNotify for");
        Ok(records)
    }

    /// Reports the active window on the root window (`_NET_ACTIVE_WINDOW`):
    /// `None` while no X11 window is active (a Wayland window may be).
    /// Only the compositor writes the property; written when it changes.
    pub fn set_active_window(&mut self, window: Option<&X11Surface>) -> Result<(), ConnectionError> {
        let id = window.map(X11Surface::window_id);
        if self.active_window == id {
            return Ok(());
        }
        self.active_window = id;
        self.conn.change_property32(
            PropMode::REPLACE,
            self.screen.root,
            self.atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW,
            &[id.unwrap_or(x11rb::NONE)],
        )?;
        self.conn.flush()
    }

    /// Reports the virtual desktops and the work area on the root window
    /// (written when they change), in client coordinates.
    pub fn set_desktops(&mut self, desktops: &Desktops) -> Result<(), ConnectionError> {
        if self.desktops.as_ref() == Some(desktops) {
            return Ok(());
        }
        let scale = self.client_scale.load(Ordering::Acquire);
        let count = desktops.names.len().max(1) as u32;
        let size = desktops.geometry.to_f64().to_client(scale).to_i32_round::<i32>();
        let area: Rectangle<i32, Client> = desktops.work_area.to_client_precise_round(scale);
        let mut names = Vec::new();
        for name in &desktops.names {
            names.extend_from_slice(name.as_bytes());
            names.push(0);
        }
        let viewports = vec![0u32; 2 * count as usize];
        let areas: Vec<u32> = (0..count)
            .flat_map(|_| {
                [
                    area.loc.x as u32,
                    area.loc.y as u32,
                    area.size.w.max(0) as u32,
                    area.size.h.max(0) as u32,
                ]
            })
            .collect();
        let root = self.screen.root;
        let a = &self.atoms;
        let conn = &self.conn;
        conn.change_property32(PropMode::REPLACE, root, a._NET_NUMBER_OF_DESKTOPS, AtomEnum::CARDINAL, &[count])?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            a._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL,
            &[desktops.current.min(count - 1)],
        )?;
        conn.change_property8(PropMode::REPLACE, root, a._NET_DESKTOP_NAMES, a.UTF8_STRING, &names)?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            a._NET_DESKTOP_GEOMETRY,
            AtomEnum::CARDINAL,
            &[size.w.max(0) as u32, size.h.max(0) as u32],
        )?;
        conn.change_property32(PropMode::REPLACE, root, a._NET_DESKTOP_VIEWPORT, AtomEnum::CARDINAL, &viewports)?;
        conn.change_property32(PropMode::REPLACE, root, a._NET_WORKAREA, AtomEnum::CARDINAL, &areas)?;
        conn.flush()?;
        self.desktops = Some(desktops.clone());
        Ok(())
    }

    /// Set the default cursor used by X clients.
    ///
    /// `pixels` is expected to be in `rgba`-format with each channel encoded as an u8.
    ///
    /// This function will panic, if `pixels` is not at least `size.w * size.h * 4` long.
    pub fn set_cursor(
        &mut self,
        pixels: &[u8],
        size: Size<u16, Logical>,
        hotspot: Point<u16, Logical>,
    ) -> Result<(), ReplyOrIdError> {
        assert!(pixels.len() >= size.w as usize * size.h as usize * 4usize);
        let pixmap = PixmapWrapper::create_pixmap(&*self.conn, 32, self.screen.root, size.w, size.h)?;
        let Some(render_format) = self
            .conn
            .render_query_pict_formats()?
            .reply_unchecked()?
            .unwrap_or_default()
            .formats
            .into_iter()
            .filter(|f| f.depth == 32)
            .map(|f| f.id)
            .next()
        else {
            return Err(ReplyOrIdError::ConnectionError(ConnectionError::UnknownError));
            // TODO proper error type
        };
        let picture = PictureWrapper::create_picture(
            &*self.conn,
            pixmap.pixmap(),
            render_format,
            &CreatePictureAux::new(),
        )?;
        {
            let gc = GcontextWrapper::create_gc(&*self.conn, pixmap.pixmap(), &CreateGCAux::new())?;
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                pixmap.pixmap(),
                gc.gcontext(),
                size.w,
                size.h,
                0,
                0,
                0,
                32,
                pixels,
            )?;
        }
        let cursor = self.conn.generate_id()?;
        self.conn
            .render_create_cursor(cursor, picture.picture(), hotspot.x, hotspot.y)?;
        self.conn
            .change_window_attributes(self.screen.root, &ChangeWindowAttributesAux::new().cursor(cursor))?;
        let _ = self.conn.free_cursor(cursor);
        Ok(())
    }

    /// Notify Xwayland of a new selection.
    ///
    /// `mime_types` being `None` indicate there is no active selection anymore.
    pub fn new_selection(
        &mut self,
        selection: SelectionTarget,
        mime_types: Option<Vec<String>>,
    ) -> Result<(), ReplyOrIdError> {
        let selection = match selection {
            SelectionTarget::Clipboard => &mut self.clipboard,
            SelectionTarget::Primary => &mut self.primary,
        };

        if let Some(mime_types) = mime_types {
            selection.mime_types = mime_types;
            self.conn
                .set_selection_owner(*selection.window, selection.atom, x11rb::CURRENT_TIME)?;
        } else if selection.owner == *selection.window {
            selection.mime_types = Vec::new();
            self.conn
                .set_selection_owner(x11rb::NONE, selection.atom, selection.timestamp)?;
        }

        Ok(())
    }

    /// Request to transfer the active `selection` for the provided `mime_type` to the provided file descriptor.
    pub fn send_selection(
        &mut self,
        selection_type: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) -> Result<(), SelectionError> {
        let selection = match selection_type {
            SelectionTarget::Clipboard => &mut self.clipboard,
            SelectionTarget::Primary => &mut self.primary,
        };

        info!(
            selection = ?selection_type,
            ?mime_type,
            "Send request from XWayland",
        );

        let atom = match selection::advertised(&selection.targets, &mime_type) {
            Some(atom) => atom,
            None => atom_from_mime(&mime_type, &self.conn, &self.atoms)?
                .ok_or(SelectionError::UnableToDetermineAtom)?,
        };

        debug!("Mime-type {:?} / Atom {:?}", mime_type, atom);

        if let Err(err) = rustix::fs::fcntl_setfl(&fd, OFlags::WRONLY | OFlags::NONBLOCK) {
            warn!(?err, "Failed to restrict wl file descriptor");
        }

        let incoming_window = self.conn.generate_id()?;
        self.conn.create_window(
            self.screen.root_depth,
            incoming_window,
            self.screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            self.screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        self.conn.convert_selection(
            incoming_window,
            selection.atom,
            atom,
            self.atoms._WL_SELECTION,
            x11rb::CURRENT_TIME,
        )?;
        self.conn.flush()?;

        selection.pending_transfers.lock().unwrap().insert(
            incoming_window,
            (OwnedX11Window::new(incoming_window, &self.conn), fd),
        );
        Ok(())
    }

    /// Updates XSETTINGS with the newly provided name/value-pairs.
    pub fn set_xsettings(
        &mut self,
        settings: impl Iterator<Item = (String, Value)>,
    ) -> Result<(), SettingsError> {
        for (name, value) in settings {
            self.xsettings
                .set(name.clone(), value)
                .map_err(move |error| SettingsError::NameError { name, error })?;
        }

        self.xsettings.update(&self.conn)?;

        Ok(())
    }

    /// Gets the current primary output as advertised by xrandr
    pub fn get_randr_primary_output(&self) -> Result<Option<String>, ReplyError> {
        let current_primary = self
            .conn
            .randr_get_output_primary(self.screen.root)?
            .reply()?
            .output;
        if current_primary == x11rb::NONE {
            return Ok(None);
        }

        let res = self
            .conn
            .randr_get_screen_resources_current(self.screen.root)?
            .reply()?;
        let info = self
            .conn
            .randr_get_output_info(current_primary, res.config_timestamp)?
            .reply()?;
        Ok(Some(
            std::str::from_utf8(&info.name)
                .expect("X11 protocol violation, output name not utf-8")
                .to_string(),
        ))
    }

    /// Updates the primary output as advertised by xrandr
    pub fn set_randr_primary_output(&mut self, output: Option<&Output>) -> Result<(), PrimaryOutputError> {
        let current_primary = self
            .conn
            .randr_get_output_primary(self.screen.root)?
            .reply()?
            .output;
        let Some(output) = output else {
            if current_primary != x11rb::NONE {
                let cookie = self
                    .conn
                    .randr_set_output_primary(self.screen.root, x11rb::NONE)?;
                self.sequences_to_ignore
                    .push(Reverse(cookie.sequence_number() as u16));
            }
            return Ok(());
        };

        let res = self
            .conn
            .randr_get_screen_resources_current(self.screen.root)?
            .reply()?;
        for output_xid in res.outputs {
            let info = self
                .conn
                .randr_get_output_info(output_xid, res.config_timestamp)?
                .reply()?;
            let name =
                std::str::from_utf8(&info.name).expect("X11 protocol violation, output name not utf-8");
            if name == output.name() {
                // we got our output
                if output_xid != current_primary {
                    let cookie = self.conn.randr_set_output_primary(self.screen.root, output_xid)?;
                    self.sequences_to_ignore
                        .push(Reverse(cookie.sequence_number() as u16));
                    return Ok(());
                }
            }
        }

        Err(PrimaryOutputError::OutputUnknown)
    }

    fn colormap_for_visual(&self, visual: Visualid) -> Result<Colormap, ReplyOrIdError> {
        // Edition 2021 keeps an `if let` scrutinee's borrow for the `else`.
        let cached = self.colormaps.borrow().get(&visual).copied();
        if let Some(colormap) = cached {
            Ok(colormap)
        } else {
            let colormap = self.conn.generate_id()?;
            self.conn
                .create_colormap(ColormapAlloc::NONE, colormap, self.screen.root, visual)?
                .check()?;
            self.colormaps.borrow_mut().insert(visual, colormap);
            Ok(colormap)
        }
    }
}

fn handle_event<D>(
    loop_handle: &LoopHandle<'_, D>,
    dh: &DisplayHandle,
    state: &mut D,
    xwm_id: XwmId,
    event: Event,
) -> Result<(), Box<dyn std::error::Error>>
where
    D: XwmHandler,
    D: xwayland_shell::XWaylandShellHandler,
    D: SeatHandler,
    D: DndGrabHandler,
    <D as SeatHandler>::PointerFocus: DndFocus<D>,
    <D as SeatHandler>::TouchFocus: DndFocus<D>,
    D: 'static,
{
    let Some(xwm) = state.xwm_state(xwm_id) else {
        return Ok(());
    };
    let _guard = xwm.span.enter();
    let conn = xwm.conn.clone();

    let mut should_ignore = false;
    if let Some(seqno) = event.wire_sequence_number() {
        // Check sequences_to_ignore and remove entries with old (=smaller) numbers.
        while let Some(&Reverse(to_ignore)) = xwm.sequences_to_ignore.peek() {
            // Sequence numbers can wrap around, so we cannot simply check for
            // "to_ignore <= seqno". This is equivalent to "to_ignore - seqno <= 0", which is what we
            // check instead. Since sequence numbers are unsigned, we need a trick: We decide
            // that values from [MAX/2, MAX] count as "<= 0" and the rest doesn't.
            if to_ignore.wrapping_sub(seqno) <= u16::MAX / 2 {
                // If the two sequence numbers are equal, this event should be ignored.
                should_ignore = to_ignore == seqno;
                break;
            }
            xwm.sequences_to_ignore.pop();
        }
    }

    trace!(
        event = ?event,
        should_ignore = should_ignore,
        "Got X11 event",
    );
    if should_ignore {
        return Ok(());
    }

    match event {
        Event::CreateNotify(n) => {
            if n.window == *xwm.wm_window
                || n.window == *xwm.xsettings.window
                || xwm.clipboard.has_window(&n.window)
                || xwm.primary.has_window(&n.window)
                || xwm.dnd.has_window(&n.window)
            {
                return Ok(());
            }

            xwm.conn.change_window_attributes(
                n.window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?;
            xwm.conn.flush()?;

            if xwm.windows.iter().any(|s| s.mapped_window_id() == Some(n.window)) {
                return Ok(());
            }

            // An X server never has two live windows with one id, so a
            // record of this id is of a window that is gone, one whose
            // DestroyNotify the WM never saw. It goes before the new record,
            // or every lookup by id would find it in place of the new window.
            drop(_guard);
            let span = xwm.span.clone();
            let guard = span.enter();
            let stale = xwm.forget_window_id(n.window)?;
            let surface = xwm.track_window(n.window, n.override_redirect)?;

            drop(guard);
            bury(state, xwm_id, stale);
            if n.override_redirect {
                state.new_override_redirect_window(xwm_id, surface);
            } else {
                state.new_window(xwm_id, surface);
            }
        }
        // A client moves one of the root's children into a window of its
        // own (Tk does it with every toplevel, into its wrapper; XEmbed
        // with tray icons and plugs), or moves one back to the root. The WM
        // hears of the root's children and its frames' only, so a window
        // that left them would be destroyed out of its sight, and its record
        // would stand for the next window that gets its id. A window that
        // left goes from the books as if destroyed; one that came back is
        // tracked as if created, as Weston's WM does.
        Event::ReparentNotify(n) => {
            if n.parent == xwm.screen.root {
                let ours = n.window == *xwm.wm_window
                    || n.window == *xwm.xsettings.window
                    || xwm.clipboard.has_window(&n.window)
                    || xwm.primary.has_window(&n.window)
                    || xwm.dnd.has_window(&n.window)
                    || xwm
                        .windows
                        .iter()
                        .any(|s| s.window_id() == n.window || s.mapped_window_id() == Some(n.window));
                if ours {
                    // Known already: the WM's own reparent of a window it
                    // unmapped (the event comes once from the frame and
                    // once from the root).
                    return Ok(());
                }
                xwm.conn.change_window_attributes(
                    n.window,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )?;
                drop(_guard);
                let span = xwm.span.clone();
                let guard = span.enter();
                let surface = xwm.track_window(n.window, n.override_redirect)?;
                drop(guard);
                if n.override_redirect {
                    state.new_override_redirect_window(xwm_id, surface);
                } else {
                    state.new_window(xwm_id, surface);
                }
            } else if !xwm.windows.iter().any(|s| s.mapped_window_id() == Some(n.parent)) {
                // Not into one of the WM's frames: out of its sight.
                drop(_guard);
                let span = xwm.span.clone();
                let guard = span.enter();
                let gone = xwm.forget_window_id(n.window)?;
                drop(guard);
                bury(state, xwm_id, gone);
            }
        }
        Event::MapRequest(r) => {
            if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == r.window).cloned() {
                if surface.state.lock().unwrap().mapped_onto.is_none() {
                    // we reparent windows, because a lot of stuff expects, that we do
                    let geo_cookie = conn.get_geometry(r.window)?;
                    let attrs_cookie = conn.get_window_attributes(r.window)?;
                    let geo = geo_cookie.reply()?;
                    let attrs = attrs_cookie.reply()?;
                    let colormap = xwm.colormap_for_visual(attrs.visual)?;

                    let win = r.window;
                    let frame_win = conn.generate_id()?;
                    let win_aux = CreateWindowAux::new()
                        .event_mask(
                            EventMask::SUBSTRUCTURE_NOTIFY
                                | EventMask::SUBSTRUCTURE_REDIRECT
                                | EventMask::PROPERTY_CHANGE,
                        )
                        .colormap(colormap)
                        .background_pixmap(x11rb::NONE)
                        .border_pixel(0);

                    {
                        let _guard = scopeguard::guard((), |_| {
                            let _ = conn.ungrab_server();
                        });

                        conn.grab_server()?;
                        let cookie1 = conn.create_window(
                            geo.depth,
                            frame_win,
                            xwm.screen.root,
                            geo.x,
                            geo.y,
                            geo.width,
                            geo.height,
                            0,
                            WindowClass::INPUT_OUTPUT,
                            attrs.visual,
                            &win_aux,
                        )?;
                        let cookie2 = conn.reparent_window(win, frame_win, 0, 0)?;
                        conn.map_window(win)?;

                        // Ignore all events caused by reparent_window(). All those events have the sequence number
                        // of the reparent_window() request, thus remember its sequence number. The
                        // grab_server()/ungrab_server() is done so that the server does not handle other clients
                        // in-between, which could cause other events to get the same sequence number.
                        xwm.sequences_to_ignore
                            .push(Reverse(cookie1.sequence_number() as u16));
                        xwm.sequences_to_ignore
                            .push(Reverse(cookie2.sequence_number() as u16));
                    }

                    surface.state.lock().unwrap().mapped_onto = Some(frame_win);

                    // A MapRequest can only happen when an X11 window does not have the
                    // override-redirect flag set. It's possible for a window to be created as
                    // override-redirect and later set the flag to false before mapping.
                    // In that case, we set the X11Surface's override-redirect state to false here
                    // to prevent `set_mapped` and `configure` from failing.
                    surface.state.lock().unwrap().override_redirect = false;

                    // The skip states a client sets on its window before
                    // mapping it (EWMH: the WM reads `_NET_WM_STATE` then).
                    // The other states stay the WM's to grant.
                    let initial = conn
                        .get_property(false, win, xwm.atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 1024)?
                        .reply_unchecked()?;
                    let states = initial.as_ref().and_then(|r| r.value32());
                    surface.set_initial_skip_states(states.into_iter().flatten());
                    // `_NET_WM_STATE_MODAL` is the client's to set (EWMH),
                    // before mapping: a modal dialog (`X11Surface::is_popup`).
                    let modal = initial.as_ref().and_then(|r| r.value32());
                    surface.set_initial_modal(modal.into_iter().flatten());

                    // Its focus changes (`XwmHandler::focus_in`).
                    conn.change_window_attributes(
                        win,
                        &ChangeWindowAttributesAux::new()
                            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE),
                    )?;

                    // The client's shapes onto the frame (`ShapeNotify`).
                    if let Err(err) = surface.select_shape() {
                        warn!(window = ?win, ?err, "Failed to follow the window's shape");
                    }

                    drop(_guard);
                    state.map_window_request(xwm_id, surface);
                }
            }
        }
        Event::MapNotify(n) => {
            trace!(window = ?n.window, "mapped X11 Window");
            if let Some(surface) = xwm
                .windows
                .iter()
                .find(|x|
                      // don't include the reparenting windows
                      (x.window_id() == n.window && n.override_redirect) ||
                      x.mapped_window_id() == Some(n.window))
                .cloned()
            {
                // Client may have changed override-redirect flag since window creation
                surface.state.lock().unwrap().override_redirect = n.override_redirect;

                if n.override_redirect {
                    // Its bounding shape, for the compositor to clip to;
                    // Xwayland forwards its input shape itself.
                    if let Err(err) = surface.select_shape() {
                        warn!(window = ?n.window, ?err, "Failed to follow the window's shape");
                    }
                    drop(_guard);
                    state.mapped_override_redirect_window(xwm_id, surface);
                } else {
                    xwm.client_list.push(surface.window_id());
                    xwm.client_list_stacking.push(surface.window_id());
                    conn.change_property32(
                        PropMode::APPEND,
                        xwm.screen.root,
                        xwm.atoms._NET_CLIENT_LIST,
                        AtomEnum::WINDOW,
                        &[surface.window_id()],
                    )?;
                    conn.change_property32(
                        PropMode::APPEND,
                        xwm.screen.root,
                        xwm.atoms._NET_CLIENT_LIST_STACKING,
                        AtomEnum::WINDOW,
                        &[surface.window_id()],
                    )?;
                    drop(_guard);
                    state.map_window_notify(xwm_id, surface);
                }
            }
        }
        Event::ConfigureRequest(r) => {
            if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == r.window).cloned() {
                drop(_guard);

                let client_scale = xwm.client_scale.load(Ordering::Acquire);

                // Pass the request to downstream to decide
                state.configure_request(
                    xwm_id,
                    surface.clone(),
                    if u16::from(r.value_mask) & u16::from(ConfigWindow::X) != 0 {
                        Some(((r.x as f64) / client_scale).round() as i32)
                    } else {
                        None
                    },
                    if u16::from(r.value_mask) & u16::from(ConfigWindow::Y) != 0 {
                        Some(((r.y as f64) / client_scale).round() as i32)
                    } else {
                        None
                    },
                    if u16::from(r.value_mask) & u16::from(ConfigWindow::WIDTH) != 0 {
                        Some(((r.width as f64) / client_scale).round() as u32)
                    } else {
                        None
                    },
                    if u16::from(r.value_mask) & u16::from(ConfigWindow::HEIGHT) != 0 {
                        Some(((r.height as f64) / client_scale).round() as u32)
                    } else {
                        None
                    },
                    if u16::from(r.value_mask) & u16::from(ConfigWindow::STACK_MODE) != 0 {
                        match r.stack_mode {
                            StackMode::ABOVE => {
                                if u16::from(r.value_mask) & u16::from(ConfigWindow::SIBLING) != 0 {
                                    Some(Reorder::Above(r.sibling))
                                } else {
                                    Some(Reorder::Top)
                                }
                            }
                            StackMode::BELOW => {
                                if u16::from(r.value_mask) & u16::from(ConfigWindow::SIBLING) != 0 {
                                    Some(Reorder::Below(r.sibling))
                                } else {
                                    Some(Reorder::Bottom)
                                }
                            }
                            _ => None,
                        }
                    } else {
                        None
                    },
                );
                // Synthetic event
                surface.configure(None).map_err(|err| match err {
                    X11SurfaceError::Connection(err) => err,
                    X11SurfaceError::UnsupportedForOverrideRedirect => unreachable!(),
                })?;
            }
        }
        Event::ConfigureNotify(n) => {
            trace!(window = ?n, "configured X11 Window");

            let client_scale = xwm.client_scale.load(Ordering::Acquire);
            let geometry = Rectangle::<i32, Client>::new(
                (n.x as i32, n.y as i32).into(),
                (n.width as i32, n.height as i32).into(),
            )
            .to_f64()
            .to_logical(client_scale)
            .to_i32_round();

            if let Some(surface) = xwm
                .windows
                .iter()
                .find(|x| x.mapped_window_id() == Some(n.window))
                .cloned()
            {
                drop(_guard);
                state.configure_notify(
                    xwm_id,
                    surface,
                    geometry,
                    if n.above_sibling == x11rb::NONE {
                        None
                    } else {
                        Some(n.above_sibling)
                    },
                );
            } else if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == n.window).cloned() {
                if surface.is_override_redirect() {
                    surface.state.lock().unwrap().geometry = geometry;
                    drop(_guard);
                    state.configure_notify(
                        xwm_id,
                        surface,
                        geometry,
                        if n.above_sibling == x11rb::NONE {
                            None
                        } else {
                            Some(n.above_sibling)
                        },
                    );
                }
            }
        }
        Event::UnmapNotify(n) => {
            if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == n.window).cloned() {
                xwm.client_list.retain(|w| *w != surface.window_id());
                xwm.client_list_stacking.retain(|w| *w != surface.window_id());
                {
                    let _guard = scopeguard::guard((), |_| {
                        let _ = conn.ungrab_server();
                    });
                    conn.grab_server()?;
                    conn.change_property32(
                        PropMode::REPLACE,
                        xwm.screen.root,
                        xwm.atoms._NET_CLIENT_LIST,
                        AtomEnum::WINDOW,
                        &xwm.client_list,
                    )?;
                    conn.change_property32(
                        PropMode::REPLACE,
                        xwm.screen.root,
                        xwm.atoms._NET_CLIENT_LIST_STACKING,
                        AtomEnum::WINDOW,
                        &xwm.client_list_stacking,
                    )?;
                    if !surface.is_override_redirect() {
                        let mut state = surface.state.lock().unwrap();
                        conn.reparent_window(
                            n.window,
                            xwm.screen.root,
                            state.geometry.loc.x as i16,
                            state.geometry.loc.y as i16,
                        )?;
                        if let Some(frame) = state.mapped_onto.take() {
                            conn.destroy_window(frame)?;
                        }
                    }
                }
                drop(_guard);
                state.unmapped_window(xwm_id, surface.clone());
                {
                    let mut state = surface.state.lock().unwrap();
                    state.wl_surface = None;
                }
            }
        }
        Event::DestroyNotify(n) => {
            xwm.clipboard.window_destroyed(&n.window, loop_handle);
            xwm.primary.window_destroyed(&n.window, loop_handle);
            xwm.dnd.window_destroyed(&n.window, loop_handle);

            if let Some(pos) = xwm.windows.iter().position(|x| x.window_id() == n.window) {
                let surface = xwm.windows.remove(pos);
                surface.state.lock().unwrap().alive = false;
                drop(_guard);
                state.destroyed_window(xwm_id, surface);
            }
        }
        Event::XfixesSelectionNotify(n) => {
            let selection = match n.selection {
                x if x == xwm.atoms.CLIPBOARD => &mut xwm.clipboard,
                x if x == xwm.atoms.PRIMARY => &mut xwm.primary,
                x if x == xwm.atoms.XdndSelection => {
                    let id = xwm.id();
                    drop(_guard);
                    return XWmDnd::xfixes_selection_notify(dh, state, id, n).map_err(Into::into);
                }
                _ => return Ok(()),
            };

            selection.owner = n.owner;
            selection.targets.clear();
            if selection.owner == *selection.window {
                selection.timestamp = n.timestamp;
                return Ok(());
            }

            if n.owner == x11rb::NONE && selection.owner != *selection.window {
                // A real X clients selection went away, not our proxy
                let selection = selection.type_().unwrap();
                drop(_guard);
                state.cleared_selection(xwm_id, selection);
                return Ok(());
            }

            // Actually query the new selection, which will give us a SelectionNotify event
            selection.ask_targets(n.timestamp)?;
        }
        Event::SelectionNotify(n) => {
            let selection = match n.selection {
                x if x == xwm.atoms.CLIPBOARD => &mut xwm.clipboard,
                x if x == xwm.atoms.PRIMARY => &mut xwm.primary,
                x if x == xwm.atoms.XdndSelection => &mut xwm.dnd.selection,
                _ => return Ok(()),
            };

            match n.target {
                // An answer to an older TARGETS ask (or a refusal, which
                // names no property): another X11 owner has taken the
                // selection since, and its type list is the one to show (D4
                // in Caelum's proofs/X11Dnd.lean).
                x if x == xwm.atoms.TARGETS && n.property != selection.ask_property() => {
                    if n.property != x11rb::NONE {
                        conn.delete_property(*selection.window, n.property)?;
                    }
                }
                // The answer of an X11 owner a Wayland copy has replaced
                // since we asked (we own the selection now): taking it would
                // swap the Wayland selection for one whose owner is gone (D4).
                x if x == xwm.atoms.TARGETS
                    && conn.get_selection_owner(selection.atom)?.reply()?.owner == *selection.window =>
                {
                    conn.delete_property(*selection.window, n.property)?;
                }
                x if x == xwm.atoms.TARGETS => {
                    if let Some(prop) = conn
                        .get_property(
                            true,
                            *selection.window,
                            n.property,
                            AtomEnum::ANY,
                            0,
                            4096,
                        )?
                        .reply_unchecked()?
                    {
                        if prop.type_ == AtomEnum::ATOM.into() {
                            if let Some(values) = prop.value32() {
                                selection.targets = selection.names.mimes(&conn, &xwm.atoms, values)?;
                                let mime_types =
                                    selection.targets.iter().map(|(mime, _)| mime.clone()).collect();

                                if let Some(selection) = selection.type_() {
                                    drop(_guard);
                                    XwmHandler::new_selection(state, xwm_id, selection, mime_types);
                                }
                            }
                        }
                    }
                }
                x if x == AtomEnum::NONE.into() => {
                    // transfer failed
                    if let Some(transfer) = selection.incoming.remove(&n.requestor) {
                        transfer.destroy(loop_handle);
                    }
                }
                _ => {
                    let transfer = if let Some(transfer) = selection.incoming.get_mut(&n.requestor) {
                        transfer
                    } else {
                        // create incoming transfer
                        let Some((window, fd)) =
                            selection.pending_transfers.lock().unwrap().remove(&n.requestor)
                        else {
                            // no file descriptor for incoming transfer
                            warn!(
                                "No file descriptor for incoming transfer to {}. Dropping...",
                                n.requestor
                            );
                            return Ok(());
                        };

                        let loop_handle_clone = loop_handle.clone();
                        let incoming_window = *window;
                        let atom = n.selection;
                        let token = loop_handle
                            .insert_source(
                                Generic::new(fd, Interest::WRITE, Mode::Level),
                                move |_, fd, data| {
                                    let Some(xwm) = data.xwm_state(xwm_id) else {
                                        return Ok(PostAction::Remove);
                                    };
                                    let conn = &xwm.conn;
                                    let atoms = &xwm.atoms;
                                    let selection = match atom {
                                        x if x == xwm.atoms.CLIPBOARD => &mut xwm.clipboard,
                                        x if x == xwm.atoms.PRIMARY => &mut xwm.primary,
                                        x if x == xwm.atoms.XdndSelection => &mut xwm.dnd.selection,
                                        _ => unreachable!(),
                                    };
                                    if let Some(transfer) = selection.incoming.get_mut(&incoming_window) {
                                        match write_selection_callback(fd.as_fd(), conn, atoms, transfer) {
                                            Ok(IncomingAction::WaitForWritable) => {
                                                return Ok(PostAction::Continue)
                                            }
                                            Ok(IncomingAction::WaitForProperty) if !transfer.incr_done => {
                                                return Ok(PostAction::Disable)
                                            }
                                            Ok(_) | Err(_) => {
                                                selection
                                                    .incoming
                                                    .remove(&incoming_window)
                                                    .unwrap()
                                                    .destroy(&loop_handle_clone);
                                            }
                                        };
                                    }
                                    Ok(PostAction::Remove)
                                },
                            )
                            .map_err(|err| err.error)?;
                        loop_handle.disable(&token)?;

                        let transfer = IncomingTransfer {
                            token: Some(token),
                            window,
                            incr: false,
                            source_data: Vec::new(),
                            incr_done: false,
                        };
                        selection.incoming.insert(incoming_window, transfer);
                        selection.incoming.get_mut(&incoming_window).unwrap()
                    };

                    if let Some(prop) = conn
                        .get_property(
                            true,
                            *transfer.window,
                            xwm.atoms._WL_SELECTION,
                            AtomEnum::ANY,
                            0,
                            0x1fffffff,
                        )?
                        .reply_unchecked()?
                    {
                        let type_ = prop.type_;
                        transfer.read_selection_prop(prop);
                        if type_ == xwm.atoms.INCR {
                            transfer.incr = true;
                            return Ok(());
                        } else if let Some(token) = transfer.token.as_ref() {
                            let _ = loop_handle.enable(token);
                        } else {
                            selection.incoming.remove(&n.requestor);
                        }
                    }
                }
            }
        }
        Event::SelectionRequest(n) => {
            let selection_type = match n.selection {
                x if x == xwm.atoms.CLIPBOARD => xwm.clipboard.type_(),
                x if x == xwm.atoms.PRIMARY => xwm.primary.type_(),
                x if x == xwm.atoms.XdndSelection => xwm.dnd.selection.type_(),
                _ => {
                    warn!(
                        target = ?n.selection,
                        "Got SelectionRequest for unknown Target",
                    );
                    send_selection_notify_resp(&conn, &n, false)?;
                    return Ok(());
                }
            };

            // work around borrowing
            drop(_guard);
            let allow_access = selection_type
                .map(|type_| state.allow_selection_access(xwm_id, type_))
                .unwrap_or(true);

            let Some(xwm) = state.xwm_state(xwm_id) else {
                return Ok(());
            };
            let selection = match n.selection {
                x if x == xwm.atoms.CLIPBOARD => &mut xwm.clipboard,
                x if x == xwm.atoms.PRIMARY => &mut xwm.primary,
                x if x == xwm.atoms.XdndSelection => &mut xwm.dnd.selection,
                _ => unreachable!(),
            };

            let _guard = xwm.span.enter();
            if n.requestor == *selection.window {
                warn!("Got SelectionRequest from our own selection window.");
                send_selection_notify_resp(&conn, &n, false)?;
                return Ok(());
            }

            if selection.window != n.owner {
                if n.time != x11rb::CURRENT_TIME && n.time < selection.timestamp {
                    warn!(
                        got = n.time,
                        expected = selection.timestamp,
                        "Ignoring request with too old timestamp",
                    );
                    send_selection_notify_resp(&conn, &n, false)?;
                }

                // dont fail requests, when we are not the owner anymore
                return Ok(());
            }

            if allow_access {
                match n.target {
                    x if x == xwm.atoms.TARGETS => {
                        if selection.mime_types.is_empty() {
                            send_selection_notify_resp(&conn, &n, false)?;
                            return Ok(());
                        }

                        let mut targets = vec![xwm.atoms.TARGETS, xwm.atoms.TIMESTAMP];
                        let mimes = selection.mime_types.clone();
                        targets.extend(selection.names.atoms(&conn, &xwm.atoms, &mimes)?);
                        trace!(requstor = n.requestor, ?targets, "Sending TARGETS");
                        conn.change_property32(
                            PropMode::REPLACE,
                            n.requestor,
                            n.property,
                            AtomEnum::ATOM,
                            &targets,
                        )?;
                        send_selection_notify_resp(&conn, &n, true)?;
                    }
                    x if x == xwm.atoms.TIMESTAMP => {
                        trace!(
                            requestor = n.requestor,
                            timestamp = selection.timestamp,
                            "Sending TIMESTAMP",
                        );
                        conn.change_property32(
                            PropMode::REPLACE,
                            n.requestor,
                            n.property,
                            AtomEnum::INTEGER,
                            &[selection.timestamp],
                        )?;
                        send_selection_notify_resp(&conn, &n, true)?;
                    }
                    x if x == xwm.atoms.DELETE => {
                        send_selection_notify_resp(&conn, &n, true)?;
                    }
                    target => {
                        let Some(mime_type) = mime_from_atom(target, &conn, &xwm.atoms)? else {
                            debug!("Unable to determine mime type from atom: {}", target);
                            send_selection_notify_resp(&conn, &n, false)?;
                            return Ok(());
                        };

                        if !selection.mime_types.contains(&mime_type) {
                            warn!(mime_type, "Mime type requested by X client not offered",);
                            send_selection_notify_resp(&conn, &n, false)?;
                            return Ok(());
                        }

                        let (recv_fd, send_fd) = rustix::pipe::pipe_with(
                            rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK,
                        )
                        .map_err(|err| ConnectionError::IoError(std::io::Error::from(err)))?;

                        // It seems that if we ever try to reply to a selection request after
                        // another has been sent by the same requestor, the requestor never reads
                        // from it. It appears to only ever read from the latest, so purge stale
                        // transfers to prevent clipboard hangs.

                        if let Some(transfer) = selection.outgoing.remove(&n.requestor) {
                            debug!(
                                requestor = transfer.request.requestor,
                                "Destroying stale transfer",
                            );
                            if transfer.token.is_some() {
                                send_selection_notify_resp(&transfer.conn, &transfer.request, false)?;
                                transfer.destroy(loop_handle);
                            }
                        }

                        let requestor = n.requestor;
                        let atom = selection.atom;

                        let token = loop_handle.insert_source(
                            Generic::new(recv_fd, Interest::READ, Mode::Level),
                            move |_, fd, data| {
                                let Some(xwm) = data.xwm_state(xwm_id) else {
                                    return Ok(PostAction::Remove);
                                };
                                let selection = match atom {
                                    x if x == xwm.atoms.CLIPBOARD => &mut xwm.clipboard,
                                    x if x == xwm.atoms.PRIMARY => &mut xwm.primary,
                                    x if x == xwm.atoms.XdndSelection => &mut xwm.dnd.selection,
                                    _ => unreachable!(),
                                };

                                if let Some(transfer) = selection.outgoing.get_mut(&requestor) {
                                    match read_selection_callback(&xwm.conn, &xwm.atoms, fd.as_fd(), transfer)
                                    {
                                        Ok(OutgoingAction::WaitForReadable) => {
                                            return Ok(PostAction::Continue);
                                        } // transfer ongoing
                                        Ok(OutgoingAction::Done) => {
                                            let _ = transfer.token.take();
                                            selection.outgoing.remove(&requestor);
                                        }
                                        Err(err) => {
                                            warn!(?err, "Transfer aborted");
                                            let _ = transfer.token.take();
                                            selection.outgoing.remove(&requestor);
                                        }
                                        Ok(OutgoingAction::DoneReading) => {
                                            let _ = transfer.token.take();
                                            // Cleanup will happen on property delete for incremental transfers
                                        }
                                    };
                                }

                                Ok(PostAction::Remove)
                            },
                        );

                        let token = match token {
                            Ok(token) => token,
                            Err(err) => {
                                warn!(
                                    err = ?err.error,
                                    "Failed to initialize event loop source for clipboard transfer",

                                );
                                send_selection_notify_resp(&conn, &n, false)?;
                                return Ok(());
                            }
                        };

                        debug!(requestor = n.requestor, ?mime_type, "Created outgoing transfer",);
                        let transfer = OutgoingTransfer {
                            conn: conn.clone(),
                            incr: false,
                            token: Some(token),
                            source_data: Vec::new(),
                            request: n,
                            property_set: false,
                            flush_property_on_delete: false,
                            sent_finished: false,
                        };
                        selection.outgoing.insert(n.requestor, transfer);

                        let selection_type = selection.type_();
                        drop(_guard);

                        if let Some(selection_type) = selection_type {
                            XwmHandler::send_selection(state, xwm_id, selection_type, mime_type, send_fd);
                        } else {
                            xwm.dnd.transfer(&mime_type, send_fd);
                        }
                    }
                }
            } else {
                // selection was denied
                send_selection_notify_resp(&conn, &n, false)?;
            }
        }
        Event::PropertyNotify(n) => {
            if n.state == Property::NEW_VALUE && n.atom == xwm.atoms._WL_SELECTION {
                if let Some(selection) = if xwm.clipboard.incoming.contains_key(&n.window) {
                    Some(&mut xwm.clipboard)
                } else if xwm.primary.incoming.contains_key(&n.window) {
                    Some(&mut xwm.primary)
                } else if xwm.dnd.selection.incoming.contains_key(&n.window) {
                    Some(&mut xwm.dnd.selection)
                } else {
                    None
                } {
                    let transfer = selection.incoming.get_mut(&n.window).unwrap();
                    if transfer.incr {
                        if let Some(prop) = conn
                            .get_property(
                                true,
                                *transfer.window,
                                xwm.atoms._WL_SELECTION,
                                AtomEnum::ANY,
                                0,
                                0x1fffffff,
                            )?
                            .reply_unchecked()?
                        {
                            if prop.value_len == 0 {
                                debug!(?transfer, "Incr Transfer complete!");
                                if transfer.source_data.is_empty() {
                                    selection.incoming.remove(&n.window).unwrap().destroy(loop_handle);
                                } else {
                                    transfer.incr_done = true;
                                }
                            } else {
                                transfer.read_selection_prop(prop);
                                if let Some(token) = transfer.token.as_ref() {
                                    let _ = loop_handle.enable(token);
                                } else {
                                    selection.incoming.remove(&n.window);
                                }
                            }
                        }
                    }
                }
            }

            if n.state == Property::DELETE {
                if let Some(selection) = if xwm
                    .clipboard
                    .outgoing
                    .get(&n.window)
                    .is_some_and(|t| t.incr && t.request.property == n.atom)
                {
                    Some(&mut xwm.clipboard)
                } else if xwm
                    .primary
                    .outgoing
                    .get(&n.window)
                    .is_some_and(|t| t.incr && t.request.property == n.atom)
                {
                    Some(&mut xwm.primary)
                } else if xwm
                    .dnd
                    .selection
                    .outgoing
                    .get(&n.window)
                    .is_some_and(|t| t.incr && t.request.property == n.atom)
                {
                    Some(&mut xwm.dnd.selection)
                } else {
                    None
                } {
                    let transfer = selection.outgoing.get_mut(&n.window).unwrap();

                    transfer.property_set = false;
                    if transfer.flush_property_on_delete {
                        transfer.flush_property_on_delete = false;
                        let len = transfer.flush_data()?;
                        let requestor = transfer.request.requestor;
                        trace!(requestor, len, "Send data chunk");

                        if transfer.token.is_none() {
                            if len > 0 || !transfer.sent_finished {
                                // Either the transfer is done, but we still have bytes left, or
                                // all bytes have been transferred but the final 0-byte data chunk
                                // hasn't been sent yet
                                transfer.flush_property_on_delete = true;
                            } else {
                                // done
                                selection.outgoing.remove(&requestor);
                            }
                        }
                    }
                }
            }

            if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == n.window).cloned() {
                if let Some(property) = surface.update_property(n.atom)? {
                    drop(_guard);
                    state.property_notify(xwm_id, surface, property);
                }
            }
        }
        // `_NET_ACTIVE_WINDOW` on the root is the compositor's
        // (`X11Wm::set_active_window`): focus events selected on the root
        // name the root itself, not the window that took focus.
        Event::ClientMessage(msg) => {
            if let Some(reply) = conn.get_atom_name(msg.type_)?.reply_unchecked()? {
                trace!(
                    event = std::str::from_utf8(&reply.name).unwrap(),
                    message = ?msg,
                    "got X11 client event message",
                );
            }
            match msg.type_ {
                x if x == xwm.atoms.WL_SURFACE_ID => {
                    let wid = msg.data.as_data32()[0];
                    info!(
                        window = ?msg.window,
                        surface = ?wid,
                        "mapped X11 window to surface",
                    );
                    if let Some(surface) = xwm
                        .windows
                        .iter_mut()
                        .find(|x| x.window_id() == msg.window || x.mapped_window_id() == Some(msg.window))
                    {
                        // This is the old, deprecated method for associating a
                        // wl_surface with an X11 window. It can race with the
                        // lifecycle of the wl_surface. Still, we can make it
                        // available to compositors who want to support old
                        // versions of xwayland by manually matching on ID in an
                        // idle callback.
                        surface.state.lock().unwrap().wl_surface_id = Some(wid);
                    }
                }
                x if x == xwm.atoms.WL_SURFACE_SERIAL => {
                    // This handles the case that the serial was already set on
                    // the wayland side. For the reverse order, we have a commit
                    // hook.
                    if let Some(xsurface) = xwm
                        .windows
                        .iter_mut()
                        .find(|x| x.window_id() == msg.window || x.mapped_window_id() == Some(msg.window))
                        .cloned()
                    {
                        drop(_guard);

                        let serial_lo = msg.data.as_data32()[0];
                        let serial_hi = msg.data.as_data32()[1];
                        let serial = u64::from(serial_lo) | (u64::from(serial_hi) << 32);

                        let surface_state = xsurface.state.clone();
                        let mut guard = surface_state.lock().unwrap();
                        guard.wl_surface_serial = Some(serial);

                        if let Some(wl_surface) =
                            xwayland_shell::XWaylandShellHandler::xwayland_shell_state(state)
                                .surface_for_serial(serial)
                                .clone()
                        {
                            debug!(
                                window = ?xsurface.window_id(),
                                wl_surface = ?wl_surface.id().protocol_id(),
                                "associated X11 window to wl_surface",
                            );

                            guard.wl_surface = Some(wl_surface.clone());
                            std::mem::drop(guard);
                            XWaylandShellHandler::surface_associated(state, xwm_id, wl_surface, xsurface);
                        } else {
                            debug!(
                                window = ?msg.window,
                                serial = serial,
                                "no matching wl_surface for X11 window",
                            );
                            if let Some(xwm) = state.xwm_state(xwm_id) {
                                xwm.unpaired_surfaces.insert(serial, xsurface.window_id());
                            }
                            guard.wl_surface = None;
                        }
                    }
                }
                x if x == xwm.atoms.WM_PROTOCOLS => {
                    let data = msg.data.as_data32();

                    match data[0] {
                        x if x == xwm.atoms._NET_WM_PING => {
                            let timestamp = data[1];
                            // Some older clients will not faithfully copy the data back to us, and
                            // will only set the timestamp, so `data[2]` may be zero or unreliable.
                            let window_id = data[2];

                            let surface = (window_id != x11rb::NONE)
                                .then(|| xwm.windows.iter().find(|x| x.window_id() == window_id))
                                .flatten()
                                .filter(|surface| {
                                    surface.state.lock().unwrap().pending_ping_timestamp == Some(timestamp)
                                })
                                .or_else(|| {
                                    xwm.windows.iter().find(|x| {
                                        x.state.lock().unwrap().pending_ping_timestamp == Some(timestamp)
                                    })
                                })
                                .cloned();

                            if let Some(surface) = surface {
                                surface.state.lock().unwrap().pending_ping_timestamp = None;
                                drop(_guard);
                                state.ping_acked(xwm_id, surface.clone(), timestamp);
                            }
                        }

                        _ => {
                            debug!(
                                "Unhandled WM_PROTOCOLS client msg of type {:?}",
                                String::from_utf8(
                                    conn.get_atom_name(data[0])?.reply_unchecked()?.unwrap().name
                                )
                                .ok()
                            )
                        }
                    }
                }
                x if x == xwm.atoms.WM_CHANGE_STATE => {
                    let data = msg.data.as_data32();
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == msg.window).cloned() {
                        drop(_guard);
                        match data[0] {
                            1 => state.unminimize_request(xwm_id, surface),
                            3 => state.minimize_request(xwm_id, surface),
                            _ => {}
                        }
                    }
                }
                x if x == xwm.atoms._NET_WM_STATE => {
                    let data = msg.data.as_data32();
                    debug!(
                        "X11: Got _NET_WM_STATE change request to ({:?}): {:?} / {:?}",
                        match &data[0] {
                            0 => "REMOVE",
                            1 => "SET",
                            2 => "TOGGLE",
                            _ => "Unknown",
                        },
                        conn.get_atom_name(data[1])?
                            .reply_unchecked()?
                            .map(|reply| String::from_utf8(reply.name)),
                        conn.get_atom_name(data[2])?
                            .reply_unchecked()?
                            .map(|reply| String::from_utf8(reply.name)),
                    );
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == msg.window).cloned() {
                        drop(_guard);
                        // The skip states are the client's own hints (KWin
                        // applies them as asked, also beside a maximize or
                        // fullscreen atom): the WM updates them and, after
                        // the other atom's request, tells the compositor.
                        let skipped = surface
                            .change_skip_states(data[0], &data[1..=2])?
                            .then(|| surface.clone());
                        // So is modality.
                        let modal = surface
                            .change_modal(data[0], &data[1..=2])?
                            .then(|| surface.clone());
                        // Keep above, keep below and demands attention are
                        // the WM's to grant (rules may refuse them, as in
                        // KWin's `WinInfo::changeState`): asked for here,
                        // reported back with the surface's setters.
                        let ask = |atom| surface.requested_state(data[0], &data[1..=2], atom);
                        let above = ask(xwm.atoms._NET_WM_STATE_ABOVE);
                        let below = ask(xwm.atoms._NET_WM_STATE_BELOW);
                        let attention = ask(xwm.atoms._NET_WM_STATE_DEMANDS_ATTENTION);
                        let kept = (above.is_some() || below.is_some() || attention.is_some())
                            .then(|| surface.clone());
                        match &data[1..=2] {
                            &[x, y]
                                if (x == xwm.atoms._NET_WM_STATE_MAXIMIZED_HORZ
                                    && y == xwm.atoms._NET_WM_STATE_MAXIMIZED_VERT)
                                    || (x == xwm.atoms._NET_WM_STATE_MAXIMIZED_VERT
                                        && y == xwm.atoms._NET_WM_STATE_MAXIMIZED_HORZ) =>
                            {
                                match data[0] {
                                    0 => {
                                        if surface.is_maximized() {
                                            state.unmaximize_request(xwm_id, surface)
                                        }
                                    }
                                    1 => {
                                        if !surface.is_maximized() {
                                            state.maximize_request(xwm_id, surface)
                                        }
                                    }
                                    2 => {
                                        if surface.is_maximized() {
                                            state.unmaximize_request(xwm_id, surface)
                                        } else {
                                            state.maximize_request(xwm_id, surface)
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            actions if actions.contains(&xwm.atoms._NET_WM_STATE_FULLSCREEN) => {
                                match data[0] {
                                    0 => state.unfullscreen_request(xwm_id, surface),
                                    1 => state.fullscreen_request(xwm_id, surface),
                                    2 => {
                                        if surface.is_fullscreen() {
                                            state.unfullscreen_request(xwm_id, surface)
                                        } else {
                                            state.fullscreen_request(xwm_id, surface)
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            actions
                                if actions.contains(&xwm.atoms._NET_WM_STATE_MAXIMIZED_HORZ)
                                    || actions.contains(&xwm.atoms._NET_WM_STATE_MAXIMIZED_VERT) =>
                            {
                                // One axis: the state asked for on each.
                                let (h, v) = surface.maximized_axes();
                                let asked = |now: bool, atom| {
                                    if !actions.contains(&atom) {
                                        return now;
                                    }
                                    match data[0] {
                                        0 => false,
                                        1 => true,
                                        2 => !now,
                                        _ => now,
                                    }
                                };
                                let horizontal = asked(h, xwm.atoms._NET_WM_STATE_MAXIMIZED_HORZ);
                                let vertical = asked(v, xwm.atoms._NET_WM_STATE_MAXIMIZED_VERT);
                                if (horizontal, vertical) != (h, v) {
                                    state.maximize_axes_request(xwm_id, surface, horizontal, vertical)
                                }
                            }
                            _ => {}
                        }
                        if let Some(surface) = skipped {
                            state.skip_state_changed(xwm_id, surface);
                        }
                        if let Some(surface) = modal {
                            state.modal_state_changed(xwm_id, surface);
                        }
                        if let Some(surface) = kept {
                            if let Some(on) = above {
                                state.keep_above_request(xwm_id, surface.clone(), on);
                            }
                            if let Some(on) = below {
                                state.keep_below_request(xwm_id, surface.clone(), on);
                            }
                            if let Some(on) = attention {
                                state.demands_attention_request(xwm_id, surface, on);
                            }
                        }
                    }
                }
                x if x == xwm.atoms._NET_ACTIVE_WINDOW => {
                    // data: source indication, timestamp, the requestor's
                    // own active window.
                    let data = msg.data.as_data32();
                    let current = xwm.windows.iter().find(|x| x.window_id() == data[2]).cloned();
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == msg.window).cloned() {
                        drop(_guard);
                        state.active_window_request(xwm_id, surface, data[0], data[1], current);
                    }
                }
                x if x == xwm.atoms._NET_CLOSE_WINDOW => {
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == msg.window).cloned() {
                        drop(_guard);
                        state.close_request(xwm_id, surface);
                    }
                }
                x if x == xwm.atoms._NET_WM_DESKTOP => {
                    let desktop = msg.data.as_data32()[0];
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == msg.window).cloned() {
                        drop(_guard);
                        state.desktop_request(xwm_id, surface, (desktop != u32::MAX).then_some(desktop));
                    }
                }
                x if x == xwm.atoms._NET_CURRENT_DESKTOP => {
                    let desktop = msg.data.as_data32()[0];
                    drop(_guard);
                    state.current_desktop_request(xwm_id, desktop);
                }
                x if x == xwm.atoms._NET_WM_MOVERESIZE => {
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == msg.window).cloned() {
                        drop(_guard);
                        let data = msg.data.as_data32();
                        match data[2] {
                            x @ 0..=7 => {
                                let resize_edge = match x {
                                    0 => ResizeEdge::TopLeft,
                                    1 => ResizeEdge::Top,
                                    2 => ResizeEdge::TopRight,
                                    3 => ResizeEdge::Right,
                                    4 => ResizeEdge::BottomRight,
                                    5 => ResizeEdge::Bottom,
                                    6 => ResizeEdge::BottomLeft,
                                    7 => ResizeEdge::Left,
                                    _ => unreachable!(),
                                };
                                state.resize_request(xwm_id, surface, data[3], resize_edge);
                            }
                            8 => state.move_request(xwm_id, surface, data[3]),
                            _ => {} // ignore keyboard moves/resizes for now
                        }
                    }
                }
                // Dnd events incoming
                x if x == xwm.atoms.XdndStatus => {
                    let window_id = msg.data.as_data32()[0];
                    if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == window_id) {
                        xwm.dnd
                            .handle_status(surface, msg.data, &xwm.atoms, xwm.client_scale.clone());
                    }
                }
                x if x == xwm.atoms.XdndFinished => {
                    xwm.dnd.handle_finished(msg.data);
                }
                // Dnd events incoming
                x if x == xwm.atoms.XdndEnter => {
                    xwm.dnd.handle_enter(msg.data)?;
                }
                x if x == xwm.atoms.XdndPosition => {
                    xwm.dnd.handle_position(msg.data)?;
                }
                x if x == xwm.atoms.XdndLeave => {
                    xwm.dnd.handle_leave(msg.data)?;
                }
                x if x == xwm.atoms.XdndDrop => {
                    xwm.dnd.handle_drop(msg.data)?;
                }
                x => {
                    debug!(
                        "Unhandled client msg of type {:?}",
                        String::from_utf8(conn.get_atom_name(x)?.reply_unchecked()?.unwrap().name).ok()
                    )
                }
            }
        }
        Event::RandrNotify(n) => {
            if n.sub_code == Notify::OUTPUT_CHANGE {
                let current_primary = xwm
                    .conn
                    .randr_get_output_primary(xwm.screen.root)?
                    .reply()?
                    .output;
                if current_primary != xwm.randr_primary {
                    xwm.randr_primary = current_primary;
                    let primary_name = xwm.get_randr_primary_output().unwrap();
                    drop(_guard);

                    state.randr_primary_output_change(xwm_id, primary_name);
                }
            }
        }
        Event::RandrScreenChangeNotify(n) => {
            xwm.screen.width_in_pixels = n.width;
            xwm.screen.height_in_pixels = n.height;
            xwm.screen.width_in_millimeters = n.mwidth;
            xwm.screen.height_in_millimeters = n.mheight;

            xwm.dnd.update_screen(&xwm.screen)?;
        }
        Event::FocusIn(n) => {
            use x11rb::protocol::xproto::{NotifyDetail, NotifyMode};
            // Not the focus a grab moves, nor the pointer's or the root's.
            if !matches!(n.mode, NotifyMode::GRAB | NotifyMode::UNGRAB)
                && !matches!(
                    n.detail,
                    NotifyDetail::POINTER | NotifyDetail::POINTER_ROOT | NotifyDetail::NONE
                )
            {
                if let Some(surface) = xwm.windows.iter().find(|x| x.window_id() == n.event).cloned() {
                    drop(_guard);
                    state.focus_in(xwm_id, surface);
                }
            }
        }
        Event::ShapeNotify(n) => {
            if let Some(surface) = xwm
                .windows
                .iter()
                .find(|x| x.window_id() == n.affected_window)
                .cloned()
            {
                surface.update_shape()?;
                drop(_guard);
                state.property_notify(xwm_id, surface, WmWindowProperty::Shape);
            }
        }
        Event::Error(err) => {
            info!(?err, "Got X11 Error");
        }
        _ => {}
    }
    conn.flush()?;
    Ok(())
}

/// Tells the handler of the records [`X11Wm::forget_window_id`] took out:
/// a mapped one is unmapped first, while it is alive (a compositor finds
/// its window by an `X11Surface`, and a dead one equals none), then each is
/// marked dead and destroyed, as at DestroyNotify.
fn bury<D: XwmHandler>(state: &mut D, xwm_id: XwmId, records: Vec<(X11Surface, bool)>) {
    for (surface, mapped) in records {
        if mapped {
            state.unmapped_window(xwm_id, surface.clone());
        }
        {
            let mut s = surface.state.lock().unwrap();
            s.alive = false;
            s.wl_surface = None;
        }
        state.destroyed_window(xwm_id, surface);
    }
}

fn send_configure_notify(
    conn: &RustConnection,
    win: &X11Window,
    geometry: Rectangle<i32, Client>,
    override_redirect: bool,
) -> Result<(), ConnectionError> {
    conn.send_event(
        false,
        *win,
        EventMask::STRUCTURE_NOTIFY,
        ConfigureNotifyEvent {
            response_type: CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: *win,
            window: *win,
            above_sibling: x11rb::NONE,
            x: geometry.loc.x as i16,
            y: geometry.loc.y as i16,
            width: geometry.size.w as u16,
            height: geometry.size.h as u16,
            border_width: 0,
            override_redirect,
        },
    )?;
    conn.flush()?;
    Ok(())
}

fn mime_from_atom(
    atom: u32,
    conn: &impl ConnectionExt,
    atoms: &Atoms,
) -> Result<Option<String>, ConnectionError> {
    Ok(match atom {
        x if x == atoms.TEXT => Some("text/plain".to_string()),
        x if x == atoms.UTF8_STRING => Some("text/plain;charset=utf-8".to_string()),
        x => conn
            .get_atom_name(x)?
            .reply_unchecked()?
            .and_then(|reply| String::from_utf8(reply.name).ok()),
    })
}

fn atom_from_mime(
    mime: &(impl AsRef<str> + ?Sized),
    conn: &impl ConnectionExt,
    atoms: &Atoms,
) -> Result<Option<u32>, ConnectionError> {
    Ok(match mime.as_ref() {
        "text/plain" => Some(atoms.TEXT),
        "text/plain;charset=utf-8" => Some(atoms.UTF8_STRING),
        mime => conn
            .intern_atom(false, mime.as_bytes())?
            .reply_unchecked()?
            .map(|reply| reply.atom),
    })
}
