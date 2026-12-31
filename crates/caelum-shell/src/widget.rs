//! The widget API: what a panel widget implements and what the shell hands
//! it.
//!
//! A complete widget, as one file under `src/widgets/` would hold it:
//!
//! ```
//! use caelum_shell::sensors::{Need, Sensors, Snapshot};
//! use caelum_shell::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
//! use serde::Deserialize;
//! use std::any::Any;
//! use wisp::prelude::*;
//!
//! /// The widget's options in the config (`[[panel.widget]]` keys).
//! #[derive(Default, Deserialize)]
//! #[serde(default)]
//! struct Options {
//!     title: String,
//! }
//!
//! struct CpuLabel {
//!     options: Options,
//!     usage: f64,
//! }
//!
//! /// The widget's own messages.
//! enum Message {
//!     Clicked,
//! }
//!
//! pub fn new(cx: &Context) -> Box<dyn Widget> {
//!     Box::new(CpuLabel { options: cx.options(), usage: 0.0 })
//! }
//!
//! impl Widget for CpuLabel {
//!     fn needs(&self) -> Option<Need> {
//!         Some(Need::every(1000).with(Sensors::CPU))
//!     }
//!     fn tick(&mut self, s: &Snapshot, _cx: &mut WidgetCx) {
//!         self.usage = s.get("cpu/all/usage").unwrap_or(0.0);
//!     }
//!     fn view(&self, v: &ViewCx) -> Element<Msg> {
//!         let label = format!("{} {:.0}%", self.options.title, self.usage);
//!         button(text(label)).ghost().on_press(v.msg(Message::Clicked)).fill_height()
//!     }
//!     fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
//!         if let Some(Message::Clicked) = msg.downcast_ref::<Message>() {
//!             cx.toggle_popup();
//!         }
//!     }
//!     fn popup(&self, _v: &ViewCx) -> Option<Element<Msg>> {
//!         Some(text(format!("CPU {:.1}% over the last second", self.usage)).into())
//!     }
//! }
//! ```

use crate::desktop::Desktop;
use crate::ipc::Outbox;
use crate::sensors::{Need, Snapshot};
use caelum_config::{Action, Config, Edge, Theme as Palette, WidgetConfig};
use caelum_ipc::{Event, Request};
use std::any::Any;
use std::sync::Arc;
use std::time::Duration;
use wisp::ui::Element;

/// A widget's own message, type-erased so the shell can carry any widget's
/// messages in one enum. Downcast it in [`Widget::update`].
pub type Payload = Arc<dyn Any + Send + Sync>;

/// The shell's message type: the `M` of every wisp element a widget builds.
/// Widgets make their messages with [`ViewCx::msg`], [`WidgetCx::after`],
/// [`WidgetCx::spawn`] or a [`WidgetProxy`], never by naming these variants.
#[derive(Clone)]
pub enum Msg {
    /// For the widget in this slot.
    Widget(usize, Payload),
    /// Events from the compositor, one batch per read.
    Ipc(Vec<Event>),
    /// The compositor connection dropped (or could not be made).
    IpcDown,
    /// The sensor hub's timer, tagged with the hub generation that armed it.
    Tick(u64),
    /// Close the open popup (outside click, Escape).
    ClosePopup,
    /// A key no element handled in a widget's own surface.
    SurfaceKey(wisp::WindowId, wisp::event::KeyEvent),
    /// Show the on-screen display (what [`WidgetCx::show_osd`] sends).
    Osd(crate::osd::Osd),
    /// The OSD's timeout, tagged with the change that armed it.
    OsdHide(u64),
    /// The window menu or logout prompt ([`crate::wm`]).
    Wm(crate::wm::WmMsg),
    /// Icons or the application index finished loading: the views that
    /// drew space in their place draw them now (every message rebuilds
    /// the views).
    Redraw,
    /// From the wallpaper's own Wayland connection.
    Wallpaper(crate::wallpaper::client::Note),
    /// For the desktop icons layer.
    Icons(crate::desktop_icons::IconsMsg),
    /// Text typed on the desktop: the launcher searches for it (Plasma's
    /// KRunner, `ActivateWhenTypingOnDesktop`).
    Search(String),
    /// The shortcuts' overlays ([`crate::shortcuts`]).
    Shortcuts(crate::shortcuts::ShortcutsMsg),
    /// A call to Plasma's session names ([`crate::session_bus`]).
    Session(crate::session_bus::Call),
}

