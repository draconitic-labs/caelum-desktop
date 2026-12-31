//! StatusNotifierItem: the watcher (`org.kde.StatusNotifierWatcher`), the
//! host, and the tray item for each application's item (the KDE/freedesktop
//! specification, as Plasma implements it).
//!
//! The host follows whichever watcher owns the name: the shell's own
//! ([`watcher`]) in a Caelum session, kded6's or another program's
//! otherwise. Each item fetches its properties once (`GetAll`) and then only
//! what a signal names; pixmaps go through the tray's
//! hash-keyed cache (B4); its menu is fetched only when opened (B2).

pub mod menu;
pub mod watcher;

use super::icon::{Icon, PixmapCache};
use super::{Category, ItemCx, ItemProxy, ItemView, Status, Tooltip, TrayItem};
use crate::bus::{self, Bus, Task};
use crate::widget::Msg;
use futures_lite::StreamExt;
use menu::{MenuMsg, MenuPress, Node};
use std::any::Any;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use wisp::prelude::*;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{MatchRule, MessageStream};

const ITEM_IFACES: [&str; 2] = [
    "org.kde.StatusNotifierItem",
    "org.freedesktop.StatusNotifierItem",
];

/// What the host tells the tray.
pub enum HostEvent {
    /// A StatusNotifierItem appeared: its id (`bus name/path`).
    Added(String),
    Removed(String),
}

/// Runs the watcher (if asked and allowed) and follows the watcher's items.
#[derive(Default)]
pub struct Host {
    task: Option<Task<()>>,
}

impl Host {
    pub fn start(
        &mut self,
        deliver: impl Fn(HostEvent) + Send + Sync + 'static,
        serve_watcher: bool,
    ) {
        // systemd readiness waits until the watcher name is ours or refused
        // (the gate drops with an early return too).
        let gate = serve_watcher.then(|| crate::ready::gate(watcher::NAME));
        self.task = Some(bus::spawn(run_host(Arc::new(deliver), gate)));
    }
}

async fn run_host(deliver: Arc<dyn Fn(HostEvent) + Send + Sync>, gate: Option<crate::ready::Gate>) {
    let Ok(conn) = bus::connection(Bus::Session).await else {
        return;
    };
    // Listen before anything can be registered.
    let listen = |member: &'static str| {
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(watcher::IFACE)
            .and_then(|b| b.member(member))
            .map(|b| b.build())
    };
    let (Ok(reg), Ok(unreg)) = (
        listen("StatusNotifierItemRegistered"),
        listen("StatusNotifierItemUnregistered"),
    ) else {
        return;
    };
    let (Ok(mut reg), Ok(mut unreg)) = (
        MessageStream::for_match_rule(reg, &conn, Some(64)).await,
        MessageStream::for_match_rule(unreg, &conn, Some(64)).await,
    ) else {
        return;
    };
    if let Some(gate) = gate {
        watcher::run().await;
        drop(gate);
    }
    let host_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
    let _ = bus::request_name(Bus::Session, &host_name).await;

    // Whenever a watcher appears (ours, kded6's, a restarted one), register
    // with it and take its current items; when it goes, its items go.
    let known: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let (d, k, h) = (deliver.clone(), known.clone(), host_name.clone());
    let _watch = bus::watch_name(Bus::Session, watcher::NAME, move |owner| {
        let (d, k, h) = (d.clone(), k.clone(), h.clone());
        bus::spawn(async move {
            let items = match owner {
                Some(_) => register_with_watcher(&h).await,
                None => Vec::new(),
            };
            let mut known = k.lock().unwrap_or_else(|e| e.into_inner());
            for gone in known.iter().filter(|i| !items.contains(i)) {
                d(HostEvent::Removed(gone.clone()));
            }
            for new in items.iter().filter(|i| !known.contains(i)) {
                d(HostEvent::Added(new.clone()));
            }
            *known = items;
        })
        .detach();
    });
    let id_of = |m: &zbus::Message| m.body().deserialize::<String>().ok();
    loop {
        futures_lite::future::or(
            async {
                if let Some(Ok(m)) = reg.next().await
                    && let Some(id) = id_of(&m)
                {
                    let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
                    if !known.contains(&id) {
                        known.push(id.clone());
                        deliver(HostEvent::Added(id));
                    }
                }
            },
            async {
                if let Some(Ok(m)) = unreg.next().await
                    && let Some(id) = id_of(&m)
                {
                    known
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .retain(|k| k != &id);
                    deliver(HostEvent::Removed(id));
                }
            },
        )
        .await;
    }
}

