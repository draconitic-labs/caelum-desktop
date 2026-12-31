//! Window management: KWin's behaviour for Caelum.
//!
//! Every managed toplevel (Wayland or X11) carries a [`WmData`] in its user
//! data. [`Wm`] keeps the global stacking order, the focus chain (MRU), the
//! virtual desktops and the modes (switcher, overview, zoom, kill). Windows
//! that are not shown (minimized, on another desktop, hidden by "show
//! desktop") are taken out of the `Space` and listed in
//! [`Wm::unmapped_windows`], so the core's keepalive holds their clients
//! to 1 frame/s.
//!
//! The core calls in through the `wm_*` methods on `State`.

pub mod action_prompt;
pub mod actions;
pub mod activities;
pub mod blend;
pub mod border;
pub mod corners;
pub mod desktops;
pub mod effects;
pub mod focus;
pub mod fx;
pub mod geometry;
pub mod global_keys;
pub mod grabs;
pub mod icons;
pub mod ipc;
pub mod keys;
pub mod kill;
pub mod kscreen;
pub mod lamp;
pub mod manage;
pub mod net_icon;
pub mod notify;
pub mod osd;
pub mod overview;
pub mod overview_desktops;
pub mod overview_search;
pub mod ping;
pub mod place;
pub mod pointer;
pub mod rearrange;
pub mod render;
pub mod restore;
pub mod rules;
pub mod screen_edges;
pub mod shape;
pub mod shake;
pub mod slide;
pub mod snap;
pub mod startup;
pub mod stacking;
pub mod states;
pub mod switcher;
pub mod thumb;
pub mod tile;
pub mod tile_tree;
pub mod turn;
pub mod visible_bell;
pub mod window_keys;
pub mod window_rules;

use std::cell::{Cell, RefCell};

use smithay::desktop::{Window, WindowSurface};
use smithay::output::Output;
use smithay::reexports::calloop::ping::make_ping;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Point, Rectangle, Serial, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;

use crate::shell::decoration::{self, DecoCache, Part, WindowDeco};
use crate::state::State;

/// The window's arrangement when it is not fullscreen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    /// Placed and sized freely.
    #[default]
    Free,
    Maximized,
    /// A quick tile: a half or a quarter of the work area.
    Quick(tile::Quick),
    /// A column of the custom tile layout (`windows.tile_layout`).
    Tile(u8),
    /// Maximized vertically only (KWin's `MaximizeVertical`).
    MaxVertical,
    /// Maximized horizontally only (KWin's `MaximizeHorizontal`).
    MaxHorizontal,
}

impl Layout {
    /// The maximized axes, horizontal and vertical (KWin's `MaximizeMode`).
    pub fn max_axes(self) -> (bool, bool) {
        match self {
            Layout::Maximized => (true, true),
            Layout::MaxHorizontal => (true, false),
            Layout::MaxVertical => (false, true),
            _ => (false, false),
        }
    }

    /// The layout of a maximize mode.
    pub fn from_axes(h: bool, v: bool) -> Layout {
        match (h, v) {
            (true, true) => Layout::Maximized,
            (true, false) => Layout::MaxHorizontal,
            (false, true) => Layout::MaxVertical,
            (false, false) => Layout::Free,
        }
    }

    /// A quick or custom tile.
    pub fn is_tile(self) -> bool {
        matches!(self, Layout::Quick(_) | Layout::Tile(_))
    }
}

/// A location to apply once the client commits a configure (D3).
#[derive(Clone, Copy, Debug)]
pub struct Pending {
    pub serial: Serial,
    pub loc: Point<i32, Logical>,
    /// The client was asked for its own size: placed by that instead.
    pub own_size: bool,
}

/// Which edges an interactive resize moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl Edges {
    pub fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

impl From<ResizeEdge> for Edges {
    fn from(e: ResizeEdge) -> Self {
        let (left, right, top, bottom) = match e {
            ResizeEdge::Top => (false, false, true, false),
            ResizeEdge::Bottom => (false, false, false, true),
            ResizeEdge::Left => (true, false, false, false),
            ResizeEdge::Right => (false, true, false, false),
            ResizeEdge::TopLeft => (true, false, true, false),
            ResizeEdge::TopRight => (false, true, true, false),
            ResizeEdge::BottomLeft => (true, false, false, true),
            ResizeEdge::BottomRight => (false, true, false, true),
            _ => (false, false, false, false),
        };
        Edges {
            left,
            right,
            top,
            bottom,
        }
    }
}

