//! MPRIS players over the shell's session bus.
//!
//! One bus task ([`watch`]) adds three match rules, then lists the players
//! and reads each once. After that it only forwards what the bus daemon
//! routes to it:
//!
//! - `NameOwnerChanged` with `arg0namespace=org.mpris.MediaPlayer2`: a
//!   player appears, goes away or changes owner;
//! - every signal on the path `/org/mpris/MediaPlayer2`, in one stream so
//!   their order holds: `PropertiesChanged` of the `Player` interface
//!   (status, track, rate, volume, capabilities; the root interface's
//!   `Identity` is read once) and `Seeked`, a jump in position. Players
//!   send little else there.
//!
//! The position itself is never signalled while it advances; the item
//! computes it from the last known value and the rate, and reads
//! `Position` only while its popup shows. No player, no traffic.

use crate::bus::{self, Bus, Task};
use futures_lite::StreamExt;
use std::collections::HashMap;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Message, MessageStream};

pub const PREFIX: &str = "org.mpris.MediaPlayer2.";
pub const PATH: &str = "/org/mpris/MediaPlayer2";
pub const ROOT: &str = "org.mpris.MediaPlayer2";
pub const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Playback {
    #[default]
    Stopped,
    Paused,
    Playing,
}

impl Playback {
    pub fn parse(s: &str) -> Playback {
        match s {
            "Playing" => Playback::Playing,
            "Paused" => Playback::Paused,
            _ => Playback::Stopped,
        }
    }
}

/// The track (`Metadata`), as much of it as the item shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    /// `mpris:trackid`, needed by `SetPosition`.
    pub track: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    /// `mpris:artUrl`: `file://`, `data:` or `https://`.
    pub art: String,
    /// `xesam:url`, to name the track when there is no title.
    pub url: String,
    /// Microseconds; 0 when unknown (a stream).
    pub length_us: i64,
}

impl Meta {
    pub fn parse(v: &Value) -> Meta {
        let mut m = Meta::default();
        let Value::Dict(d) = peel(v) else {
            return m;
        };
        for (k, v) in d.iter() {
            let (Value::Str(k), v) = (peel(k), peel(v)) else {
                continue;
            };
            match k.as_str() {
                "mpris:trackid" => m.track = string(v).unwrap_or_default(),
                "mpris:length" => m.length_us = int(v).unwrap_or(0).max(0),
                "mpris:artUrl" => m.art = string(v).unwrap_or_default(),
                "xesam:title" => m.title = string(v).unwrap_or_default(),
                "xesam:album" => m.album = string(v).unwrap_or_default(),
                "xesam:url" => m.url = string(v).unwrap_or_default(),
                "xesam:artist" => m.artists = strings(v),
                _ => {}
            }
        }
        m
    }

    /// What to call the track: its title, else the file name of its URL.
    pub fn name(&self) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }
        let last = self.url.rsplit('/').next().unwrap_or("");
        super::art::percent_decode(last)
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| last.to_owned())
    }
}

/// The `Player` properties one message carried (absent: unchanged).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Props {
    pub status: Option<Playback>,
    pub meta: Option<Meta>,
    pub rate: Option<f64>,
    pub volume: Option<f64>,
    pub position_us: Option<i64>,
    pub can_next: Option<bool>,
    pub can_prev: Option<bool>,
    pub can_play: Option<bool>,
    pub can_pause: Option<bool>,
    pub can_seek: Option<bool>,
    pub can_control: Option<bool>,
}

impl Props {
    pub fn parse(map: &HashMap<String, OwnedValue>) -> Props {
        let flag = |k: &str| map.get(k).and_then(|v| bool_(peel(v)));
        Props {
            status: map
                .get("PlaybackStatus")
                .and_then(|v| string(peel(v)))
                .map(|s| Playback::parse(&s)),
            meta: map.get("Metadata").map(|v| Meta::parse(v)),
            rate: map.get("Rate").and_then(|v| float(peel(v))),
            volume: map.get("Volume").and_then(|v| float(peel(v))),
            position_us: map.get("Position").and_then(|v| int(peel(v))),
            can_next: flag("CanGoNext"),
            can_prev: flag("CanGoPrevious"),
            can_play: flag("CanPlay"),
            can_pause: flag("CanPause"),
            can_seek: flag("CanSeek"),
            can_control: flag("CanControl"),
        }
    }
}

/// A player as first read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The well-known name (`org.mpris.MediaPlayer2.firefox.instance_1_42`).
    pub name: String,
    /// Its unique name, the sender of its signals.
    pub owner: String,
    /// `Identity` ("Mozilla Firefox").
    pub identity: String,
    /// `DesktopEntry` ("firefox"), for the icon.
    pub desktop: String,
    pub can_raise: bool,
    pub props: Props,
}

/// What the bus task reports.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    Found(Box<Found>),
    Gone { name: String },
    Changed { owner: String, props: Box<Props> },
    Seeked { owner: String, position_us: i64 },
}

/// Follows every player for as long as the task lives.
pub fn watch(deliver: impl Fn(Ev) + Send + 'static) -> Task<()> {
    bus::spawn(async move {
        if let Err(e) = follow(deliver).await {
            eprintln!("caelum-shell: media players: {e}");
        }
    })
}