/// `RegisterStatusNotifierHost`, then the watcher's current items.
async fn register_with_watcher(host: &str) -> Vec<String> {
    let Ok(conn) = bus::connection(Bus::Session).await else {
        return Vec::new();
    };
    let _ = conn
        .call_method(
            Some(watcher::NAME),
            watcher::PATH,
            Some(watcher::IFACE),
            "RegisterStatusNotifierHost",
            &(host,),
        )
        .await;
    let Ok(reply) = conn
        .call_method(
            Some(watcher::NAME),
            watcher::PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(watcher::IFACE, "RegisteredStatusNotifierItems"),
        )
        .await
    else {
        return Vec::new();
    };
    let body = reply.body();
    let Ok(v) = body.deserialize::<Value>() else {
        return Vec::new();
    };
    Vec::<String>::try_from(unwrap(v)).unwrap_or_default()
}

fn unwrap(v: Value<'_>) -> Value<'_> {
    match v {
        Value::Value(b) => unwrap(*b),
        other => other,
    }
}

/// One pixmap frame, chosen and hashed on the bus thread.
#[derive(Clone)]
pub struct Frame {
    /// Hash of the size and bytes: the image cache key.
    pub key: u64,
    pub width: i32,
    pub height: i32,
    pub argb: Arc<Vec<u8>>,
}

/// Pixmaps are fetched for this size; the panel draws them at 22 px and
/// the hidden list at 32 px.
const PIXMAP_SIZE: i32 = 32;

/// Picks the best frame of an `a(iiay)` value: the smallest at least
/// `want` px, else the largest. Frames over 1024 px are ignored.
fn best_frame(v: &Value, want: i32) -> Option<Frame> {
    let Value::Array(a) = unwrap_ref(v) else {
        return None;
    };
    let mut cands: Vec<(i32, i32, &[Value])> = Vec::new();
    for e in a.inner() {
        if let Value::Structure(s) = unwrap_ref(e)
            && let [Value::I32(w), Value::I32(h), Value::Array(bytes)] = s.fields()
            && *w > 0
            && *h > 0
            && *w <= 1024
            && *h <= 1024
            && bytes.len() >= (*w as usize) * (*h as usize) * 4
        {
            cands.push((*w, *h, bytes.inner()));
        }
    }
    let best = cands
        .iter()
        .filter(|c| c.0.min(c.1) >= want)
        .min_by_key(|c| c.0 * c.1)
        .or_else(|| cands.iter().max_by_key(|c| c.0 * c.1))?;
    let n = (best.0 * best.1 * 4) as usize;
    let argb: Vec<u8> = best.2[..n]
        .iter()
        .map(|b| match b {
            Value::U8(x) => *x,
            _ => 0,
        })
        .collect();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (best.0, best.1).hash(&mut h);
    argb.hash(&mut h);
    Some(Frame {
        key: h.finish(),
        width: best.0,
        height: best.1,
        argb: Arc::new(argb),
    })
}

fn unwrap_ref<'a, 'b>(v: &'b Value<'a>) -> &'b Value<'a> {
    match v {
        Value::Value(b) => unwrap_ref(b),
        other => other,
    }
}

fn string(v: &Value) -> String {
    match unwrap_ref(v) {
        Value::Str(s) => s.to_string(),
        Value::ObjectPath(p) => p.to_string(),
        _ => String::new(),
    }
}

/// An icon as an item describes it: a name, a pixmap, or both.
#[derive(Clone, Default)]
pub struct IconSpec {
    pub name: String,
    pub frame: Option<Frame>,
}

/// Properties fetched on the bus thread for the UI (`None`: not fetched).
#[derive(Clone, Default)]
pub struct Props {
    pub id: Option<String>,
    pub title: Option<String>,
    pub category: Option<String>,
    pub status: Option<String>,
    pub icon: Option<IconSpec>,
    pub attention: Option<IconSpec>,
    pub overlay: Option<IconSpec>,
    pub tooltip: Option<(String, String)>,
    pub item_is_menu: Option<bool>,
    pub menu: Option<String>,
    pub theme_path: Option<String>,
}

impl Props {
    fn from_map(map: &HashMap<String, OwnedValue>) -> Props {
        let s = |k: &str| map.get(k).map(|v| string(v));
        let icon = |name: &str, pix: &str| {
            (map.contains_key(name) || map.contains_key(pix)).then(|| IconSpec {
                name: s(name).unwrap_or_default(),
                frame: map.get(pix).and_then(|v| best_frame(v, PIXMAP_SIZE)),
            })
        };
        Props {
            id: s("Id"),
            title: s("Title"),
            category: s("Category"),
            status: s("Status"),
            icon: icon("IconName", "IconPixmap"),
            attention: icon("AttentionIconName", "AttentionIconPixmap"),
            overlay: icon("OverlayIconName", "OverlayIconPixmap"),
            tooltip: map.get("ToolTip").and_then(|v| tooltip(v)),
            item_is_menu: map.get("ItemIsMenu").and_then(|v| match unwrap_ref(v) {
                Value::Bool(b) => Some(*b),
                _ => None,
            }),
            menu: s("Menu"),
            theme_path: s("IconThemePath"),
        }
    }

    /// Fills in what `other` has.
    fn merge(&mut self, other: Props) {
        macro_rules! take {
            ($($f:ident),*) => { $( if other.$f.is_some() { self.$f = other.$f; } )* };
        }
        take!(
            id,
            title,
            category,
            status,
            icon,
            attention,
            overlay,
            tooltip,
            item_is_menu,
            menu,
            theme_path
        );
    }
}

/// `(sa(iiay)ss)`: icon name, pixmap, title, description (rich text
/// allowed; tags are dropped).
fn tooltip(v: &Value) -> Option<(String, String)> {
    let Value::Structure(s) = unwrap_ref(v) else {
        return None;
    };
    let f = s.fields();
    Some((
        f.get(2).map(string).unwrap_or_default(),
        f.get(3).map(|d| strip_tags(&string(d))).unwrap_or_default(),
    ))
}

/// Drops HTML tags and decodes the common entities (tooltips and
/// notification bodies use a small rich-text subset).
pub fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    let mut tag = String::new();
    for c in s.chars() {
        match (in_tag, c) {
            (false, '<') => {
                in_tag = true;
                tag.clear();
            }
            (true, '>') => {
                in_tag = false;
                let t = tag.trim_start_matches('/').to_ascii_lowercase();
                if t.starts_with("br") || (t.starts_with('p') && tag.starts_with('/')) {
                    out.push('\n');
                }
            }
            (true, c) => tag.push(c),
            (false, c) => out.push(c),
        }
    }
    decode_entities(out.trim())
}