impl From<Edges> for ResizeEdge {
    fn from(e: Edges) -> Self {
        match (e.left, e.right, e.top, e.bottom) {
            (true, _, true, _) => ResizeEdge::TopLeft,
            (_, true, true, _) => ResizeEdge::TopRight,
            (true, _, _, true) => ResizeEdge::BottomLeft,
            (_, true, _, true) => ResizeEdge::BottomRight,
            (true, ..) => ResizeEdge::Left,
            (_, true, ..) => ResizeEdge::Right,
            (_, _, true, _) => ResizeEdge::Top,
            (_, _, _, true) => ResizeEdge::Bottom,
            _ => ResizeEdge::None,
        }
    }
}

/// An interactive resize in progress: keeps the far edges put (D4).
#[derive(Clone, Copy, Debug)]
pub struct Resize {
    pub edges: Edges,
    pub initial_loc: Point<i32, Logical>,
    pub initial_size: Size<i32, Logical>,
    /// Set when the button is released: the last configure's serial, after
    /// whose commit the anchoring stops.
    pub until: Option<Serial>,
    /// The newest frame asked for while the client was still busy with
    /// the previous configure; sent at its commit.
    pub want: Option<Rectangle<i32, Logical>>,
}

/// The WM's state of one window, in its user data.
#[derive(Default)]
pub struct WmData {
    /// The virtual desktop; `None` means all desktops.
    pub desktop: Cell<Option<u32>>,
    pub minimized: Cell<bool>,
    pub keep_above: Cell<bool>,
    pub keep_below: Cell<bool>,
    /// Who draws the title bar and frame (KWin's decoration policy).
    pub decoration: Cell<caelum_config::DecorationPolicy>,
    /// Left out of screenshots and screen recordings.
    pub exclude_from_capture: Cell<bool>,
    pub urgent: Cell<bool>,
    pub layout: Cell<Layout>,
    pub fullscreen: Cell<bool>,
    /// The free frame to return to when leaving a layout.
    pub restore: Cell<Option<Rectangle<i32, Logical>>>,
    /// The frame before fullscreen (used when the layout is free).
    pub fs_restore: Cell<Option<Rectangle<i32, Logical>>>,
    pub pending: Cell<Option<Pending>>,
    pub resize: Cell<Option<Resize>>,
    /// The client location while the window is out of the `Space`.
    pub saved_loc: Cell<Option<Point<i32, Logical>>>,
    /// Whether the WM has placed and mapped it.
    pub managed: Cell<bool>,
    /// Mapped while no screen was on: placed when one comes.
    pub unplaced: Cell<bool>,
    /// An X11 menu or tooltip that was open when its app was left
    /// (`wm_x11_popups_follow`).
    pub left_open: Cell<bool>,
    /// The client size at the last commit (to report only real changes).
    pub last_size: Cell<Size<i32, Logical>>,
    /// Maximized state as last changed by a request, for the dock rule's
    /// `maximizedAboutToChange` map (`None`: never changed).
    pub maximize_seen: Cell<Option<bool>>,
    /// Breeze decoration caches.
    pub deco: RefCell<WindowDeco>,
    /// The work-area edges its custom tile touches (`Layout::Tile`), in
    /// the layout of its desktop and output; set with its frame.
    pub tile_edges: Cell<Edges>,
    /// Interactive moves and resizes so far (KWin's
    /// `interactiveMoveResizeCount`).
    pub moves: Cell<u32>,
    /// Where it was in each output layout (`rearrange`).
    pub placements: RefCell<rearrange::Placements>,
    /// Its own shortcut, which activates it (`window_keys.rs`).
    pub shortcut: RefCell<Option<window_keys::WindowKey>>,
    /// Variable refresh as an adaptive-sync window rule forces it (`None`:
    /// no rule, it follows fullscreen); kept by `window_rules.rs`.
    pub adaptive_sync: Cell<Option<bool>>,
    /// The client-side shadows (`_GTK_FRAME_EXTENTS`) its X window was
    /// last configured around (`xwayland::x11_rect`).
    pub x11_extents: Cell<[i32; 4]>,
    /// Its size limits leave no room to resize it (`wm_resizable`), so
    /// its title bar has no Maximize button (KDecoration hides it when
    /// `isMaximizeable` is false), and the client's own limits it was
    /// checked with (`wm_limits_changed`).
    pub fixed_size: Cell<bool>,
    pub client_limits: Cell<(Size<i32, Logical>, Size<i32, Logical>)>,
}