enum Sig {
    Owner(zbus::Result<Message>),
    Player(zbus::Result<Message>),
}

async fn follow(deliver: impl Fn(Ev) + Send) -> zbus::Result<()> {
    let conn = bus::connection(Bus::Session).await?;
    let rule = super::super::volume::services::rule;
    // Subscribe first, then read: nothing falls between the two.
    let owners = MessageStream::for_match_rule(
        rule(
            "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
              member='NameOwnerChanged',arg0namespace='org.mpris.MediaPlayer2'",
        ),
        &conn,
        Some(64),
    )
    .await?;
    // One rule, one stream for everything a player says, so its
    // `PropertiesChanged` and `Seeked` stay in the order it sent them.
    let player = MessageStream::for_match_rule(
        rule("type='signal',path='/org/mpris/MediaPlayer2'"),
        &conn,
        Some(64),
    )
    .await?;

    let names: Vec<String> = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    for name in names.into_iter().filter(|n| n.starts_with(PREFIX)) {
        if let Some(owner) = bus::name_owner(&conn, &name).await
            && let Some(f) = read(&conn, name, owner).await
        {
            deliver(Ev::Found(Box::new(f)));
        }
    }

    let mut all = owners.map(Sig::Owner).or(player.map(Sig::Player));
    while let Some(sig) = all.next().await {
        match sig {
            Sig::Owner(Ok(m)) => {
                let Ok((name, old, new)) = m.body().deserialize::<(String, String, String)>()
                else {
                    continue;
                };
                if !name.starts_with(PREFIX) {
                    continue;
                }
                if new.is_empty() {
                    if !old.is_empty() {
                        deliver(Ev::Gone { name });
                    }
                } else if let Some(f) = read(&conn, name, new).await {
                    deliver(Ev::Found(Box::new(f)));
                }
            }
            Sig::Player(Ok(m)) => {
                let h = m.header();
                let (Some(owner), Some(iface), Some(member)) =
                    (h.sender(), h.interface(), h.member())
                else {
                    continue;
                };
                let owner = owner.to_string();
                match (iface.as_str(), member.as_str()) {
                    (PROPERTIES, "PropertiesChanged") => {}
                    (PLAYER, "Seeked") => {
                        if let Ok(position_us) = m.body().deserialize::<i64>() {
                            deliver(Ev::Seeked { owner, position_us });
                        }
                        continue;
                    }
                    _ => continue,
                }
                let Ok((iface, changed, invalidated)) =
                    m.body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                else {
                    continue;
                };
                if iface != PLAYER {
                    continue;
                }
                let mut props = Props::parse(&changed);
                // Some players only say that a property changed; read
                // them all again rather than one call per name.
                if !invalidated.is_empty()
                    && let Ok(map) =
                        super::super::volume::services::get_all(&conn, &owner, PATH, PLAYER).await
                {
                    props = Props::parse(&map);
                }
                deliver(Ev::Changed {
                    owner,
                    props: Box::new(props),
                });
            }
            Sig::Owner(Err(_)) | Sig::Player(Err(_)) => {}
        }
    }
    Ok(())
}

/// Reads one player's root and `Player` properties.
async fn read(conn: &Connection, name: String, owner: String) -> Option<Found> {
    let get_all = super::super::volume::services::get_all;
    let player = get_all(conn, &owner, PATH, PLAYER).await.ok()?;
    let root = get_all(conn, &owner, PATH, ROOT).await.unwrap_or_default();
    let s = |k: &str| {
        root.get(k)
            .and_then(|v| string(peel(v)))
            .unwrap_or_default()
    };
    Some(Found {
        identity: s("Identity"),
        desktop: s("DesktopEntry"),
        can_raise: root.get("CanRaise").and_then(|v| bool_(peel(v))) == Some(true),
        props: Props::parse(&player),
        name,
        owner,
    })
}

/// Calls a `Player` method that takes no arguments (`PlayPause`, `Next`).
pub fn call(owner: &str, method: &'static str) {
    bus::call_noreply(
        Bus::Session,
        owner.to_owned(),
        PATH.to_owned(),
        PLAYER,
        method,
        (),
    );
}

/// `Raise`: brings the player's window forward.
pub fn raise(owner: &str) {
    bus::call_noreply(
        Bus::Session,
        owner.to_owned(),
        PATH.to_owned(),
        ROOT,
        "Raise",
        (),
    );
}

/// A relative jump (`Seek`), in microseconds.
pub fn seek(owner: &str, offset_us: i64) {
    bus::call_noreply(
        Bus::Session,
        owner.to_owned(),
        PATH.to_owned(),
        PLAYER,
        "Seek",
        (offset_us,),
    );
}