/// `&amp;` `&lt;` `&gt;` `&quot;` `&apos;` `&#39;` `&#x27;` `&nbsp;`.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16)
                .ok()
                .and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Bus-side results for one item.
enum ItemMsg {
    Props(Box<Props>),
    Status(String),
    ThemePath(String),
    /// `Activate` failed (no such method): show the menu instead.
    ActivateFailed,
    Menu(MenuMsg),
}

/// Signals that name properties to refetch.
fn refetch_for(member: &str) -> &'static [&'static str] {
    match member {
        "NewTitle" => &["Title"],
        "NewIcon" => &["IconName", "IconPixmap"],
        "NewAttentionIcon" => &[
            "AttentionIconName",
            "AttentionIconPixmap",
            "AttentionMovieName",
        ],
        "NewOverlayIcon" => &["OverlayIconName", "OverlayIconPixmap"],
        "NewToolTip" => &["ToolTip"],
        "NewMenu" => &["Menu"],
        _ => &[],
    }
}

/// Fetches `names` (all with `None`) through `Properties`, trying KDE's
/// interface name and then freedesktop's. Returns the interface that
/// answered.
pub async fn fetch(
    service: &str,
    path: &str,
    iface: Option<&'static str>,
    names: Option<&[&str]>,
) -> Option<(&'static str, Props)> {
    let conn = bus::connection(Bus::Session).await.ok()?;
    let ifaces: Vec<&'static str> = iface.map_or(ITEM_IFACES.to_vec(), |i| vec![i]);
    for iface in ifaces {
        let mut map = HashMap::new();
        match names {
            None => {
                let Ok(reply) = conn
                    .call_method(
                        Some(service),
                        path,
                        Some("org.freedesktop.DBus.Properties"),
                        "GetAll",
                        &(iface,),
                    )
                    .await
                else {
                    continue;
                };
                let Ok(m) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
                    continue;
                };
                map = m;
            }
            Some(names) => {
                for &n in names {
                    if let Ok(reply) = conn
                        .call_method(
                            Some(service),
                            path,
                            Some("org.freedesktop.DBus.Properties"),
                            "Get",
                            &(iface, n),
                        )
                        .await
                        && let Ok(v) = reply.body().deserialize::<OwnedValue>()
                    {
                        map.insert(n.to_owned(), v);
                    }
                }
                // A name that failed still counts as answered: empty.
                for &n in names {
                    map.entry(n.to_owned())
                        .or_insert_with(|| OwnedValue::from(0u8));
                }
            }
        }
        return Some((iface, Props::from_map(&map)));
    }
    None
}

