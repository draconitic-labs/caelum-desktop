//! `system_tray`: Plasma's system tray. One panel widget holding tray
//! items: the built-in ones named in the config (`items`), and every
//! StatusNotifierItem an application registers.
//!
//! An item implements [`TrayItem`] (only [`TrayItem::title`] and
//! [`TrayItem::icon`] are required) in its own file under this folder,
//! with `pub fn new(cx: &ItemContext) -> Box<dyn TrayItem>`, and is listed
//! in [`KINDS`] by the kind name the config uses.
//!
//! Placement follows Plasma: an item in `shown` is always in the panel, one
//! in `hidden` always behind the expander arrow, and any other item is in
//! the panel while its [`Status`] is `Active` or `NeedsAttention` and
//! behind the arrow while `Passive`. `Status::Hidden` is shown nowhere.
//! The arrow appears only while something is behind it, and opens a popup
//! listing those items; picking one shows its popup there with a back
//! button. Order: notifications first, then by category
//! ([`Category`]), then by title.

mod cell;
pub mod icon;
mod placeholder;

pub mod clipboard;
pub mod devices;
pub mod display;
pub mod dwell_clicker;
pub mod input_method;
pub mod kdeconnect;
pub mod media;
pub mod network;
pub mod nordvpn;
pub mod notifications;
pub mod sni;
pub mod vault;
pub mod volume;
pub mod weather;

pub use cell::Press;
pub use icon::Icon;

use crate::desktop::Desktop;
use crate::widget::{Context, Msg, Payload, ViewCx, Widget, WidgetCx, WidgetProxy, focus_ring};
use caelum_config::{Action, Config, WidgetConfig};
use caelum_ipc::{Event, Request};
use cell::Cell;
use serde::Deserialize;
use std::any::Any;
use std::cell::Cell as StdCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

/// Plasma's notification-area categories (`X-Plasma-NotificationAreaCategory`,
/// the StatusNotifierItem `Category`), in the tray's order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    #[default]
    Unknown,
    ApplicationStatus,
    Communications,
    SystemServices,
    Hardware,
}

impl Category {
    /// From the StatusNotifierItem `Category` property.
    pub fn from_sni(s: &str) -> Category {
        match s {
            "ApplicationStatus" => Category::ApplicationStatus,
            "Communications" => Category::Communications,
            "SystemServices" => Category::SystemServices,
            "Hardware" => Category::Hardware,
            _ => Category::Unknown,
        }
    }
}

/// Whether an item wants to be seen (Plasma's item status).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    /// Nothing to report: behind the expander arrow.
    Passive,
    /// In the panel.
    #[default]
    Active,
    /// In the panel, asking for attention.
    NeedsAttention,
    /// Nowhere, even when listed in `shown`.
    Hidden,
}

impl Status {
    /// From the StatusNotifierItem `Status` property.
    pub fn from_sni(s: &str) -> Status {
        match s {
            "Passive" => Status::Passive,
            "NeedsAttention" => Status::NeedsAttention,
            _ => Status::Active,
        }
    }
}

/// A hover tooltip: Plasma's main text and sub text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tooltip {
    pub title: String,
    pub text: String,
}

/// Identifies one item instance in the tray for the life of the tray.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ItemKey(u32);

/// A tray item: a built-in one (volume, clipboard, ...) or an
/// application's StatusNotifierItem. Every method runs on the UI thread
/// and must return quickly (see [`crate::Widget`]).
pub trait TrayItem {
    /// Its type, for [`crate::widget::timed`].
    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// The name in the expander list and tooltips ("Clipboard").
    fn title(&self) -> String;

    /// What the panel shows. [`TrayItem::view`] can replace it entirely.
    fn icon(&self) -> Icon;

    /// For ordering: Plasma's category of the applet this item replaces.
    fn category(&self) -> Category {
        Category::Unknown
    }

    /// Whether the item is in the panel, behind the arrow or nowhere
    /// (before the config's `shown` and `hidden`).
    fn status(&self) -> Status {
        Status::Active
    }

    /// A short text drawn over the icon's corner (an unread count).
    fn badge(&self) -> Option<String> {
        None
    }

    fn tooltip(&self) -> Option<Tooltip> {
        None
    }

    /// Custom panel content in place of the icon and badge (for an item
    /// that shows text, such as a temperature). It is centred in a cell of
    /// the tray's size; clicks still reach [`TrayItem::activate`] and the rest.
    fn view(&self, _v: &ItemView) -> Option<Element<Msg>> {
        None
    }

    /// Called once when the shell starts (or when a StatusNotifierItem
    /// appears): start bus services, subscriptions and threads here.
    fn init(&mut self, _cx: &mut ItemCx) {}

