//! The dialog's sound: polkit-kde-agent sends the KNotification event
//! `authenticate` of `polkit-kde-authentication-agent-1` when its dialog
//! shows (`QuickAuthDialog::show`); its default `notifyrc` plays the theme's
//! `dialog-warning-auth`. Here the shell plays it (`org.caelum.Sounds1`,
//! caelum-shell's `sound/bus.rs`), with the user's `notifyrc` and sound
//! settings, so this process holds no sound-server connection.

use wisp::dbus::{Connection, Message, Value};

pub const NAME: &str = "org.caelum.Sounds";
pub const PATH: &str = "/org/caelum/Sounds";
pub const INTERFACE: &str = "org.caelum.Sounds1";
pub const COMPONENT: &str = "polkit-kde-authentication-agent-1";

/// The call: one message, no reply awaited.
pub fn message() -> Message {
    Message::call(
        NAME,
        PATH,
        INTERFACE,
        "PlayEvent",
        vec![Value::str(COMPONENT), Value::str("authenticate")],
    )
}

/// Sends it on the session bus at `address` (a short-lived connection: a
/// dialog is rare, and an idle one would cost more).
pub fn authenticate(address: &str) {
    match Connection::open(address) {
        Ok(mut c) => {
            if let Err(e) = c.send(&message()) {
                eprintln!("caelum-polkit: sound: {e}");
            }
        }
        Err(e) => eprintln!("caelum-polkit: sound: session bus: {e}"),
    }
}
