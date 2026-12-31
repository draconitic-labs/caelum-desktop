//! Shows notices through `org.freedesktop.Notifications` on the shell's
//! session connection, one notification per kind (a new notice of a kind
//! replaces the last), and hears the Dismiss and Postpone buttons.

use super::notify::{Kind, Notice};
use crate::bus::{self, Bus, Task};
use std::collections::HashMap;
use zbus::zvariant::Value;

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

pub const DISMISS: &str = "dismiss";
pub const POSTPONE: &str = "postpone";

/// Calls `Notify`; the server's id for the notification.
pub async fn notify(n: &Notice, replaces: u32) -> zbus::Result<u32> {
    let conn = bus::connection(Bus::Session).await?;
    let actions: Vec<&str> = if n.persistent {
        vec![DISMISS, "Dismiss", POSTPONE, "Postpone"]
    } else {
        Vec::new()
    };
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("urgency", Value::U8(n.urgency));
    // 0: until closed (repeating alerts); -1: the server's timeout.
    let timeout: i32 = if n.persistent { 0 } else { -1 };
    let reply = conn
        .call_method(
            Some(DEST),
            PATH,
            Some(DEST),
            "Notify",
            &(
                "Weather",
                replaces,
                n.icon.as_str(),
                n.title.as_str(),
                n.body.as_str(),
                actions,
                hints,
                timeout,
            ),
        )
        .await?;
    reply.body().deserialize::<u32>()
}

/// The ids of the shown notifications and the button subscription.
#[derive(Default)]
pub struct Sender {
    shown: HashMap<Kind, u32>,
    /// The alert notification on screen and which alert it shows.
    alert: Option<(u32, String)>,
    actions: Option<Task<()>>,
}

impl Sender {
    /// Shows `n`, replacing the last notice of its kind. Blocks the calling
    /// thread (not the bus thread) until the server answers. `on_action`
    /// hears `(id, action)` for every notification button pressed on the
    /// bus; [`Sender::alert_for`] tells which are ours.
    pub fn send(&mut self, n: &Notice, on_action: impl Fn(u32, String) + Send + 'static) {
        if n.persistent && self.actions.is_none() {
            self.actions = Some(bus::subscribe(
                Bus::Session,
                bus::signal_rule(DEST, "ActionInvoked"),
                |m| m.body().deserialize::<(u32, String)>().ok(),
                move |(id, key)| on_action(id, key),
            ));
        }
        let replaces = self.shown.get(&n.kind).copied().unwrap_or(0);
        let notice = n.clone();
        let id =
            futures_lite::future::block_on(bus::spawn(
                async move { notify(&notice, replaces).await },
            ));
        match id {
            Ok(id) => {
                self.shown.insert(n.kind, id);
                if let Some(fp) = &n.fingerprint {
                    self.alert = Some((id, fp.clone()));
                }
            }
            Err(e) => eprintln!("caelum-shell: weather: notification not shown: {e}"),
        }
    }

    /// The alert shown in notification `id`, if it is ours.
    pub fn alert_for(&self, id: u32) -> Option<&str> {
        self.alert
            .as_ref()
            .filter(|a| a.0 == id)
            .map(|a| a.1.as_str())
    }
}