    /// One of the item's own messages (from its views, a timer, a thread
    /// or the bus), downcast with `msg.downcast_ref::<YourMsg>()`.
    fn update(&mut self, _msg: &(dyn Any + Send + Sync), _cx: &mut ItemCx) {}

    /// A compositor event (after `cx.desktop()` applied it).
    fn compositor(&mut self, _event: &Event, _cx: &mut ItemCx) {}

    /// A shell shortcut; return true if handled.
    fn action(&mut self, _action: &Action, _cx: &mut ItemCx) -> bool {
        false
    }

    /// Left click. The default toggles the item's popup.
    fn activate(&mut self, cx: &mut ItemCx) {
        cx.toggle_popup();
    }

    /// Middle click.
    fn secondary_activate(&mut self, _cx: &mut ItemCx) {}

    /// Right click.
    fn context_menu(&mut self, _cx: &mut ItemCx) {}

    /// The wheel over the item: `steps` notches, positive away from the
    /// user (up), as Qt and the StatusNotifierItem `Scroll` count them
    /// divided by 120.
    fn scroll(&mut self, _steps: f32, _horizontal: bool, _cx: &mut ItemCx) {}

    /// The item's popup content (Plasma's full representation), shown in
    /// the tray's popup while [`ItemCx::open_popup`] holds.
    fn popup(&self, _v: &ItemView) -> Option<Element<Msg>> {
        None
    }

    /// The popup's size; `None` is the tray's (432×432, Plasma's tray
    /// dialog in the user's config).
    fn popup_size(&self) -> Option<(f32, f32)> {
        None
    }

    /// Whether the popup points at this item's icon (menus) rather than at
    /// the whole tray (Plasma's tray dialog).
    fn popup_at_icon(&self) -> bool {
        false
    }

    /// The popup closed, for any reason.
    fn popup_closed(&mut self) {}

    /// Content of a surface the item opened with [`ItemCx::open_surface`].
    fn surface(&self, _id: WindowId, _v: &ItemView) -> Option<Element<Msg>> {
        None
    }

    /// The compositor closed one of the item's surfaces.
    fn surface_closed(&mut self, _id: WindowId, _cx: &mut ItemCx) {}

    /// A key no element handled in one of the item's surfaces.
    fn surface_key(&mut self, _id: WindowId, _key: &wisp::event::KeyEvent, _cx: &mut ItemCx) {}

    /// Zero-size elements laid out with the panel, for an item that needs
    /// to measure content (text) before opening a surface for it; see
    /// `notifications`. Nothing is drawn.
    fn measure(&self, _v: &ItemView) -> Option<Element<Msg>> {
        None
    }

    /// The id the config's `shown` and `hidden` lists use. Built-in items
    /// leave it to the tray (their kind name); StatusNotifierItems return
    /// their `Id` property.
    fn config_id(&self) -> Option<String> {
        None
    }
}

/// What an item's constructor gets.
pub struct ItemContext<'a> {
    /// The kind name from `items` ("clipboard").
    pub kind: &'a str,
    /// The tray's own config entry.
    pub widget: &'a WidgetConfig,
    pub config: &'a Config,
}

pub type Constructor = fn(&ItemContext) -> Box<dyn TrayItem>;

/// The built-in kinds, by the names the config's `items` uses (sorted).
pub const KINDS: &[(&str, Constructor)] = &[
    ("clipboard", clipboard::new),
    ("devices", devices::new),
    ("display", display::new),
    ("dwell_clicker", dwell_clicker::new),
    ("input_method", input_method::new),
    ("kdeconnect", kdeconnect::new),
    ("media", media::new),
    ("network", network::new),
    ("nordvpn", nordvpn::new),
    ("notifications", notifications::new),
    ("vault", vault::new),
    ("volume", volume::new),
    ("weather", weather::new),
];

/// A message for one item, carried through the tray widget's messages.
struct Routed {
    key: ItemKey,
    payload: Payload,
}

/// Handed to an item's views: [`ViewCx`] plus messages addressed to the
/// item.
pub struct ItemView<'a, 'v> {
    pub v: &'a ViewCx<'v>,
    key: ItemKey,
    /// Icon size in the panel, logical pixels.
    pub icon_size: f32,
}

impl<'v> std::ops::Deref for ItemView<'_, 'v> {
    type Target = ViewCx<'v>;
    fn deref(&self) -> &ViewCx<'v> {
        self.v
    }
}

impl ItemView<'_, '_> {
    /// Wraps one of the item's own messages for an element.
    pub fn msg<T: Any + Send + Sync>(&self, m: T) -> Msg {
        self.v.msg(Routed {
            key: self.key,
            payload: Arc::new(m),
        })
    }

    /// The theme colour as a wisp colour.
    pub fn color(&self, c: caelum_config::Color) -> Color {
        crate::theme::color(c)
    }

