//! `org.freedesktop.Notifications` (Desktop Notifications Specification,
//! with KDE's inline replies and inhibitions), served on the shell's bus
//! thread. Calls are parsed here into [`Note`]s, images converted and
//! scaled down once, and handed to the tray item; the item emits the
//! signals.

use crate::bus::{self, Bus, Task};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use wisp::image::Image;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};

pub const NAME: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";
pub const IFACE: &str = "org.freedesktop.Notifications";

/// Why a notification closed (`NotificationClosed`'s reason).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    Expired = 1,
    Dismissed = 2,
    /// By `CloseNotification`.
    Closed = 3,
    Undefined = 4,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

/// The picture beside the text.
#[derive(Clone, Debug, PartialEq)]
pub enum Picture {
    /// From `image-data`, already scaled to at most [`MAX_PICTURE`] px.
    Pixels(Image),
    /// An icon name or an absolute path (`image-path`, `app_icon`).
    Icon(String),
}

/// Pixel images are scaled down to this size once, on the bus thread:
/// popups draw them at 48 px, so 128 covers a scale of 2.5.
pub const MAX_PICTURE: u32 = 128;

/// KDE's inline reply (`inline-reply` action).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reply {
    pub placeholder: String,
    pub submit: String,
}

/// One notification as the item shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Note {
    pub id: u32,
    pub app_name: String,
    /// Where it came from, shown after the app's name (KDE's
    /// `x-kde-origin-name`: a phone's name for KDE Connect).
    pub origin: String,
    pub app_icon: String,
    pub summary: String,
    /// Plain text: markup removed, entities decoded.
    pub body: String,
    /// `(key, label)`, without `default` and `inline-reply`.
    pub actions: Vec<(String, String)>,
    pub default_action: bool,
    pub reply: Option<Reply>,
    pub urgency: Urgency,
    pub category: String,
    pub desktop_entry: String,
    pub picture: Option<Picture>,
    pub resident: bool,
    pub transient: bool,
    /// Files the notification is about (KDE's `x-kde-urls`: a screenshot,
    /// a download). Plasma gives such popups 5 s more.
    pub urls: Vec<String>,
    /// Milliseconds; -1: the server's default; 0: never expires.
    pub timeout: i32,
    /// It replaced an earlier notification with the same id.
    pub replaces: bool,
    /// The KNotification component (`x-kde-appname`), whose `.notifyrc`
    /// may make the sender configurable.
    pub notify_rc: String,
    /// The label of the sender's own `settings` action, which Plasma shows
    /// as the configure button rather than with the other actions.
    pub settings: Option<String>,
    /// The sound its popup plays (`sound-file`, `sound-name`,
    /// `suppress-sound`), and the KNotification event it came from.
    pub sound: crate::sound::NoteSound,
}

/// What the server hands the item.
pub enum ServerMsg {
    Notify(Box<Note>),
    Close(u32),
    /// Whether applications ask for quiet (KDE's `Inhibit`).
    Inhibited(bool),
}

type Deliver = Arc<dyn Fn(ServerMsg) + Send + Sync>;

pub struct Server {
    deliver: Deliver,
    next_id: Arc<AtomicU32>,
    /// Inhibitions by cookie, with the bus name that asked.
    inhibitions: HashMap<u32, String>,
    next_cookie: u32,
    watches: HashMap<String, Task<()>>,
}