/// One application's item.
pub struct Item {
    service: String,
    path: String,
    proxy: ItemProxy,
    props: Props,
    pixmaps: std::cell::RefCell<PixmapCache>,
    images: std::cell::RefCell<HashMap<u64, Image>>,
    /// The open menu: its root and the submenus drilled into.
    menu: Option<(Node, Vec<i32>)>,
    /// Whether a menu should open when its layout arrives.
    menu_wanted: bool,
    tasks: Vec<Task<()>>,
    menu_task: Option<Task<()>>,
}

impl Item {
    pub fn new(id: String, proxy: ItemProxy) -> Item {
        let (service, path) = watcher::split_id(&id);
        Item {
            service: service.to_owned(),
            path: path.to_owned(),
            proxy,
            props: Props::default(),
            pixmaps: Default::default(),
            images: Default::default(),
            menu: None,
            menu_wanted: false,
            tasks: Vec::new(),
            menu_task: None,
        }
    }

    fn image(&self, spec: &IconSpec, size: u32) -> Option<Image> {
        let theme = self
            .props
            .theme_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        if !spec.name.is_empty() {
            let found = match &theme {
                Some(dir) => super::icon::themed(&spec.name, size, Some(dir)),
                None => super::icon::themed(&spec.name, size, None),
            };
            if found.is_some() {
                return found;
            }
        }
        let f = spec.frame.as_ref()?;
        if let Some(img) = self.images.borrow().get(&f.key) {
            return Some(img.clone());
        }
        let frames = [super::icon::Pixmap {
            width: f.width,
            height: f.height,
            argb: &f.argb,
        }];
        let img = self
            .pixmaps
            .borrow_mut()
            .pick(&frames, f.width.min(f.height))?;
        let mut images = self.images.borrow_mut();
        if images.len() >= 64 {
            images.clear();
        }
        images.insert(f.key, img.clone());
        Some(img)
    }

    fn status(&self) -> Status {
        Status::from_sni(self.props.status.as_deref().unwrap_or("Active"))
    }

    /// Fetches the menu and opens it when it arrives.
    fn open_menu(&mut self) {
        let Some(path) = self.props.menu.clone().filter(|p| p.len() > 1) else {
            return;
        };
        self.menu_wanted = true;
        let (service, p) = (self.service.clone(), self.proxy.clone());
        bus::run(menu::fetch(service, path, 0), move |node| {
            p.send(ItemMsg::Menu(node.map_or(MenuMsg::Failed, MenuMsg::Layout)))
        })
        .detach();
    }