    /// The item's address, for callbacks that build messages later
    /// (`text_input(..).on_input(move |s| addr.msg(Typed(s)))`).
    pub fn addr(&self) -> ItemAddr {
        ItemAddr {
            slot: self.v.slot,
            key: self.key,
        }
    }
}

/// Builds messages for one item inside `'static` callbacks.
#[derive(Clone, Copy, Debug)]
pub struct ItemAddr {
    slot: usize,
    key: ItemKey,
}

impl ItemAddr {
    pub fn msg<T: Any + Send + Sync>(&self, m: T) -> Msg {
        Msg::Widget(
            self.slot,
            Arc::new(Routed {
                key: self.key,
                payload: Arc::new(m),
            }),
        )
    }
}

/// What an item asked of the tray's popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupAsk {
    Open,
    Close,
    Toggle,
}

/// Handed to every item method that can cause effects.
pub struct ItemCx<'a, 'w, 'b> {
    key: ItemKey,
    cx: &'a mut WidgetCx<'w, 'b>,
    popup: &'a mut Option<PopupAsk>,
    at: (i32, i32),
}

/// Where Plasma would put a popup for an item painted at `item` (panel
/// coordinates) in `panel` (global) on `edge` (`Plasmoid.popupPosition`,
/// which the tray passes to `Activate`, `SecondaryActivate` and
/// `ContextMenu`): the item's centre along the panel, at the panel's inner
/// edge, in global logical pixels. An item not in the panel (behind the
/// arrow) gets the panel's centre.
pub fn popup_point(panel: Rect, edge: caelum_config::Edge, item: Rect) -> (i32, i32) {
    use caelum_config::Edge;
    let item = if item.w > 0.0 && item.h > 0.0 {
        item
    } else {
        Rect::new(0.0, 0.0, panel.w, panel.h)
    };
    let (cx, cy) = (
        panel.x + item.x + item.w / 2.0,
        panel.y + item.y + item.h / 2.0,
    );
    let (x, y) = match edge {
        Edge::Bottom => (cx, panel.y),
        Edge::Top => (cx, panel.y + panel.h),
        Edge::Left => (panel.x + panel.w, cy),
        Edge::Right => (panel.x, cy),
    };
    (x.round() as i32, y.round() as i32)
}

impl ItemCx<'_, '_, '_> {
    /// Where an application should put what a click on this item opens,
    /// in global logical pixels ([`popup_point`]).
    pub fn at(&self) -> (i32, i32) {
        self.at
    }

    /// Sends a request to the compositor.
    pub fn request(&mut self, req: Request) {
        self.cx.request(req);
    }

    /// Shows this item's popup in the tray's popup.
    pub fn open_popup(&mut self) {
        *self.popup = Some(PopupAsk::Open);
    }

    pub fn close_popup(&mut self) {
        *self.popup = Some(PopupAsk::Close);
    }

    pub fn toggle_popup(&mut self) {
        *self.popup = Some(PopupAsk::Toggle);
    }

    /// Delivers `msg` to this item after `delay` (one-shot).
    pub fn after<T: Any + Send + Sync>(&mut self, delay: Duration, msg: T) {
        self.cx.after(
            delay,
            Routed {
                key: self.key,
                payload: Arc::new(msg),
            },
        );
    }

    /// Runs blocking `f` on a thread; its result arrives in `update`.
    pub fn spawn<T: Any + Send + Sync>(&mut self, f: impl FnOnce() -> T + Send + 'static) {
        let key = self.key;
        self.cx.spawn(move || Routed {
            key,
            payload: Arc::new(f()),
        });
    }

    /// A handle threads and bus tasks use to message this item.
    pub fn proxy(&self) -> ItemProxy {
        ItemProxy {
            key: self.key,
            proxy: self.cx.proxy(),
        }
    }

    pub fn set_clipboard(&mut self, text: impl Into<String>) {
        self.cx.set_clipboard(text);
    }

    /// A surface of the item's own (notification popups, a menu at the
    /// pointer); its content comes from [`TrayItem::surface`].
    pub fn open_surface(&mut self, options: WindowOptions) -> WindowId {
        self.cx.open_surface(options)
    }

    pub fn close_surface(&mut self, id: WindowId) {
        self.cx.close_surface(id);
    }

    pub fn desktop(&self) -> &Desktop {
        self.cx.desktop
    }
}

/// Sends messages to one item from any thread (`Clone + Send`).
#[derive(Clone)]
pub struct ItemProxy {
    key: ItemKey,
    proxy: WidgetProxy,
}

impl ItemProxy {
    pub fn send<T: Any + Send + Sync>(&self, msg: T) {
        self.proxy.send(Routed {
            key: self.key,
            payload: Arc::new(msg),
        });
    }
}