/// `id % (2³² − 1) + 1`: never 0 and every id before one repeats
/// (Tray.lean, `nextId_pos`, `nextId_le`).
pub fn next_id(counter: &AtomicU32) -> u32 {
    let mut prev = counter.load(Ordering::Relaxed);
    loop {
        let next = prev % u32::MAX + 1;
        match counter.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(p) => prev = p,
        }
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    fn get_capabilities(&self) -> Vec<&'static str> {
        vec![
            "body",
            "body-markup",
            "body-hyperlinks",
            "icon-static",
            "actions",
            "persistence",
            "inline-reply",
            // Plasma's, where Caelum does what they promise: it plays
            // `sound-file` and `sound-name`, shows `x-kde-urls`' files,
            // names the app by `x-kde-display-appname` and adds
            // `x-kde-origin-name` after it. (`body-images` is left out:
            // the body's markup is dropped, images and all.)
            "sound",
            "x-kde-urls",
            "x-kde-origin-name",
            "x-kde-display-appname",
            "inhibitions",
        ]
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &mut self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            next_id(&self.next_id)
        };
        let mut note = parse(
            app_name,
            app_icon,
            summary,
            body,
            &actions,
            &hints,
            expire_timeout,
        );
        note.id = id;
        note.replaces = replaces_id != 0;
        (self.deliver)(ServerMsg::Notify(Box::new(note)));
        id
    }

    fn close_notification(&self, id: u32) {
        (self.deliver)(ServerMsg::Close(id));
    }

    fn get_server_information(&self) -> (&'static str, &'static str, &'static str, &'static str) {
        ("Caelum", "Caelum", env!("CARGO_PKG_VERSION"), "1.2")
    }

    /// KDE: quiet popups until `UnInhibit` or until the caller leaves.
    async fn inhibit(
        &mut self,
        _desktop_entry: String,
        _reason: String,
        _hints: HashMap<String, OwnedValue>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> u32 {
        self.next_cookie = self.next_cookie % u32::MAX + 1;
        let cookie = self.next_cookie;
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        self.watch(&sender);
        let was = !self.inhibitions.is_empty();
        self.inhibitions.insert(cookie, sender);
        if !was {
            (self.deliver)(ServerMsg::Inhibited(true));
            let _ = self.inhibited_changed(&emitter).await;
        }
        cookie
    }

    async fn un_inhibit(
        &mut self,
        cookie: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        if self.inhibitions.remove(&cookie).is_some() && self.inhibitions.is_empty() {
            (self.deliver)(ServerMsg::Inhibited(false));
            let _ = self.inhibited_changed(&emitter).await;
        }
    }

    #[zbus(property)]
    fn inhibited(&self) -> bool {
        !self.inhibitions.is_empty()
    }

    #[zbus(signal)]
    pub async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;

    /// KDE's: a token for the application to raise its window with,
    /// sent just before `ActionInvoked` ([`emit_action`]).
    #[zbus(signal)]
    pub async fn activation_token(
        emitter: &SignalEmitter<'_>,
        id: u32,
        activation_token: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn notification_replied(
        emitter: &SignalEmitter<'_>,
        id: u32,
        text: &str,
    ) -> zbus::Result<()>;
}

impl Server {
    /// Drops `name`'s inhibitions when it leaves the bus.
    fn watch(&mut self, name: &str) {
        if name.is_empty() || self.watches.contains_key(name) {
            return;
        }
        let owned = name.to_owned();
        let task = bus::watch_name(Bus::Session, name, move |owner| {
            if owner.is_some() {
                return;
            }
            let name = owned.clone();
            bus::spawn(async move {
                let Ok(conn) = bus::connection(Bus::Session).await else {
                    return;
                };
                let Ok(iface) = conn.object_server().interface::<_, Server>(PATH).await else {
                    return;
                };
                let emitter = iface.signal_emitter().clone();
                let mut s = iface.get_mut().await;
                s.watches.remove(&name);
                let was = !s.inhibitions.is_empty();
                s.inhibitions.retain(|_, n| n != &name);
                if was && s.inhibitions.is_empty() {
                    (s.deliver)(ServerMsg::Inhibited(false));
                    let _ = s.inhibited_changed(&emitter).await;
                }
            })
            .detach();
        });
        self.watches.insert(name.to_owned(), task);
    }
}

/// Drops every application's inhibition, as Plasma does when the user
/// turns Do Not Disturb off (`revokeInhibitions`); their later `UnInhibit`
/// calls find nothing to remove.
pub fn revoke() {
    bus::spawn(async {
        let Ok(conn) = bus::connection(Bus::Session).await else {
            return;
        };
        let Ok(iface) = conn.object_server().interface::<_, Server>(PATH).await else {
            return;
        };
        let emitter = iface.signal_emitter().clone();
        let mut s = iface.get_mut().await;
        if !s.inhibitions.is_empty() {
            s.inhibitions.clear();
            (s.deliver)(ServerMsg::Inhibited(false));
            let _ = s.inhibited_changed(&emitter).await;
        }
    })
    .detach();
}

/// How long a notification waits for the file of its picture before it
/// goes without.
const PICTURE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Hands messages on in the order they came, a notification once its
/// picture is in the icon cache. On a thread: a screenshot takes the time
/// of several frames to decode, and a file on a drive that hangs would
/// hold up everything the shell does on D-Bus.
fn in_order(deliver: impl Fn(ServerMsg) + Send + Sync + 'static) -> Deliver {
    let (tx, rx) = std::sync::mpsc::channel::<ServerMsg>();
    let started = std::thread::Builder::new()
        .name("caelum-notes".into())
        .spawn(move || {
            for m in rx {
                if let ServerMsg::Notify(n) = &m
                    && let Some(Picture::Icon(name)) = &n.picture
                {
                    crate::icons::fetch(name, super::PICTURE as u32, PICTURE_WAIT);
                }
                deliver(m);
            }
        });
    if let Err(e) = started {
        eprintln!("caelum-shell: {NAME}: {e}");
    }
    Arc::new(move |m| {
        let _ = tx.send(m);
    })
}

/// Serves the interface and takes the name (only where the shell may:
/// `bus::may_own_names`). Returns whether it owns the name.
pub async fn run(deliver: impl Fn(ServerMsg) + Send + Sync + 'static) -> bool {
    if !bus::may_own_names(Bus::Session) {
        eprintln!("caelum-shell: {NAME}: left to its owner (not a Caelum session)");
        return false;
    }
    let server = Server {
        deliver: in_order(deliver),
        next_id: Arc::new(AtomicU32::new(0)),
        inhibitions: HashMap::new(),
        next_cookie: 0,
        watches: HashMap::new(),
    };
    if let Err(e) = bus::serve(Bus::Session, PATH, server).await {
        eprintln!("caelum-shell: {NAME}: {e}");
        return false;
    }
    match bus::request_name(Bus::Session, NAME).await {
        Ok(
            zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner,
        ) => true,
        Ok(reply) => {
            eprintln!("caelum-shell: {NAME}: {reply:?} (another server has it)");
            false
        }
        Err(e) => {
            eprintln!("caelum-shell: {NAME}: {e}");
            false
        }
    }
}

/// Emits `NotificationClosed`.
pub fn emit_closed(id: u32, reason: Closed) {
    bus::emit(
        Bus::Session,
        PATH,
        IFACE,
        "NotificationClosed",
        (id, reason as u32),
    );
}

/// An action was chosen: emits KDE's `ActivationToken` with a token from
/// the compositor, then `ActionInvoked`, then `NotificationClosed` when
/// `closed` says so, in that order, as Plasma's server does
/// (`Server::invokeAction`): the application raises its window with the
/// token, and hears of the action before the notification goes. The
/// token is asked for off the UI thread.
pub fn emit_action(id: u32, key: &str, closed: Option<Closed>) {
    let key = key.to_owned();
    let _ = std::thread::Builder::new()
        .name("caelum-note-token".into())
        .spawn(move || {
            let token = crate::apps::activation_token();
            bus::spawn(async move {
                let Ok(conn) = bus::connection(Bus::Session).await else {
                    return;
                };
                let to = None::<zbus::names::BusName>;
                if let Some(t) = token {
                    let _ = conn
                        .emit_signal(to.clone(), PATH, IFACE, "ActivationToken", &(id, t))
                        .await;
                }
                let _ = conn
                    .emit_signal(to.clone(), PATH, IFACE, "ActionInvoked", &(id, key))
                    .await;
                if let Some(reason) = closed {
                    let _ = conn
                        .emit_signal(to, PATH, IFACE, "NotificationClosed", &(id, reason as u32))
                        .await;
                }
            })
            .detach();
        });
}

/// Emits KDE's `NotificationReplied`.
pub fn emit_replied(id: u32, text: &str) {
    bus::emit(
        Bus::Session,
        PATH,
        IFACE,
        "NotificationReplied",
        (id, text.to_owned()),
    );
}

fn unwrap<'a, 'b>(v: &'b Value<'a>) -> &'b Value<'a> {
    match v {
        Value::Value(b) => unwrap(b),
        other => other,
    }
}

fn hint_str(hints: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match hints.get(key).map(|v| unwrap(v)) {
        Some(Value::Str(s)) => Some(s.to_string()),
        _ => None,
    }
}

fn hint_bool(hints: &HashMap<String, OwnedValue>, key: &str) -> bool {
    match hints.get(key).map(|v| unwrap(v)) {
        Some(Value::Bool(b)) => *b,
        // Some senders use bytes or ints for booleans.
        Some(Value::U8(n)) => *n != 0,
        Some(Value::I32(n)) => *n != 0,
        Some(Value::U32(n)) => *n != 0,
        _ => false,
    }
}

/// Builds a [`Note`] from a `Notify` call (id left 0).
pub fn parse(
    app_name: String,
    app_icon: String,
    summary: String,
    body: String,
    actions: &[String],
    hints: &HashMap<String, OwnedValue>,
    timeout: i32,
) -> Note {
    let urgency = match hints.get("urgency").map(|v| unwrap(v)) {
        Some(Value::U8(0)) => Urgency::Low,
        Some(Value::U8(2)) => Urgency::Critical,
        Some(Value::U32(0) | Value::I32(0)) => Urgency::Low,
        Some(Value::U32(2) | Value::I32(2)) => Urgency::Critical,
        _ => Urgency::Normal,
    };
    let mut pairs = Vec::new();
    let mut default_action = false;
    let mut reply = None;
    let mut settings = None;
    for kv in actions.chunks_exact(2) {
        match kv[0].as_str() {
            "default" => default_action = true,
            "settings" if settings.is_none() => settings = Some(kv[1].clone()),
            "inline-reply" => {
                reply = Some(Reply {
                    placeholder: hint_str(hints, "x-kde-reply-placeholder-text")
                        .unwrap_or_default(),
                    submit: hint_str(hints, "x-kde-reply-submit-button-text")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| kv[1].clone()),
                })
            }
            key => pairs.push((key.to_owned(), kv[1].clone())),
        }
    }
    // The spec's order: image-data, image-path, then the deprecated
    // icon_data. `app_icon` stays the application's icon, in the header.
    let data = |k: &str| hints.get(k).and_then(|v| pixels(v));
    let path = |k: &str| {
        hint_str(hints, k)
            .filter(|s| !s.is_empty())
            .map(|s| Picture::Icon(icon_ref(&s)))
    };
    let picture = data("image-data")
        .or_else(|| data("image_data"))
        .map(Picture::Pixels)
        .or_else(|| path("image-path"))
        .or_else(|| path("image_path"))
        .or_else(|| data("icon_data").map(Picture::Pixels));
    Note {
        id: 0,
        app_name: hint_str(hints, "x-kde-display-appname")
            .filter(|s| !s.is_empty())
            .unwrap_or(app_name),
        origin: hint_str(hints, "x-kde-origin-name").unwrap_or_default(),
        app_icon: icon_ref(&app_icon),
        summary: crate::widgets::system_tray::sni::strip_tags(&summary),
        body: crate::widgets::system_tray::sni::strip_tags(&body),
        actions: pairs,
        default_action,
        reply,
        urgency,
        category: hint_str(hints, "category").unwrap_or_default(),
        desktop_entry: hint_str(hints, "desktop-entry").unwrap_or_default(),
        picture,
        resident: hint_bool(hints, "resident"),
        transient: hint_bool(hints, "transient"),
        urls: match hints.get("x-kde-urls").map(|v| unwrap(v)) {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.downcast_ref::<String>().ok())
                .collect(),
            _ => Vec::new(),
        },
        timeout,
        replaces: false,
        notify_rc: hint_str(hints, "x-kde-appname").unwrap_or_default(),
        settings,
        sound: crate::sound::NoteSound::from_hints(
            hint_str(hints, "sound-file"),
            hint_str(hints, "sound-name"),
            hint_bool(hints, "suppress-sound"),
            hint_str(hints, "x-kde-appname"),
            hint_str(hints, "x-kde-eventId"),
        ),
    }
}