impl WmData {
    pub fn get(window: &Window) -> &WmData {
        window.user_data().insert_if_missing(WmData::default);
        window
            .user_data()
            .get::<WmData>()
            .expect("inserted just above")
    }
}

/// Window-management state, owned by `State`.
#[derive(Default)]
pub struct Wm {
    /// Every managed window, bottom of the stack first.
    pub stack: Vec<Window>,
    /// Managed windows currently out of the `Space`.
    pub hidden: Vec<Window>,
    /// The focus chain: most recently activated first.
    pub mru: Vec<Window>,
    /// The current virtual desktop.
    pub desktop: u32,
    pub show_desktop: bool,
    pub keys: keys::Keys,
    pub switcher: Option<focus::Switcher>,
    /// The switcher's picture (thumbnail grid), drawn by the compositor.
    pub switcher_view: switcher::View,
    /// The outline shown while dragging toward a tile.
    pub preview: Option<Rectangle<i32, Logical>>,
    pub preview_bufs: RefCell<Vec<smithay::backend::renderer::element::solid::SolidColorBuffer>>,
    /// The decoration part under the pointer.
    pub hover: Option<(Window, Part)>,
    /// A title-bar button held down.
    pub pressed: Option<(Window, caelum_config::TitleButton)>,
    /// The last title-bar press (for double clicks): window and time.
    pub last_click: Option<(Window, u32)>,
    pub overview: Option<overview::Overview>,
    /// Kill mode (Meta+Ctrl+Esc): the next click kills a window.
    pub kill_mode: bool,
    /// The window being moved or resized.
    pub grab: Option<Window>,
    /// The grab ends by Escape: return to where it began.
    pub grab_cancel: bool,
    /// The grab's timers and what they change (hold to start).
    pub interactive: grabs::Interactive,
    /// A button whose press the WM kept from clients: its release is kept too.
    pub swallowed: Option<u32>,
    /// The window a left press activated without raising it: it is raised
    /// on the release over it, or when it starts moving (KWin's
    /// `m_delayedRaise`).
    pub delayed_raise: Option<Window>,
    pub dock: rules::Dock,
    pub deco: RefCell<DecoCache>,
    /// The keyboard layout before the last switch (for "last used").
    pub last_layout: Option<u32>,
    pub xwayland: crate::xwayland::Xwayland,
    pub activities: activities::Activities,
    /// KWin window rules (`kind = "match"`).
    pub rules: window_rules::RuleBook,
    pub stacking: stacking::Stacking,
    pub screen_edges: screen_edges::ScreenEdges,
    /// Running window effects.
    pub fx: fx::Fx,
    /// Kill prompts for windows that do not answer (`wm::kill`).
    pub kill: kill::Prompts,
    /// KWin's prompts after the window menu's Fullscreen and No Titlebar
    /// and Frame.
    pub action_prompts: action_prompt::Prompts,
    /// Shortcuts IPC clients grab (`caelum-kglobalaccel`).
    pub global_keys: global_keys::GlobalKeys,
    /// Windows' desktops and activities across a compositor restart.
    pub restore: restore::Restore,
    /// The outputs of the layout at the last rearrange.
    pub outputs_seen: Vec<rearrange::Seen>,
}

impl Wm {
    /// Toplevels the WM keeps out of the `Space` (minimized, on another
    /// desktop). The keepalive (render.rs) still answers their frame
    /// callbacks, so they must be listed here.
    pub fn unmapped_windows(&self) -> impl Iterator<Item = &Window> {
        self.hidden.iter()
    }

    /// The magnification of the zoom (1.0 when not zoomed).
    pub fn zoom(&self) -> f64 {
        self.fx.zoom.current()
    }

    /// Whether `w` is on the current desktop (and the current activity).
    pub fn on_current_desktop(&self, w: &Window) -> bool {
        WmData::get(w)
            .desktop
            .get()
            .is_none_or(|d| d == self.desktop)
            && self.on_current_activity(w)
    }
}

/// The window's title.
pub fn title(w: &Window) -> String {
    if let Some(k) = fx::kept(w) {
        return k.title;
    }
    match w.underlying_surface() {
        WindowSurface::Wayland(t) => with_states(t.wl_surface(), |s| {
            s.data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|d| d.lock().unwrap().title.clone())
                .unwrap_or_default()
        }),
        WindowSurface::X11(x) => x.title(),
    }
}