/// The tray's options (`[[panel.widget]]` with `kind = "system_tray"`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Built-in items, by kind.
    pub items: Vec<String>,
    /// Ids always behind the arrow.
    pub hidden: Vec<String>,
    /// Ids always in the panel.
    pub shown: Vec<String>,
    /// Icon size in the panel (Plasma's `smallMedium`).
    pub icon_size: Option<f32>,
    /// Space around each icon along the panel (Plasma: 2 × smallSpacing).
    pub icon_spacing: Option<f32>,
    /// Serve `org.kde.StatusNotifierWatcher` (default true). Off, the tray
    /// only hosts, through whichever watcher another program runs.
    pub watcher: Option<bool>,
}

/// Where an item goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Panel,
    BehindArrow,
    Nowhere,
}

/// Plasma's effective status: `shown` and `hidden` override the item's
/// own status, except that `Hidden` is final.
pub fn placement(id: &str, status: Status, o: &Options) -> Placement {
    if status == Status::Hidden {
        Placement::Nowhere
    } else if o.shown.iter().any(|s| s == id) {
        Placement::Panel
    } else if o.hidden.iter().any(|s| s == id) || status == Status::Passive {
        Placement::BehindArrow
    } else {
        Placement::Panel
    }
}

struct Entry {
    key: ItemKey,
    /// The kind for built-ins; for StatusNotifierItems, `config_id()`.
    kind: String,
    item: Box<dyn TrayItem>,
    rect: Rc<StdCell<Rect>>,
}

impl Entry {
    fn id(&self) -> String {
        self.item.config_id().unwrap_or_else(|| self.kind.clone())
    }
}

/// What the tray's popup shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Item(ItemKey),
    /// The expander's list of hidden items.
    Hidden,
    /// An item opened from the hidden list (with a back button).
    HiddenItem(ItemKey),
}

/// The tray's own messages.
enum TrayMsg {
    Press(ItemKey, Press),
    Wheel(ItemKey, f32, f32),
    Expander,
    Back,
    /// A press on an item in the hidden list.
    ListPress(ItemKey, Press),
}

const DEFAULT_POPUP: (f32, f32) = (432.0, 432.0);

pub struct Tray {
    options: Options,
    entries: Vec<Entry>,
    next_key: u32,
    shown: Option<Shown>,
    /// Whether the shell has our popup open.
    popup_open: bool,
    /// A reopen (new size or anchor) is under way: the `popup_closed` it
    /// causes keeps `shown`, which the reopened popup shows.
    reopen_pending: bool,
    expander_rect: Rc<StdCell<Rect>>,
    sni: sni::Host,
    /// The StatusNotifierItems in `entries`, by service.
    sni_keys: Vec<(String, ItemKey)>,
    icon_size: f32,
    spacing: f32,
    /// The panel cell with the panel focus (Meta+Alt+P), the expander last.
    focus: Option<usize>,
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    Box::new(Tray::new(cx))
}

impl Tray {
    pub fn new(cx: &Context) -> Tray {
        let options: Options = cx.options();
        let mut tray = Tray {
            icon_size: options.icon_size.unwrap_or(22.0),
            spacing: options.icon_spacing.unwrap_or(8.0),
            options,
            entries: Vec::new(),
            next_key: 1,
            shown: None,
            popup_open: false,
            reopen_pending: false,
            expander_rect: Rc::default(),
            sni: sni::Host::default(),
            sni_keys: Vec::new(),
            focus: None,
        };
        for kind in tray.options.items.clone() {
            let ictx = ItemContext {
                kind: &kind,
                widget: cx.widget,
                config: cx.config,
            };
            let item = match KINDS.iter().find(|(k, _)| *k == kind) {
                Some((_, new)) => new(&ictx),
                None => Box::new(placeholder::Placeholder::unknown(&kind)),
            };
            tray.insert(kind, item);
        }
        tray
    }

    /// Adds an item; returns its key.
    fn insert(&mut self, kind: String, item: Box<dyn TrayItem>) -> ItemKey {
        let key = ItemKey(self.next_key);
        self.next_key += 1;
        self.entries.push(Entry {
            key,
            kind,
            item,
            rect: Rc::default(),
        });
        key
    }

    fn entry(&self, key: ItemKey) -> Option<&Entry> {
        self.entries.iter().find(|e| e.key == key)
    }

    /// Keys of the items in `placement`, in Plasma's order.
    fn ordered(&self, want: Placement) -> Vec<ItemKey> {
        let mut v: Vec<(bool, Category, String, ItemKey)> = self
            .entries
            .iter()
            .filter(|e| placement(&e.id(), e.item.status(), &self.options) == want)
            .map(|e| {
                (
                    e.kind != "notifications",
                    e.item.category(),
                    e.item.title().to_lowercase(),
                    e.key,
                )
            })
            .collect();
        v.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
        v.into_iter().map(|t| t.3).collect()
    }