/// An icon name, or a path from a `file://` URI (percent-decoded).
pub fn icon_ref(s: &str) -> String {
    let Some(rest) = s.strip_prefix("file://") else {
        return s.to_owned();
    };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(
                std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"),
                16,
            )
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `(iiibiiay)`: width, height, rowstride, has alpha, bits per sample,
/// channels, data. Converted to premultiplied pixels and box-scaled to at
/// most [`MAX_PICTURE`] px.
fn pixels(v: &Value) -> Option<Image> {
    let Value::Structure(s) = unwrap(v) else {
        return None;
    };
    let [w, h, stride, alpha, bits, channels, data] = s.fields() else {
        return None;
    };
    let (
        Value::I32(w),
        Value::I32(h),
        Value::I32(stride),
        Value::Bool(alpha),
        Value::I32(bits),
        Value::I32(ch),
    ) = (w, h, stride, alpha, bits, channels)
    else {
        return None;
    };
    let Value::Array(data) = unwrap(data) else {
        return None;
    };
    let (w, h, stride, ch) = (*w as usize, *h as usize, *stride as usize, *ch as usize);
    let need_ch = if *alpha { 4 } else { 3 };
    if *bits != 8 || ch != need_ch || w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    if stride < w * ch || data.len() < stride * (h - 1) + w * ch {
        return None;
    }
    let bytes: Vec<u8> = data
        .inner()
        .iter()
        .map(|b| match b {
            Value::U8(x) => *x,
            _ => 0,
        })
        .collect();
    Some(scaled(&bytes, w, h, stride, ch))
}

/// Box filter down to at most [`MAX_PICTURE`] px on the longer side, in
/// premultiplied space; never scales up.
fn scaled(bytes: &[u8], w: usize, h: usize, stride: usize, ch: usize) -> Image {
    let m = MAX_PICTURE as usize;
    let (tw, th) = if w.max(h) <= m {
        (w, h)
    } else if w >= h {
        (m, (h * m / w).max(1))
    } else {
        ((w * m / h).max(1), m)
    };
    let mut out = Vec::with_capacity(tw * th);
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            let mut acc = [0u32; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = &bytes[y * stride + x * ch..];
                    let a = if ch == 4 { p[3] as u32 } else { 255 };
                    acc[0] += p[0] as u32 * a / 255;
                    acc[1] += p[1] as u32 * a / 255;
                    acc[2] += p[2] as u32 * a / 255;
                    acc[3] += a;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let [r, g, b, a] = acc.map(|c| (c / n) as u8);
            out.push(u32::from_be_bytes([a, r, g, b]));
        }
    }
    Image::from_premul(tw as u32, th as u32, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_never_zero_and_wrap_to_one() {
        let c = AtomicU32::new(0);
        assert_eq!(next_id(&c), 1);
        c.store(u32::MAX - 1, Ordering::Relaxed);
        assert_eq!(next_id(&c), u32::MAX);
        assert_eq!(next_id(&c), 1);
    }

    /// The sound hints and the KNotification event reach the note
    /// (`play_note` reads them when its popup is added).
    #[test]
    fn the_sound_hints_and_the_event_reach_the_note() {
        let s = |v: &str| OwnedValue::try_from(Value::from(v)).unwrap();
        let mut hints = HashMap::new();
        hints.insert("sound-name".to_owned(), s("message-new-instant"));
        hints.insert("sound-file".to_owned(), s("/tmp/ding.oga"));
        hints.insert("x-kde-appname".to_owned(), s("plasma_workspace"));
        hints.insert("x-kde-eventId".to_owned(), s("notification"));
        let note = |hints: &HashMap<String, OwnedValue>| {
            parse(
                String::new(),
                String::new(),
                "Hi".into(),
                String::new(),
                &[],
                hints,
                -1,
            )
            .sound
        };
        let sound = note(&hints);
        let what = sound.what.expect("a sound");
        assert_eq!(what.name.as_deref(), Some("message-new-instant"));
        assert_eq!(what.file, Some("/tmp/ding.oga".into()));
        assert_eq!(
            sound.event,
            Some(("plasma_workspace".into(), "notification".into()))
        );
        hints.insert("suppress-sound".to_owned(), OwnedValue::from(true));
        assert_eq!(note(&hints).what, None);
    }

    #[test]
    fn capabilities_are_plasmas_that_caelum_honours() {
        let s = Server {
            deliver: Arc::new(|_| {}),
            next_id: Arc::new(AtomicU32::new(0)),
            inhibitions: HashMap::new(),
            next_cookie: 0,
            watches: HashMap::new(),
        };
        let caps = s.get_capabilities();
        for c in [
            "sound",
            "x-kde-urls",
            "x-kde-origin-name",
            "x-kde-display-appname",
            "inline-reply",
        ] {
            assert!(caps.contains(&c), "{c}");
        }
        assert!(!caps.contains(&"body-images"), "markup is dropped");
    }

    #[test]
    fn calls_parse_with_the_spec_defaults_and_kde_hints() {
        let mut hints = HashMap::new();
        hints.insert("urgency".to_owned(), OwnedValue::from(2u8));
        hints.insert(
            "x-kde-reply-placeholder-text".to_owned(),
            OwnedValue::try_from(Value::from("Reply…")).unwrap(),
        );
        hints.insert(
            "x-kde-urls".to_owned(),
            OwnedValue::try_from(Value::from(vec!["file:///tmp/shot.png"])).unwrap(),
        );
        hints.insert(
            "image-path".to_owned(),
            OwnedValue::try_from(Value::from("file:///tmp/a%20b.png")).unwrap(),
        );
        hints.insert(
            "x-kde-origin-name".to_owned(),
            OwnedValue::try_from(Value::from("Pixel 9")).unwrap(),
        );
        let actions: Vec<String> = [
            "default",
            "Open",
            "inline-reply",
            "Send",
            "later",
            "Remind me",
            "settings",
            "Configure…",
        ]
        .map(String::from)
        .to_vec();
        let n = parse(
            "App".into(),
            "app-icon".into(),
            "<b>Hi</b>".into(),
            "a &amp; b".into(),
            &actions,
            &hints,
            -1,
        );
        assert_eq!(n.urgency, Urgency::Critical);
        assert!(n.default_action);
        assert_eq!(n.actions, [("later".to_owned(), "Remind me".to_owned())]);
        assert_eq!(
            n.reply,
            Some(Reply {
                placeholder: "Reply…".into(),
                submit: "Send".into()
            })
        );
        assert_eq!(n.picture, Some(Picture::Icon("/tmp/a b.png".into())));
        assert_eq!((n.summary.as_str(), n.body.as_str()), ("Hi", "a & b"));
        assert_eq!(n.urls, ["file:///tmp/shot.png"]);
        assert_eq!(n.origin, "Pixel 9");
        // Plasma's configure button, not one of the action buttons.
        assert_eq!(n.settings.as_deref(), Some("Configure…"));
        assert_eq!(n.notify_rc, "");
    }

    #[test]
    fn image_data_is_premultiplied_and_scaled_once() {
        // 256×2 RGBA: left half opaque red, right half transparent.
        let (w, h) = (256usize, 2usize);
        let mut bytes = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w / 2 {
                bytes[(y * w + x) * 4..][..4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        let img = scaled(&bytes, w, h, w * 4, 4);
        assert_eq!((img.width(), img.height()), (128, 1));
        assert_eq!(img.pixels()[0], 0xffff0000);
        assert_eq!(img.pixels()[127], 0);
    }
}