    fn has_menu(&self) -> bool {
        self.props.menu.as_deref().is_some_and(|p| p.len() > 1)
    }

    /// Follows `LayoutUpdated` while the menu is open.
    fn follow_menu(&mut self) {
        let Some(path) = self.props.menu.clone() else {
            return;
        };
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(self.service.clone())
            .and_then(|b| b.path(path))
            .and_then(|b| b.interface(menu::MENU_IFACE))
            .map(|b| b.build().to_owned());
        let Ok(rule) = rule else { return };
        let p = self.proxy.clone();
        self.menu_task = Some(bus::subscribe(
            Bus::Session,
            rule,
            |m| {
                let member = m.header().member().map(|s| s.to_string());
                match member.as_deref() {
                    Some("LayoutUpdated") => Some(MenuMsg::Changed),
                    Some("ItemsPropertiesUpdated") => {
                        type Updated = Vec<(i32, HashMap<String, OwnedValue>)>;
                        type Removed = Vec<(i32, Vec<String>)>;
                        m.body()
                            .deserialize::<(Updated, Removed)>()
                            .ok()
                            .map(|(u, r)| MenuMsg::Props(u, r))
                    }
                    _ => None,
                }
            },
            move |mm| p.send(ItemMsg::Menu(mm)),
        ));
    }
}

impl TrayItem for Item {
    fn title(&self) -> String {
        let t = self.props.title.clone().unwrap_or_default();
        if !t.is_empty() {
            return t;
        }
        self.props
            .tooltip
            .as_ref()
            .map(|t| t.0.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| self.props.id.clone())
            .unwrap_or_else(|| self.service.clone())
    }

    fn icon(&self) -> Icon {
        let spec = match (self.status(), &self.props.attention) {
            (Status::NeedsAttention, Some(a)) if !a.name.is_empty() || a.frame.is_some() => Some(a),
            _ => self.props.icon.as_ref(),
        };
        let Some(spec) = spec else { return Icon::None };
        match self.image(spec, PIXMAP_SIZE as u32) {
            Some(img) => Icon::Image(img),
            None => Icon::None,
        }
    }

    fn view(&self, v: &ItemView) -> Option<Element<Msg>> {
        // The overlay icon sits over the bottom-right quarter.
        let overlay = self.props.overlay.as_ref()?;
        let small = self.image(overlay, (v.icon_size / 2.0) as u32)?;
        let base = super::icon_with_badge(&self.icon(), None, v.icon_size, v);
        let half = v.icon_size / 2.0;
        Some(
            Element::new(
                stack![
                    base,
                    Element::new(image(&small))
                        .width(Length::Px(half))
                        .height(Length::Px(half))
                ]
                .align(wisp::ui::widgets::Align::End, wisp::ui::widgets::Align::End),
            )
            .width(Length::Px(v.icon_size))
            .height(Length::Px(v.icon_size)),
        )
    }

    fn category(&self) -> Category {
        Category::from_sni(self.props.category.as_deref().unwrap_or(""))
    }

    fn status(&self) -> Status {
        // Before its properties arrive the item is not shown.
        if self.props.icon.is_none() && self.props.title.is_none() {
            return Status::Hidden;
        }
        Item::status(self)
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let (title, text) = self.props.tooltip.clone()?;
        Some(Tooltip { title, text })
    }

    fn config_id(&self) -> Option<String> {
        self.props.id.clone()
    }