/// The title as KWin shows it (`Window::caption`): with the window's own
/// shortcut after it, `title {Meta+Ctrl+A}` (`shortcutCaptionSuffix`).
pub fn caption(w: &Window) -> String {
    let title = title(w);
    match WmData::get(w).shortcut.borrow().as_ref() {
        Some(k) => format!("{title} {{{}}}", caelum_config::keys::to_kde(&k.keys)),
        None => title,
    }
}

/// The window's app id (Wayland) or WM_CLASS class (X11).
pub fn app_id(w: &Window) -> String {
    if let Some(k) = fx::kept(w) {
        return k.app_id;
    }
    match w.underlying_surface() {
        WindowSurface::Wayland(t) => with_states(t.wl_surface(), |s| {
            s.data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|d| d.lock().unwrap().app_id.clone())
                .unwrap_or_default()
        }),
        WindowSurface::X11(x) => x.class(),
    }
}

/// Asks the window to close.
pub fn close(w: &Window) {
    match w.underlying_surface() {
        WindowSurface::Wayland(t) => t.send_close(),
        WindowSurface::X11(x) => {
            if let Err(e) = x.close() {
                tracing::warn!("closing X11 window: {e}");
            }
        }
    }
}

pub fn is_x11(w: &Window) -> bool {
    matches!(w.underlying_surface(), WindowSurface::X11(_))
}

impl State {
    /// The client's process id.
    pub fn wm_pid(&self, w: &Window) -> Option<i32> {
        match w.underlying_surface() {
            WindowSurface::Wayland(t) => {
                let client = self.display_handle.get_client(t.wl_surface().id()).ok()?;
                client
                    .get_credentials(&self.display_handle)
                    .ok()
                    .map(|c| c.pid)
            }
            WindowSurface::X11(x) => x.pid().map(|p| p as i32),
        }
    }

    /// Whether a managed window is shown now (in the `Space`).
    pub fn wm_is_shown(&self, w: &Window) -> bool {
        let d = WmData::get(w);
        d.managed.get()
            && !d.minimized.get()
            && !self.wm.show_desktop
            && self.wm.on_current_desktop(w)
    }

    /// The window's client location, shown or not.
    pub fn wm_loc(&self, w: &Window) -> Point<i32, Logical> {
        self.space
            .element_location(w)
            .or_else(|| WmData::get(w).saved_loc.get())
            .unwrap_or_default()
    }

    /// The window's frame (title bar included) in global coordinates,
    /// shown or not.
    pub fn wm_frame(&self, w: &Window) -> Rectangle<i32, Logical> {
        let loc = self.wm_loc(w);
        let size = w.geometry().size;
        let th = decoration::titlebar_height(&self.config, w);
        Rectangle::new((loc.x, loc.y - th).into(), (size.w, size.h + th).into())
    }

    /// The output holding most of the window (the one under its centre);
    /// the pointer's for a window not placed yet.
    pub fn wm_output_of(&self, w: &Window) -> Option<Output> {
        if !WmData::get(w).managed.get() {
            return self.output_at(self.pointer.current_location());
        }
        let frame = self.wm_frame(w);
        let c = frame.loc + Point::from((frame.size.w / 2, frame.size.h / 2));
        self.space
            .output_under(c.to_f64())
            .next()
            .cloned()
            .or_else(|| self.space.outputs_for_element(w).into_iter().next())
            // Not the pointer's output: this runs inside pointer grabs.
            .or_else(|| self.space.outputs().next().cloned())
    }

    /// Syncs the `Space` with the stacking order and visibility: windows
    /// that are not shown leave it (keeping their location), shown ones are
    /// in it in the order of their layers (`stacking`).
    pub fn wm_restack(&mut self) {
        let (shown, cut_moved) = self.wm_shown_order();
        let in_space: Vec<Window> = self.space.elements().cloned().collect();
        let mut changed = cut_moved;
        for w in &in_space {
            if !shown.contains(w) && self.wm.stack.contains(w) {
                WmData::get(w).saved_loc.set(self.space.element_location(w));
                self.space.unmap_elem(w);
                // A frame callback it asked for while shown is still owed:
                // the keepalive answers it (otherwise only a later hidden
                // commit would arm it, and clients pacing on callbacks stop).
                crate::render::arm_keepalive(self);
                changed = true;
            }
        }
        let same_order = {
            let now: Vec<&Window> = self.space.elements().collect();
            now.len() == shown.len() && now.iter().zip(&shown).all(|(a, b)| *a == b)
        };
        if !same_order {
            for w in &shown {
                let loc = self.wm_loc(w);
                self.space.map_element(w.clone(), loc, false);
            }
            changed = true;
        }
        self.wm_x11_restack(&shown);
        self.wm.hidden = self
            .wm
            .stack
            .iter()
            .filter(|w| !shown.contains(w))
            .cloned()
            .collect();
        if changed {
            self.queue_redraw_all();
        }
    }

