//! Media controls on the lock screen (Plasma's `MediaControls.qml` over
//! the MPRIS multiplexer): the playing player, else a paused one, else the
//! first; its title and artist, previous / play-pause / next. Read on the
//! session bus while the prompt is shown.

use std::path::PathBuf;
use std::time::Duration;
use wisp::dbus::{Connection, Message, Value};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Player {
    pub bus_name: String,
    pub identity: String,
    pub title: String,
    pub artist: String,
    pub status: String,
    pub can_control: bool,
    pub can_prev: bool,
    pub can_next: bool,
    /// `mpris:artUrl` when it is a local file.
    pub art: Option<PathBuf>,
}

impl Player {
    pub fn playing(&self) -> bool {
        self.status == "Playing"
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Variant(x) => as_bool(x),
        _ => None,
    }
}

/// The player Plasma's multiplexer would show.
pub fn current(address: &str) -> Option<Player> {
    let mut c = Connection::open(address).ok()?;
    let names = c
        .call(
            Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ListNames",
                Vec::new(),
            ),
            TIMEOUT,
        )
        .ok()?;
    let mut players: Vec<Player> = names
        .body
        .first()?
        .items()
        .iter()
        .filter_map(Value::as_str)
        .filter(|n| n.starts_with(PREFIX))
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(|name| read(&mut c, name))
        .collect();
    let rank = |p: &Player| match p.status.as_str() {
        "Playing" => 0,
        "Paused" => 1,
        _ => 2,
    };
    players.sort_by_key(rank);
    players.into_iter().next()
}

fn read(c: &mut Connection, bus_name: String) -> Option<Player> {
    let all = c
        .call(
            Message::call(
                &bus_name,
                PATH,
                PROPERTIES,
                "GetAll",
                vec![Value::str(PLAYER)],
            ),
            TIMEOUT,
        )
        .ok()?;
    let props = all.body.first()?;
    let identity = c
        .call(
            Message::call(
                &bus_name,
                PATH,
                PROPERTIES,
                "Get",
                vec![Value::str("org.mpris.MediaPlayer2"), Value::str("Identity")],
            ),
            TIMEOUT,
        )
        .ok()
        .and_then(|r| r.body.first().and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let meta = props.get("Metadata");
    let text = |k: &str| {
        meta.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let artist = meta
        .and_then(|m| m.get("xesam:artist"))
        .map(|a| {
            a.items()
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let art = text("mpris:artUrl")
        .strip_prefix("file://")
        .map(|p| PathBuf::from(unescape(p)));
    let flag = |k: &str| props.get(k).and_then(as_bool).unwrap_or(false);
    Some(Player {
        identity,
        title: text("xesam:title"),
        artist,
        status: props
            .get("PlaybackStatus")
            .and_then(Value::as_str)
            .unwrap_or("Stopped")
            .to_owned(),
        can_control: flag("CanControl"),
        can_prev: flag("CanGoPrevious"),
        can_next: flag("CanGoNext"),
        art,
        bus_name,
    })
}

/// `%XX` escapes in a file URL's path.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `Previous`, `PlayPause` or `Next` on `bus_name`.
pub fn command(address: &str, bus_name: &str, member: &str) -> Result<(), String> {
    let mut c = Connection::open(address).map_err(|e| e.to_string())?;
    c.call(
        Message::call(bus_name, PATH, PLAYER, member, Vec::new()),
        TIMEOUT,
    )
    .map(drop)
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_unescape() {
        assert_eq!(unescape("/tmp/a%20b.png"), "/tmp/a b.png");
        assert_eq!(unescape("/tmp/100%"), "/tmp/100%");
        assert_eq!(unescape("/tmp/%zz"), "/tmp/%zz");
    }
}