    fn init(&mut self, _cx: &mut ItemCx) {
        let (service, path, p) = (self.service.clone(), self.path.clone(), self.proxy.clone());
        // Properties first, then only what each signal names.
        let first = bus::run(
            {
                let (service, path) = (service.clone(), path.clone());
                async move { fetch(&service, &path, None, None).await }
            },
            {
                let p = p.clone();
                move |r| {
                    if let Some((_, props)) = r {
                        p.send(ItemMsg::Props(Box::new(props)));
                    }
                }
            },
        );
        self.tasks.push(first);
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(service.clone())
            .and_then(|b| b.path(path.clone()))
            .map(|b| b.build().to_owned());
        let Ok(rule) = rule else { return };
        self.tasks.push(bus::subscribe(
            Bus::Session,
            rule,
            |m| {
                let h = m.header();
                let iface = h.interface().map(|i| i.to_string()).unwrap_or_default();
                if !ITEM_IFACES.contains(&iface.as_str()) {
                    return None;
                }
                let member = h.member()?.to_string();
                let arg = m.body().deserialize::<String>().ok();
                Some((member, arg))
            },
            move |(member, arg): (String, Option<String>)| match member.as_str() {
                "NewStatus" => p.send(ItemMsg::Status(arg.unwrap_or_default())),
                "NewIconThemePath" => p.send(ItemMsg::ThemePath(arg.unwrap_or_default())),
                m => {
                    let names = refetch_for(m);
                    if names.is_empty() {
                        return;
                    }
                    let (service, path, p) = (service.clone(), path.clone(), p.clone());
                    bus::run(
                        async move { fetch(&service, &path, None, Some(names)).await },
                        move |r| {
                            if let Some((_, props)) = r {
                                p.send(ItemMsg::Props(Box::new(props)));
                            }
                        },
                    )
                    .detach();
                }
            },
        ));
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(m) = msg.downcast_ref::<ItemMsg>() else {
            if let Some(press) = msg.downcast_ref::<MenuPress>() {
                self.menu_press(*press, cx);
            }
            return;
        };
        match m {
            ItemMsg::Props(p) => self.props.merge((**p).clone()),
            ItemMsg::Status(s) => self.props.status = Some(s.clone()),
            ItemMsg::ThemePath(s) => self.props.theme_path = Some(s.clone()),
            ItemMsg::ActivateFailed => {
                if self.has_menu() {
                    self.open_menu();
                }
            }
            ItemMsg::Menu(MenuMsg::Layout(node)) => {
                let path = self.menu.take().map(|m| m.1).unwrap_or_default();
                // Keep the drill-down where it still exists.
                let path: Vec<i32> = path
                    .into_iter()
                    .take_while(|id| node.find(*id).is_some())
                    .collect();
                self.menu = Some((node.clone(), path));
                if self.menu_wanted {
                    self.menu_wanted = false;
                    menu::event(
                        &self.service,
                        self.props.menu.as_deref().unwrap_or("/"),
                        0,
                        "opened",
                    );
                    self.follow_menu();
                    cx.open_popup();
                }
            }
            ItemMsg::Menu(MenuMsg::Changed) => {
                if self.menu.is_some() {
                    let Some(path) = self.props.menu.clone() else {
                        return;
                    };
                    let (service, p) = (self.service.clone(), self.proxy.clone());
                    bus::run(menu::fetch(service, path, 0), move |node| {
                        if let Some(n) = node {
                            p.send(ItemMsg::Menu(MenuMsg::Layout(n)));
                        }
                    })
                    .detach();
                }
            }
            ItemMsg::Menu(MenuMsg::Props(updated, removed)) => {
                if let Some((root, _)) = &mut self.menu {
                    for (id, props) in updated {
                        if let Some(n) = root.find_mut(*id) {
                            let vals: Vec<(String, Value)> = props
                                .iter()
                                .filter_map(|(k, v)| {
                                    v.try_clone().ok().map(|v| (k.clone(), Value::from(v)))
                                })
                                .collect();
                            menu::apply_props(n, vals.iter().map(|(k, v)| (k.as_str(), v)));
                        }
                    }
                    for (id, names) in removed {
                        if let Some(n) = root.find_mut(*id) {
                            for name in names {
                                match name.as_str() {
                                    "label" => n.label.clear(),
                                    "icon-name" => n.icon_name.clear(),
                                    "icon-data" => n.icon_data.clear(),
                                    "enabled" => n.enabled = true,
                                    "visible" => n.visible = true,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            ItemMsg::Menu(MenuMsg::Failed) => self.menu_wanted = false,
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if self.props.item_is_menu == Some(true) && self.has_menu() {
            self.open_menu();
            return;
        }
        // Where Plasma would put a popup (xembedsniproxy moves the X11
        // icon there before clicking it).
        let at = cx.at();
        let (service, path, p) = (self.service.clone(), self.path.clone(), self.proxy.clone());
        bus::run(
            async move {
                let conn = bus::connection(Bus::Session).await.ok()?;
                for iface in ITEM_IFACES {
                    match conn
                        .call_method(
                            Some(service.as_str()),
                            path.as_str(),
                            Some(iface),
                            "Activate",
                            &at,
                        )
                        .await
                    {
                        Ok(_) => return Some(true),
                        Err(zbus::Error::MethodError(name, _, _))
                            if name.as_str() == "org.freedesktop.DBus.Error.UnknownInterface" =>
                        {
                            continue;
                        }
                        Err(_) => return Some(false),
                    }
                }
                Some(false)
            },
            move |ok| {
                if ok == Some(false) {
                    p.send(ItemMsg::ActivateFailed);
                }
            },
        )
        .detach();
    }

    fn secondary_activate(&mut self, cx: &mut ItemCx) {
        let at = cx.at();
        for iface in ITEM_IFACES {
            bus::call_noreply(
                Bus::Session,
                self.service.clone(),
                self.path.clone(),
                iface,
                "SecondaryActivate",
                at,
            );
        }
    }

    fn context_menu(&mut self, cx: &mut ItemCx) {
        if self.has_menu() {
            self.open_menu();
        } else {
            bus::call_noreply(
                Bus::Session,
                self.service.clone(),
                self.path.clone(),
                ITEM_IFACES[0],
                "ContextMenu",
                cx.at(),
            );
        }
    }

    fn scroll(&mut self, steps: f32, horizontal: bool, _cx: &mut ItemCx) {
        let delta = (steps * 120.0).round() as i32;
        if delta == 0 {
            return;
        }
        let orientation = if horizontal { "horizontal" } else { "vertical" };
        bus::call_noreply(
            Bus::Session,
            self.service.clone(),
            self.path.clone(),
            ITEM_IFACES[0],
            "Scroll",
            (delta, orientation),
        );
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let (root, open) = self.menu.as_ref()?;
        Some(menu::view(root, open, v))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        self.menu
            .as_ref()
            .map(|(root, open)| menu::size(root, open))
    }

    fn popup_at_icon(&self) -> bool {
        true
    }

    fn popup_closed(&mut self) {
        if self.menu.take().is_some() {
            menu::event(
                &self.service,
                self.props.menu.as_deref().unwrap_or("/"),
                0,
                "closed",
            );
        }
        self.menu_task = None;
    }
}

impl Item {
    fn menu_press(&mut self, press: MenuPress, cx: &mut ItemCx) {
        let Some((root, open)) = &mut self.menu else {
            return;
        };
        let menu_path = self.props.menu.clone().unwrap_or_default();
        match press {
            MenuPress::Back => {
                open.pop();
                cx.open_popup();
            }
            MenuPress::Item(id) => {
                let Some(node) = root.find(id) else { return };
                if node.submenu {
                    open.push(id);
                    menu::event(&self.service, &menu_path, id, "opened");
                    // Refresh the submenu (apps fill some lazily).
                    let (service, p) = (self.service.clone(), self.proxy.clone());
                    bus::run(menu::fetch(service, menu_path, 0), move |n| {
                        if let Some(n) = n {
                            p.send(ItemMsg::Menu(MenuMsg::Layout(n)));
                        }
                    })
                    .detach();
                } else {
                    menu::event(&self.service, &menu_path, id, "clicked");
                    cx.close_popup();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rich_text_is_flattened() {
        assert_eq!(strip_tags("<b>Hi</b> &amp; bye<br/>next"), "Hi & bye\nnext");
        assert_eq!(
            decode_entities("a &lt;b&gt; &#39;c&#x27; &bogus; &"),
            "a <b> 'c' &bogus; &"
        );
    }

    #[test]
    fn signals_refetch_only_what_they_name() {
        assert_eq!(refetch_for("NewIcon"), ["IconName", "IconPixmap"]);
        assert_eq!(refetch_for("NewToolTip"), ["ToolTip"]);
        assert!(refetch_for("NewStatus").is_empty(), "carries its value");
    }
}