/// `SetPosition` (or a relative `Seek` without a track id); `done` runs
/// when the player has answered, for the item's one-in-flight mailbox.
pub fn set_position(
    owner: &str,
    track: &str,
    position_us: i64,
    from_us: i64,
    done: impl FnOnce() + Send + 'static,
) {
    let (owner, track) = (owner.to_owned(), track.to_owned());
    bus::run(
        async move {
            let conn = bus::connection(Bus::Session).await?;
            match zbus::zvariant::ObjectPath::try_from(track.as_str()) {
                Ok(path) if !track.is_empty() => {
                    conn.call_method(
                        Some(owner.as_str()),
                        PATH,
                        Some(PLAYER),
                        "SetPosition",
                        &(path, position_us),
                    )
                    .await
                }
                _ => {
                    conn.call_method(
                        Some(owner.as_str()),
                        PATH,
                        Some(PLAYER),
                        "Seek",
                        &(position_us - from_us,),
                    )
                    .await
                }
            }
            .map(drop)
        },
        move |_: zbus::Result<()>| done(),
    )
    .detach();
}

/// Reads `Position` once (it is never signalled while it advances).
pub fn position(owner: &str, deliver: impl FnOnce(Option<i64>) + Send + 'static) {
    let owner = owner.to_owned();
    bus::run(
        async move {
            let conn = bus::connection(Bus::Session).await.ok()?;
            let m = conn
                .call_method(
                    Some(owner.as_str()),
                    PATH,
                    Some(PROPERTIES),
                    "Get",
                    &(PLAYER, "Position"),
                )
                .await
                .ok()?;
            let v: OwnedValue = m.body().deserialize().ok()?;
            int(peel(&v))
        },
        deliver,
    )
    .detach();
}

/// Sets the player's own volume (0.0–1.0).
pub fn set_volume(owner: &str, volume: f64) {
    let owner = owner.to_owned();
    bus::spawn(async move {
        if let Ok(conn) = bus::connection(Bus::Session).await {
            let _ = super::super::volume::services::set_prop(
                &conn,
                &owner,
                PATH,
                PLAYER,
                "Volume",
                Value::F64(volume.clamp(0.0, 1.0)),
            )
            .await;
        }
    })
    .detach();
}

/// The value inside any number of variant wrappers.
fn peel<'a>(mut v: &'a Value<'a>) -> &'a Value<'a> {
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

fn string(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

/// `xesam:artist` is a list; some players send a single string.
fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(|v| string(peel(v))).collect(),
        v => string(v).into_iter().collect(),
    }
}

/// Integers come as `x` by the specification, and as `t`, `i`, `u` or even
/// `d` from some players.
fn int(v: &Value) -> Option<i64> {
    match *v {
        Value::I64(x) => Some(x),
        Value::U64(x) => i64::try_from(x).ok(),
        Value::I32(x) => Some(x.into()),
        Value::U32(x) => Some(x.into()),
        Value::F64(x) if x.is_finite() => Some(x as i64),
        _ => None,
    }
}

fn float(v: &Value) -> Option<f64> {
    match *v {
        Value::F64(x) if x.is_finite() => Some(x),
        _ => int(v).map(|x| x as f64),
    }
}

fn bool_(v: &Value) -> Option<bool> {
    match *v {
        Value::Bool(b) => Some(b),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Array, Dict, Signature};

    fn dict(entries: Vec<(&str, Value<'static>)>) -> Value<'static> {
        let mut d = Dict::new(&Signature::Str, &Signature::Variant);
        for (k, v) in entries {
            d.append(Value::from(k.to_owned()), Value::Value(Box::new(v)))
                .unwrap();
        }
        Value::Dict(d)
    }

    #[test]
    fn metadata_tolerates_what_players_send() {
        let m = Meta::parse(&dict(vec![
            (
                "mpris:trackid",
                Value::from("/org/mpris/MediaPlayer2/Track/7"),
            ),
            ("mpris:length", Value::U64(215_000_000)),
            ("xesam:title", Value::from("Song")),
            ("xesam:artist", Value::from("Solo")),
            ("xesam:album", Value::from("Album")),
            ("mpris:artUrl", Value::from("file:///a%20b.png")),
        ]));
        assert_eq!(m.length_us, 215_000_000);
        assert_eq!(m.artists, ["Solo"]);
        assert_eq!(m.track, "/org/mpris/MediaPlayer2/Track/7");
        let mut a = Array::new(&Signature::Str);
        a.append(Value::from("A")).unwrap();
        a.append(Value::from("B")).unwrap();
        let m = Meta::parse(&dict(vec![
            ("xesam:artist", Value::Array(a)),
            ("mpris:length", Value::I64(-5)),
            ("xesam:url", Value::from("file:///music/My%20Song.flac")),
        ]));
        assert_eq!(m.artists, ["A", "B"]);
        assert_eq!(m.length_us, 0, "a negative length is unknown");
        assert_eq!(m.name(), "My Song.flac");
    }

    #[test]
    fn properties_parse_partially() {
        let mut map = HashMap::new();
        map.insert(
            "PlaybackStatus".to_owned(),
            OwnedValue::try_from(Value::from("Paused")).unwrap(),
        );
        map.insert("Rate".to_owned(), OwnedValue::from(1.5f64));
        let p = Props::parse(&map);
        assert_eq!(p.status, Some(Playback::Paused));
        assert_eq!(p.rate, Some(1.5));
        assert_eq!((p.meta, p.can_next), (None, None));
    }
}