/// Runs `f`, and says so on stderr when it held the UI thread up for long:
/// a frozen panel then names its cause in the journal.
pub fn timed<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let start = std::time::Instant::now();
    let out = f();
    let ms = start.elapsed().as_millis();
    if ms >= 300 {
        eprintln!("caelum-shell: {name} took {ms} ms");
    }
    out
}

/// A panel widget. Only [`Widget::view`] is required.
///
/// Every method runs on the UI thread and must return quickly: put slow
/// work (network, D-Bus calls, file scans) on [`WidgetCx::spawn`] or a
/// thread with a [`WidgetProxy`], and keep the result in the widget.
pub trait Widget {
    /// Its type, for [`timed`].
    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// The widget's content in the panel. Called after anything changes;
    /// wisp diffs the result, so rebuilding is cheap (text shaping is cached).
    fn view(&self, v: &ViewCx) -> Element<Msg>;

    /// Called once when the shell starts, before any other message: start
    /// threads, bus services and subscriptions here ([`WidgetCx::proxy`]).
    fn init(&mut self, _cx: &mut WidgetCx) {}

    /// One of the widget's own messages (from its view, a timer or a thread).
    fn update(&mut self, _msg: &(dyn Any + Send + Sync), _cx: &mut WidgetCx) {}

    /// Sensors and a tick period, read once when the panel is built. The
    /// shell's one sampler serves every widget; see [`crate::sensors`].
    fn needs(&self) -> Option<Need> {
        None
    }

    /// A tick of the period from [`Widget::needs`], with the readings it
    /// asked for. Ticks stop while the panel is unmapped or the session is
    /// locked.
    fn tick(&mut self, _snapshot: &Snapshot, _cx: &mut WidgetCx) {}

    /// Ticks start again after a pause (a panel shown again, the session
    /// unlocked). Refresh anything that shows the time now; the next tick
    /// comes at the next boundary of the period.
    fn resumed(&mut self, _cx: &mut WidgetCx) {}

    /// A compositor event, after [`WidgetCx::desktop`] has applied it.
    fn compositor(&mut self, _event: &Event, _cx: &mut WidgetCx) {}

    /// A shortcut action the compositor passed to the shell (such as
    /// `ToggleLauncher` or `VolumeUp`). Return true if this widget handled
    /// it; the shell offers it to each widget in panel order until one does.
    fn action(&mut self, _action: &Action, _cx: &mut WidgetCx) -> bool {
        false
    }

    /// Text typed on the desktop, to search for. Return true if this widget
    /// took it.
    fn search(&mut self, _text: &str, _cx: &mut WidgetCx) -> bool {
        false
    }

    /// The popup's content while it is open ([`WidgetCx::open_popup`]).
    /// Returning `None` closes it.
    fn popup(&self, _v: &ViewCx) -> Option<Element<Msg>> {
        None
    }

    /// The popup's size in logical pixels, read when it opens.
    fn popup_size(&self) -> (f32, f32) {
        (320.0, 240.0)
    }

    /// The popup was closed (by the widget, an outside click or Escape).
    fn popup_closed(&mut self) {}

    /// Whether the widget is hidden for now, as a Plasma applet in
    /// `HiddenStatus` (a pager with one desktop): it takes no room in the
    /// panel and the panel focus skips it.
    fn hidden(&self, _desktop: &Desktop) -> bool {
        false
    }

    /// Whether the widget takes the panel's spare length, shared equally
    /// with other expanding widgets (a spacer).
    fn expands(&self) -> bool {
        false
    }