    /// Calls `f` on one item with an item context, then carries out what
    /// it asked of the popup.
    fn with_item(
        &mut self,
        key: ItemKey,
        cx: &mut WidgetCx,
        f: impl FnOnce(&mut dyn TrayItem, &mut ItemCx) -> bool,
    ) -> bool {
        let Some(e) = self.entries.iter_mut().find(|e| e.key == key) else {
            return false;
        };
        let mut ask = None;
        let at = popup_point(cx.panel, cx.edge, e.rect.get());
        let done = {
            let mut icx = ItemCx {
                key,
                cx,
                popup: &mut ask,
                at,
            };
            let name = e.item.name();
            crate::widget::timed(name, || f(e.item.as_mut(), &mut icx))
        };
        if let Some(ask) = ask {
            self.popup_ask(key, ask, cx);
        }
        done
    }

    fn popup_ask(&mut self, key: ItemKey, ask: PopupAsk, cx: &mut WidgetCx) {
        let showing = self.popup_open
            && matches!(self.shown, Some(Shown::Item(k) | Shown::HiddenItem(k)) if k == key);
        match (ask, showing) {
            (PopupAsk::Close | PopupAsk::Toggle, true) => cx.close_popup(),
            (PopupAsk::Close, false) => {}
            // Asked again while showing: its size may have changed (a tab
            // with a taller view), so show it again; `show` reopens only
            // when the size or anchor differs.
            (PopupAsk::Open, true) => {
                if let Some(current) = self.shown {
                    self.show(current, cx);
                }
            }
            (PopupAsk::Open | PopupAsk::Toggle, false) => {
                // From the hidden list, the item opens in its place.
                let next = match self.shown {
                    Some(Shown::Hidden) if self.popup_open => Shown::HiddenItem(key),
                    _ => Shown::Item(key),
                };
                self.show(next, cx);
            }
        }
    }

    /// Shows `next` in the popup, reopening it when the size or the
    /// anchor changes.
    fn show(&mut self, next: Shown, cx: &mut WidgetCx) {
        let prev = self.shown;
        let before = prev.map(|s| (self.size_of(s), self.anchor_of(s)));
        // The item being replaced is told its popup closed (it may stop a
        // stream subscription or a scan).
        if self.popup_open && prev != Some(next) {
            self.item_popup_closed(prev);
        }
        self.shown = Some(next);
        let after = (self.size_of(next), self.anchor_of(next));
        self.reopen_pending = false;
        if !self.popup_open {
            cx.open_popup();
        } else if before != Some(after) {
            self.reopen_pending = true;
            cx.reopen_popup();
        }
        self.popup_open = true;
    }

    fn item_popup_closed(&mut self, shown: Option<Shown>) {
        if let Some(Shown::Item(k) | Shown::HiddenItem(k)) = shown
            && let Some(e) = self.entries.iter_mut().find(|e| e.key == k)
        {
            e.item.popup_closed();
        }
    }

    fn size_of(&self, s: Shown) -> (u32, u32) {
        let (w, h) = match s {
            Shown::Item(k) | Shown::HiddenItem(k) => self
                .entry(k)
                .and_then(|e| e.item.popup_size())
                .unwrap_or(DEFAULT_POPUP),
            Shown::Hidden => DEFAULT_POPUP,
        };
        (w.to_bits(), h.to_bits())
    }

    fn anchor_of(&self, s: Shown) -> Option<ItemKey> {
        match s {
            Shown::Item(k) if self.entry(k).is_some_and(|e| e.item.popup_at_icon()) => Some(k),
            _ => None,
        }
    }

    fn item_view<'a, 'v>(&self, v: &'a ViewCx<'v>, key: ItemKey) -> ItemView<'a, 'v> {
        ItemView {
            v,
            key,
            icon_size: self.icon_size,
        }
    }

    /// The items shown in the panel, in order.
    fn panel_keys(&self) -> Vec<ItemKey> {
        self.ordered(Placement::Panel)
            .into_iter()
            .filter(|k| self.entry(*k).is_some())
            .collect()
    }

    /// One item's panel cell.
    fn cell(&self, v: &ViewCx, e: &Entry, active: bool) -> Element<Msg> {
        let iv = self.item_view(v, e.key);
        let content = e
            .item
            .view(&iv)
            .unwrap_or_else(|| icon_with_badge(&e.item.icon(), e.item.badge(), self.icon_size, v));
        let key = e.key;
        let (along, across) = (self.icon_size + self.spacing, v.thickness);
        let (w, h) = if v.horizontal() {
            (along, across)
        } else {
            (across, along)
        };
        let slot = v.slot;
        // Plasma's tray tooltips (`StatusNotifierItem`'s main and sub text,
        // an applet's own); none while this item's popup is open.
        let tip = e
            .item
            .tooltip()
            .filter(|_| !active)
            .map(|t| wisp::ui::Tooltip::new(t.title, t.text))
            .unwrap_or_default();
        let el = Cell::new(content)
            .on_press(move |p| tray_msg(slot, TrayMsg::Press(key, p)))
            .on_wheel(move |dx, dy| tray_msg(slot, TrayMsg::Wheel(key, dx, dy)))
            .active(active)
            .highlight(
                crate::theme::color(v.palette.text),
                v.palette.corner_radius.min(6.0),
            )
            .el()
            .width(Length::Px(w))
            .height(Length::Px(h))
            .tooltip(tip);
        crate::popup::Probe::wrap(el, e.rect.clone())
    }