    /// Moves `w` to the top of the raise order; it is shown at the top of
    /// its layer (windows in higher layers stay above it). A transient's
    /// main windows go up first, the outermost first (KWin's `raiseWindow`);
    /// a main window's transients follow it (`wm_shown_order`).
    pub fn wm_raise(&mut self, w: &Window) {
        let mut mains = Vec::new();
        let mut p = self.wm_parent(w);
        while let Some(m) = p {
            if m == *w || mains.contains(&m) {
                break;
            }
            p = self.wm_parent(&m);
            mains.push(m);
        }
        for x in mains.iter().rev().chain(std::iter::once(w)) {
            if let Some(i) = self.wm.stack.iter().position(|y| y == x) {
                let x = self.wm.stack.remove(i);
                self.wm.stack.push(x);
            }
            self.wm_stamp(x);
        }
        self.wm_restack();
        self.queue_redraw_all();
    }

    /// The modal dialog that `w`'s focus goes to (KWin's `findModal`): of
    /// its transients, the topmost, a modal one or one with a modal of its
    /// own, followed down to the last modal.
    pub fn wm_find_modal(&self, w: &Window) -> Option<Window> {
        self.wm_find_modal_depth(w, 0)
    }

    fn wm_find_modal_depth(&self, w: &Window, depth: u32) -> Option<Window> {
        if depth > 16 {
            return None;
        }
        for t in self.wm.stack.iter().rev() {
            if t == w || self.wm_parent(t).as_ref() != Some(w) {
                continue;
            }
            if let Some(m) = self.wm_find_modal_depth(t, depth + 1) {
                return Some(m);
            }
            if effects::is_modal(t) {
                return Some(t.clone());
            }
        }
        None
    }

    /// Moves `w` to the bottom of the raise order; it is shown at the
    /// bottom of its layer (KWin's `lowerWindow`).
    pub fn wm_lower(&mut self, w: &Window) {
        if let Some(i) = self.wm.stack.iter().position(|x| x == w) {
            let w = self.wm.stack.remove(i);
            self.wm.stack.insert(0, w);
        }
        self.wm_unstamp(w);
        self.wm_restack();
        self.queue_redraw_all();
    }

    /// Hook: a new window told its app id. The icons it will show are drawn
    /// by the time it does.
    pub fn wm_icons_ahead(&self, w: &Window) {
        let (cache, scale) = (self.wm.deco.borrow(), self.texture_scale());
        decoration::icons_ahead(&self.config, &cache, &app_id(w), scale);
    }

    /// Hook: ready for clients, but no window yet.
    pub fn wm_prepare(&self) {
        match make_ping() {
            Ok((ping, source)) => {
                icons::on_drawn(ping);
                let redraw = |_, _: &mut _, state: &mut State| state.queue_redraw_all();
                if let Err(e) = self.loop_handle.insert_source(source, redraw) {
                    tracing::warn!("icon source: {e}");
                }
            }
            Err(e) => tracing::warn!("icon ping: {e}"),
        }
        let (cache, scale) = (self.wm.deco.borrow(), self.texture_scale());
        decoration::prepare(&self.config, &cache, scale);
    }

    /// The scale textures are drawn at: the largest output's, rounded up.
    fn texture_scale(&self) -> i32 {
        let scales = self.outputs.iter().map(|o| o.output.current_scale());
        let scales = scales.map(|s| s.fractional_scale().ceil() as i32);
        scales.max().unwrap_or(1)
    }

    /// Hook: a toplevel's title changed.
    pub fn wm_title_changed(&mut self, w: &Window) {
        for o in self.space.outputs_for_element(w) {
            self.queue_redraw(&o);
        }
        self.wm_dock_watch_title(w);
        self.wm_rules_title_changed(w);
    }

    /// Every managed window (shown or not), in stacking order.
    pub fn wm_windows(&self) -> impl Iterator<Item = &Window> {
        self.wm.stack.iter()
    }

    /// The managed window whose toplevel surface is `surface`.
    pub fn wm_window_for_toplevel(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> Option<Window> {
        self.wm
            .stack
            .iter()
            .find(|w| w.wl_surface().is_some_and(|s| &*s == surface))
            .cloned()
    }
}