    /// Where the popup points, in the panel's coordinates, read when it
    /// opens. `None` (the default) is the widget's own cell; the tray
    /// returns the icon whose menu or popup is opening.
    fn popup_anchor(&self) -> Option<wisp::Rect> {
        None
    }

    /// The content of a surface this widget opened with
    /// [`WidgetCx::open_surface`] (a notification popup, a menu at the
    /// pointer). `None` draws nothing.
    fn surface(&self, _id: wisp::WindowId, _v: &ViewCx) -> Option<Element<Msg>> {
        None
    }

    /// The compositor closed one of this widget's surfaces (its output went
    /// away). The shell has already forgotten it.
    fn surface_closed(&mut self, _id: wisp::WindowId, _cx: &mut WidgetCx) {}

    /// A key no element handled in one of this widget's surfaces (Escape,
    /// arrows in a menu).
    fn surface_key(
        &mut self,
        _id: wisp::WindowId,
        _key: &wisp::event::KeyEvent,
        _cx: &mut WidgetCx,
    ) {
    }

    // Added for panel focus inside widgets.
    /// Panel focus (Meta+Alt+P): how many of the widget's items take the
    /// keyboard in turn, as Plasma's `activeFocusOnTab` items (a pager's
    /// desktops, the tray's icons). 0 or 1: the widget is one item, and
    /// Enter or Space opens its popup.
    fn focus_items(&self, _desktop: &Desktop) -> usize {
        0
    }

    /// The item that has the panel focus, to draw its ring (`None`: none).
    fn focus_item(&mut self, _item: Option<usize>) {}

    /// Enter or Space on item `item` (a click on it).
    fn focus_activate(&mut self, _item: usize, _cx: &mut WidgetCx) {}
}

/// The ring around what has the panel focus (Meta+Alt+P).
pub fn focus_ring(el: Element<Msg>, palette: &Palette) -> Element<Msg> {
    use wisp::prelude::*;
    let (w, h) = (el.width, el.height);
    let mut ring = Element::new(
        container(el)
            .border(2.0, crate::theme::color(palette.accent))
            .radius(4.0),
    );
    (ring.width, ring.height) = (w, h);
    ring
}

/// What a constructor gets: the widget's own config entry and the shell's
/// whole config, for the few widgets that read other sections (the
/// launcher's size, the desktop names).
pub struct Context<'a> {
    pub widget: &'a WidgetConfig,
    pub config: &'a Config,
}

impl Context<'_> {
    /// The widget's options as its own config type (serde defaults for
    /// anything missing). Unknown keys such as `plasma_plugin` are ignored
    /// unless the type denies them.
    pub fn options<T: serde::de::DeserializeOwned + Default>(&self) -> T {
        self.widget.parse().unwrap_or_else(|e| {
            eprintln!(
                "caelum-shell: {} options: {e}; using defaults",
                self.widget.kind
            );
            T::default()
        })
    }
}

/// Handed to [`Widget::view`] and [`Widget::popup`].
pub struct ViewCx<'a> {
    pub(crate) slot: usize,
    /// The user's colours, fonts and corner radius.
    pub palette: &'a Palette,
    pub edge: Edge,
    /// The panel's thickness in logical pixels.
    pub thickness: f32,
    pub desktop: &'a Desktop,
    /// Whether this widget's popup is open (to draw it pressed).
    pub popup_open: bool,
}

impl ViewCx<'_> {
    /// Wraps one of the widget's own messages for an element
    /// (`button(..).on_press(v.msg(Clicked))`).
    pub fn msg<T: Any + Send + Sync>(&self, m: T) -> Msg {
        Msg::Widget(self.slot, Arc::new(m))
    }

    /// Whether the panel runs along the top or bottom edge.
    pub fn horizontal(&self) -> bool {
        matches!(self.edge, Edge::Top | Edge::Bottom)
    }
}

/// What a widget asked of the shell, carried out after its method returns.
#[derive(Default)]
pub(crate) struct Effects {
    pub popup: Option<PopupOp>,
    pub osd: Option<crate::osd::Osd>,
    /// Surfaces opened (true) or closed (false) by this call.
    pub surfaces: Vec<(wisp::WindowId, bool)>,
}