    fn expander(&self, v: &ViewCx) -> Element<Msg> {
        let open = self.popup_open && self.shown.is_some();
        // Plasma's arrow points away from the panel edge while closed.
        let kind = match (v.edge, open) {
            (caelum_config::Edge::Bottom, false) | (caelum_config::Edge::Top, true) => {
                IconKind::ChevronUp
            }
            (caelum_config::Edge::Top, false) | (caelum_config::Edge::Bottom, true) => {
                IconKind::ChevronDown
            }
            (caelum_config::Edge::Left, false) | (caelum_config::Edge::Right, true) => {
                IconKind::ChevronRight
            }
            (caelum_config::Edge::Right, false) | (caelum_config::Edge::Left, true) => {
                IconKind::ChevronLeft
            }
        };
        let slot = v.slot;
        let glyph = icon(kind)
            .size(16.0)
            .color(crate::theme::color(v.palette.text));
        let (along, across) = (self.icon_size + self.spacing, v.thickness);
        let (w, h) = if v.horizontal() {
            (along, across)
        } else {
            (across, along)
        };
        let el = Cell::new(glyph)
            .on_press(move |_| tray_msg(slot, TrayMsg::Expander))
            .active(
                matches!(self.shown, Some(Shown::Hidden | Shown::HiddenItem(_))) && self.popup_open,
            )
            .highlight(
                crate::theme::color(v.palette.text),
                v.palette.corner_radius.min(6.0),
            )
            .el()
            .width(Length::Px(w))
            .height(Length::Px(h));
        crate::popup::Probe::wrap(el, self.expander_rect.clone())
    }

    /// The expander's popup: hidden items as a grid of icons with titles.
    fn hidden_list(&self, v: &ViewCx) -> Element<Msg> {
        let keys = self.ordered(Placement::BehindArrow);
        let fg = crate::theme::color(v.palette.text);
        if keys.is_empty() {
            return Element::new(
                container(
                    text("No hidden icons").color(crate::theme::color(v.palette.text_inactive)),
                )
                .center(),
            )
            .fill();
        }
        let cells: Vec<Element<Msg>> = keys
            .iter()
            .filter_map(|&k| self.entry(k))
            .map(|e| {
                let img = e.item.icon().image(32);
                let pic: Element<Msg> = match img {
                    Some(i) => Element::new(image(&i))
                        .width(Length::Px(32.0))
                        .height(Length::Px(32.0)),
                    None => gap(32.0),
                };
                let label = text(e.item.title()).size(12.0).color(fg);
                let body = col![pic, label].gap(4.0).align(Align::Center);
                let (key, slot) = (e.key, v.slot);
                Cell::new(body)
                    .on_press(move |p| tray_msg(slot, TrayMsg::ListPress(key, p)))
                    .highlight(fg, v.palette.corner_radius)
                    .el()
                    .width(Length::Px(96.0))
                    .height(Length::Px(80.0))
            })
            .collect();
        let grid = row(cells).wrap().gap(4.0);
        Element::new(scroll(Element::new(grid).fill_width())).fill()
    }

    /// The header above an item opened from the hidden list.
    fn back_header(&self, v: &ViewCx, title: String) -> Element<Msg> {
        let back = button(icon(IconKind::ChevronLeft).size(16.0))
            .ghost()
            .padding(4.0)
            .on_press(v.msg(TrayMsg::Back));
        row![back, text(title).bold()]
            .gap(6.0)
            .align(Align::Center)
            .into()
    }

    fn panel_measures(&self, v: &ViewCx) -> Vec<Element<Msg>> {
        self.entries
            .iter()
            .filter_map(|e| e.item.measure(&self.item_view(v, e.key)))
            .collect()
    }

    fn keys(&self) -> Vec<ItemKey> {
        self.entries.iter().map(|e| e.key).collect()
    }
}

/// A tray message for an element callback (which outlives the `ViewCx`).
fn tray_msg(slot: usize, m: TrayMsg) -> Msg {
    Msg::Widget(slot, Arc::new(m))
}

