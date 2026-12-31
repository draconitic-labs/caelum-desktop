//! Do Not Disturb while a screen is shared, as xdg-desktop-portal-kde does
//! it (`ScreenCastPortal::Start`): while a ScreenCast session casts, the
//! notification server is asked to `Inhibit` with the application's id and
//! "Screen sharing in progress", unless that is turned off
//! (`[notifications.do_not_disturb] when_screen_sharing` in `caelum.toml`,
//! imported from `plasmanotifyrc`'s `WhenScreenSharing`).
//!
//! Each inhibition has a thread and a bus connection of its own, so the
//! portal's loop never waits for the notification server. Dropping the
//! [`Guard`] (the session ends) ends the thread, which calls `UnInhibit`
//! and closes its connection; if the portal dies, the connection closes
//! and the server drops the inhibition with it.

use caelum_config::Config;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use wisp::dbus::{Connection, Message, Value};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// xdg-desktop-portal-kde's reason.
pub const REASON: &str = "Screen sharing in progress";
const WAIT: Duration = Duration::from_secs(5);

/// Holds an inhibition while it lives.
pub struct Guard {
    _end: mpsc::Sender<()>,
}

/// Whether sharing a screen turns Do Not Disturb on: the user's setting
/// (on unless turned off, as in Plasma).
pub fn wanted() -> bool {
    let path = std::env::var_os("CAELUM_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(caelum_config::paths::config_file);
    Config::load_from(&path).map_or(true, |c| {
        c.notifications.do_not_disturb.when_screen_sharing
    })
}

/// Asks the notification server on the bus at `address` for quiet on
/// behalf of `app_id` until the guard drops. Without a server nothing is
/// asked (and none is started by activation).
pub fn start(address: String, app_id: String) -> Guard {
    let (end, ended) = mpsc::channel::<()>();
    let run = move || {
        let Ok(mut conn) = Connection::open(&address) else {
            return;
        };
        let has_owner = Message::call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            vec![Value::str(NAME)],
        );
        let owned = conn
            .call(has_owner, WAIT)
            .is_ok_and(|r| matches!(r.body.first(), Some(Value::Bool(true))));
        if !owned {
            return;
        }
        let inhibit = Message::call(
            NAME,
            PATH,
            NAME,
            "Inhibit",
            vec![
                Value::str(app_id),
                Value::str(REASON),
                Value::dict_sv(vec![]),
            ],
        );
        let cookie = match conn.call(inhibit, WAIT) {
            Ok(r) => r.body.first().and_then(Value::as_u32),
            Err(e) => {
                eprintln!("caelum-portal: Do Not Disturb while sharing: {e}");
                return;
            }
        };
        // Until the session ends: the sender drops.
        let _ = ended.recv();
        if let Some(cookie) = cookie {
            let un = Message::call(NAME, PATH, NAME, "UnInhibit", vec![Value::U32(cookie)]);
            let _ = conn.call(un, WAIT);
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("caelum-portal-inhibit".into())
        .spawn(run)
    {
        eprintln!("caelum-portal: Do Not Disturb while sharing: {e}");
    }
    Guard { _end: end }
}