/// What a widget asked the shell to do with its popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopupOp {
    Open,
    Close,
    Toggle,
    /// Close if open, then open again: new content, size or anchor.
    Reopen,
}

/// Handed to every [`Widget`] method that can cause effects.
pub struct WidgetCx<'a, 'b> {
    pub(crate) slot: usize,
    pub(crate) cx: &'a mut wisp::Ctx<'b, Msg>,
    pub(crate) outbox: &'a Outbox,
    pub(crate) effects: &'a mut Effects,
    /// The compositor's state.
    pub desktop: &'a Desktop,
    /// The widget's panel: its window in global logical pixels, and its
    /// edge (for apps that place a menu at a tray click).
    pub panel: wisp::Rect,
    pub edge: Edge,
}

impl WidgetCx<'_, '_> {
    /// Sends a request to the compositor (activate a window, switch desktop,
    /// show the desktop, run an action). Dropped while disconnected.
    pub fn request(&mut self, req: Request) {
        self.outbox.borrow_mut().push_back(req);
    }

    pub fn open_popup(&mut self) {
        self.effects.popup = Some(PopupOp::Open);
    }

    pub fn close_popup(&mut self) {
        self.effects.popup = Some(PopupOp::Close);
    }

    pub fn toggle_popup(&mut self) {
        self.effects.popup = Some(PopupOp::Toggle);
    }

    /// Shows the on-screen display (volume, microphone, brightness, media),
    /// replacing what it shows if it is already up. See [`crate::osd`].
    pub fn show_osd(&mut self, osd: crate::osd::Osd) {
        self.effects.osd = Some(osd);
    }

    /// Closes the popup if it is open and opens it again, reading
    /// [`Widget::popup_size`] and [`Widget::popup_anchor`] anew.
    pub fn reopen_popup(&mut self) {
        self.effects.popup = Some(PopupOp::Reopen);
    }

    /// Opens a surface of this widget's own besides its popup, such as a
    /// notification popup or a menu at the pointer. Its content comes from
    /// [`Widget::surface`]; messages from it reach [`Widget::update`].
    /// It stays until [`WidgetCx::close_surface`] or the compositor closes
    /// it ([`Widget::surface_closed`]).
    pub fn open_surface(&mut self, options: wisp::WindowOptions) -> wisp::WindowId {
        let id = self.cx.open_window(options);
        self.effects.surfaces.push((id, true));
        id
    }

    pub fn close_surface(&mut self, id: wisp::WindowId) {
        self.cx.close_window(id);
        self.effects.surfaces.push((id, false));
    }

    /// Delivers `msg` to this widget after `delay`. For periodic work, use
    /// [`Widget::needs`] instead so wakeups are shared.
    pub fn after<T: Any + Send + Sync>(&mut self, delay: Duration, msg: T) {
        self.cx.after(delay, Msg::Widget(self.slot, Arc::new(msg)));
    }

    /// Runs `f` on a background thread and delivers its result to this
    /// widget's [`Widget::update`].
    pub fn spawn<T: Any + Send + Sync>(&mut self, f: impl FnOnce() -> T + Send + 'static) {
        let slot = self.slot;
        self.cx.spawn(move || Msg::Widget(slot, Arc::new(f())));
    }

    /// A handle a long-lived thread can use to send this widget messages.
    pub fn proxy(&self) -> WidgetProxy {
        WidgetProxy {
            slot: self.slot,
            proxy: self.cx.proxy(),
        }
    }

    pub fn set_clipboard(&mut self, text: impl Into<String>) {
        self.cx.set_clipboard(text);
    }
}

/// Sends messages to one widget from any thread.
#[derive(Clone)]
pub struct WidgetProxy {
    slot: usize,
    proxy: wisp::Proxy<Msg>,
}

impl WidgetProxy {
    pub fn send<T: Any + Send + Sync>(&self, msg: T) {
        self.proxy.send(Msg::Widget(self.slot, Arc::new(msg)));
    }
}