/// An icon at `size` with an optional badge over its bottom-right corner.
pub fn icon_with_badge(icon: &Icon, badge: Option<String>, size: f32, v: &ViewCx) -> Element<Msg> {
    let px = size.round() as u32;
    let pic: Element<Msg> = match icon.image(px) {
        Some(img) => Element::new(image(&img))
            .width(Length::Px(size))
            .height(Length::Px(size)),
        None => gap(size),
    };
    let Some(b) = badge else { return pic };
    let chip = container(
        text(b)
            .size(9.0)
            .bold()
            .color(crate::theme::color(v.palette.selection_text)),
    )
    .padding((3.0, 0.0))
    .background(crate::theme::color(v.palette.accent))
    .radius(6.0);
    Element::new(stack![pic, chip].align(Align::End, Align::End))
        .width(Length::Px(size + 4.0))
        .height(Length::Px(size + 2.0))
}

impl Widget for Tray {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let mut cells: Vec<Element<Msg>> = self
            .ordered(Placement::Panel)
            .into_iter()
            .filter_map(|k| self.entry(k))
            .map(|e| {
                let active = self.popup_open && self.shown == Some(Shown::Item(e.key));
                self.cell(v, e, active)
            })
            .collect();
        if !self.ordered(Placement::BehindArrow).is_empty() {
            cells.push(self.expander(v));
        }
        if let Some(i) = self.focus.filter(|i| *i < cells.len()) {
            let el = std::mem::replace(&mut cells[i], gap(0.0));
            cells[i] = focus_ring(el, v.palette);
        }
        let line = if v.horizontal() {
            row(cells)
        } else {
            column(cells)
        }
        .align(Align::Center);
        let measures = self.panel_measures(v);
        if measures.is_empty() {
            return Element::new(line).fill_height();
        }
        // Zero-size measuring elements ride along in a stack.
        let mut layers = vec![Element::new(line)];
        layers.extend(measures);
        Element::new(stack(layers)).fill_height()
    }

    // Each icon, then the expander, takes the panel focus in turn; Enter
    // or Space is a left click (Plasma's `AbstractItem`).
    fn focus_items(&self, _desktop: &Desktop) -> usize {
        self.panel_keys().len() + usize::from(!self.ordered(Placement::BehindArrow).is_empty())
    }

    fn focus_item(&mut self, item: Option<usize>) {
        self.focus = item;
    }

    fn focus_activate(&mut self, item: usize, cx: &mut WidgetCx) {
        let keys = self.panel_keys();
        match keys.get(item) {
            Some(&key) => self.update(&TrayMsg::Press(key, Press::Left), cx),
            None if item == keys.len() => self.update(&TrayMsg::Expander, cx),
            None => {}
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if let Some(r) = msg.downcast_ref::<Routed>() {
            let payload = r.payload.clone();
            self.with_item(r.key, cx, |item, icx| {
                item.update(&*payload, icx);
                false
            });
            return;
        }
        if let Some(ev) = msg.downcast_ref::<sni::HostEvent>() {
            match ev {
                sni::HostEvent::Added(service) => {
                    if self.sni_keys.iter().any(|(s, _)| s == service) {
                        return;
                    }
                    let key = ItemKey(self.next_key);
                    let proxy = ItemProxy {
                        key,
                        proxy: cx.proxy(),
                    };
                    let item = sni::Item::new(service.clone(), proxy);
                    self.insert(String::new(), Box::new(item));
                    self.sni_keys.push((service.clone(), key));
                    self.with_item(key, cx, |item, icx| {
                        item.init(icx);
                        false
                    });
                }
                sni::HostEvent::Removed(service) => {
                    let Some(i) = self.sni_keys.iter().position(|(s, _)| s == service) else {
                        return;
                    };
                    let (_, key) = self.sni_keys.remove(i);
                    if self.popup_open
                        && matches!(self.shown, Some(Shown::Item(k) | Shown::HiddenItem(k)) if k == key)
                    {
                        cx.close_popup();
                    }
                    self.entries.retain(|e| e.key != key);
                }
            }
            return;
        }
        let Some(m) = msg.downcast_ref::<TrayMsg>() else {
            return;
        };
        match *m {
            TrayMsg::Press(key, press) | TrayMsg::ListPress(key, press) => {
                let from_list = matches!(m, TrayMsg::ListPress(..));
                self.with_item(key, cx, |item, icx| {
                    match press {
                        Press::Left => item.activate(icx),
                        Press::Middle => item.secondary_activate(icx),
                        Press::Right => item.context_menu(icx),
                    }
                    false
                });
                // An item without a popup, picked from the list, is done.
                if from_list && press == Press::Left && self.shown == Some(Shown::Hidden) {
                    cx.close_popup();
                }
            }
            TrayMsg::Wheel(key, dx, dy) => {
                let (steps, horizontal) = if dy.abs() >= dx.abs() {
                    (-dy / 48.0, false)
                } else {
                    (-dx / 48.0, true)
                };
                self.with_item(key, cx, |item, icx| {
                    item.scroll(steps, horizontal, icx);
                    false
                });
            }
            TrayMsg::Expander => {
                if self.popup_open
                    && matches!(self.shown, Some(Shown::Hidden | Shown::HiddenItem(_)))
                {
                    cx.close_popup();
                } else {
                    self.show(Shown::Hidden, cx);
                }
            }
            TrayMsg::Back => {
                if self.popup_open && matches!(self.shown, Some(Shown::HiddenItem(_))) {
                    if let Some(Shown::HiddenItem(k)) = self.shown {
                        self.with_item(k, cx, |item, _| {
                            item.popup_closed();
                            false
                        });
                    }
                    self.show(Shown::Hidden, cx);
                }
            }
        }
    }

    fn init(&mut self, cx: &mut WidgetCx) {
        let proxy = cx.proxy();
        self.sni.start(
            move |ev| proxy.send(ev),
            self.options.watcher.unwrap_or(true),
        );
        for k in self.keys() {
            self.with_item(k, cx, |item, icx| {
                item.init(icx);
                false
            });
        }
    }

    fn compositor(&mut self, event: &Event, cx: &mut WidgetCx) {
        for k in self.keys() {
            self.with_item(k, cx, |item, icx| {
                item.compositor(event, icx);
                false
            });
        }
    }

    fn action(&mut self, action: &Action, cx: &mut WidgetCx) -> bool {
        self.keys()
            .into_iter()
            .any(|k| self.with_item(k, cx, |item, icx| item.action(action, icx)))
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        match self.shown? {
            Shown::Hidden => Some(self.hidden_list(v)),
            Shown::Item(k) => {
                let e = self.entry(k)?;
                e.item.popup(&self.item_view(v, k))
            }
            Shown::HiddenItem(k) => {
                let e = self.entry(k)?;
                let body = e.item.popup(&self.item_view(v, k))?;
                Some(
                    col![self.back_header(v, e.item.title()), body.fill()]
                        .gap(6.0)
                        .into(),
                )
            }
        }
    }

    fn popup_size(&self) -> (f32, f32) {
        let (w, h) = self.shown.map_or(
            (DEFAULT_POPUP.0.to_bits(), DEFAULT_POPUP.1.to_bits()),
            |s| self.size_of(s),
        );
        (f32::from_bits(w), f32::from_bits(h))
    }

    fn popup_anchor(&self) -> Option<Rect> {
        let k = self.anchor_of(self.shown?)?;
        Some(self.entry(k)?.rect.get())
    }

    fn popup_closed(&mut self) {
        if std::mem::take(&mut self.reopen_pending) {
            return;
        }
        self.popup_open = false;
        let shown = self.shown.take();
        self.item_popup_closed(shown);
    }

    fn surface(&self, id: WindowId, v: &ViewCx) -> Option<Element<Msg>> {
        self.entries
            .iter()
            .find_map(|e| e.item.surface(id, &self.item_view(v, e.key)))
    }

    fn surface_closed(&mut self, id: WindowId, cx: &mut WidgetCx) {
        let keys: Vec<ItemKey> = self.entries.iter().map(|e| e.key).collect();
        for k in keys {
            self.with_item(k, cx, |item, icx| {
                item.surface_closed(id, icx);
                false
            });
        }
    }

    fn surface_key(&mut self, id: WindowId, key: &wisp::event::KeyEvent, cx: &mut WidgetCx) {
        for k in self.keys() {
            self.with_item(k, cx, |item, icx| {
                item.surface_key(id, key, icx);
                false
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_unique_and_sorted() {
        assert!(KINDS.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn shown_and_hidden_override_status_but_not_hidden_status() {
        let o = Options {
            hidden: vec!["volume".into()],
            shown: vec![
                "clipboard".into(),
                "Xwayland Video Bridge_pipewireToXProxy".into(),
            ],
            ..Options::default()
        };
        use Placement::*;
        assert_eq!(placement("volume", Status::Active, &o), BehindArrow);
        assert_eq!(placement("volume", Status::NeedsAttention, &o), BehindArrow);
        assert_eq!(placement("clipboard", Status::Passive, &o), Panel);
        assert_eq!(placement("clipboard", Status::Hidden, &o), Nowhere);
        assert_eq!(placement("network", Status::Passive, &o), BehindArrow);
        assert_eq!(placement("network", Status::Active, &o), Panel);
        assert_eq!(placement("network", Status::NeedsAttention, &o), Panel);
        assert_eq!(
            placement(
                "Xwayland Video Bridge_pipewireToXProxy",
                Status::Passive,
                &o
            ),
            Panel
        );
    }
}
