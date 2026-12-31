//! `org.kde.StatusNotifierWatcher`: the registry applications announce
//! their items to (kded6's `statusnotifierwatcher` module in Plasma).
//!
//! Items are keyed as KDE keys them: the bus name followed by the object
//! path (`:1.42/StatusNotifierItem`, `org.kde.StatusNotifierItem-4896-1/StatusNotifierItem`).
//! An item whose bus name loses its owner is dropped, as is a host.

use crate::bus::{self, Bus, Task};
use std::collections::HashMap;
use zbus::fdo;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;

pub const NAME: &str = "org.kde.StatusNotifierWatcher";
pub const PATH: &str = "/StatusNotifierWatcher";
pub const IFACE: &str = "org.kde.StatusNotifierWatcher";

#[derive(Default)]
pub struct Watcher {
    /// `bus name + path`, in registration order.
    items: Vec<String>,
    hosts: Vec<String>,
    /// One `NameOwnerChanged` match per bus name in use (`arg0`), so the
    /// watcher wakes for its own items' owners only, not for every client
    /// that connects to the bus.
    watches: HashMap<String, Task<()>>,
}

/// The id KDE's watcher gives an item registered with `arg` by `sender`:
/// a path means the sender's own object; a name means that name's
/// `/StatusNotifierItem`; `name/path` is taken as it is.
pub fn item_id(arg: &str, sender: &str) -> String {
    if arg.starts_with('/') {
        format!("{sender}{arg}")
    } else if arg.contains('/') {
        arg.to_owned()
    } else {
        format!("{arg}/StatusNotifierItem")
    }
}

/// The bus name and the object path of an item id.
pub fn split_id(id: &str) -> (&str, &str) {
    match id.find('/') {
        Some(i) => (&id[..i], &id[i..]),
        None => (id, "/StatusNotifierItem"),
    }
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    async fn register_status_notifier_item(
        &mut self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let id = item_id(service, &sender);
        if !self.items.contains(&id) {
            self.watch(split_id(&id).0);
            self.items.push(id.clone());
            let _ = Self::status_notifier_item_registered(&emitter, &id).await;
            let _ = self
                .registered_status_notifier_items_changed(&emitter)
                .await;
        }
        Ok(())
    }

    async fn register_status_notifier_host(
        &mut self,
        service: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !self.hosts.iter().any(|h| h == service) {
            self.watch(service);
            self.hosts.push(service.to_owned());
            let _ = Self::status_notifier_host_registered(&emitter).await;
            let _ = self
                .is_status_notifier_host_registered_changed(&emitter)
                .await;
        }
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        !self.hosts.is_empty()
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_unregistered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

impl Watcher {
    /// Follows `name`'s owner; when it has none (now or later), everything
    /// registered under it is dropped.
    fn watch(&mut self, name: &str) {
        if self.watches.contains_key(name) {
            return;
        }
        let owned = name.to_owned();
        let task = bus::watch_name(Bus::Session, name, move |owner| {
            if owner.is_none() {
                let name = owned.clone();
                bus::spawn(async move {
                    let Ok(conn) = bus::connection(Bus::Session).await else {
                        return;
                    };
                    let Ok(iface) = conn.object_server().interface::<_, Watcher>(PATH).await else {
                        return;
                    };
                    let emitter = iface.signal_emitter().clone();
                    iface.get_mut().await.name_vanished(&name, &emitter).await;
                })
                .detach();
            }
        });
        self.watches.insert(name.to_owned(), task);
    }

    /// Forgets everything registered under `name`, which lost its owner.
    async fn name_vanished(&mut self, name: &str, emitter: &SignalEmitter<'_>) {
        self.watches.remove(name);
        let (gone, kept): (Vec<String>, Vec<String>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|id| split_id(id).0 == name);
        self.items = kept;
        for id in &gone {
            let _ = Self::status_notifier_item_unregistered(emitter, id).await;
        }
        if !gone.is_empty() {
            let _ = self.registered_status_notifier_items_changed(emitter).await;
        }
        let before = self.hosts.len();
        self.hosts.retain(|h| h != name);
        if self.hosts.len() != before {
            let _ = Self::status_notifier_host_unregistered(emitter).await;
            if self.hosts.is_empty() {
                let _ = self
                    .is_status_notifier_host_registered_changed(emitter)
                    .await;
            }
        }
    }
}

/// Serves the watcher and takes its name if it is free (or its owner
/// allows replacement). Returns false if the name may not be taken here
/// (`bus::may_own_names`) or the bus is unreachable.
pub async fn run() -> bool {
    if !bus::may_own_names(Bus::Session) {
        return false;
    }
    if bus::serve(Bus::Session, PATH, Watcher::default())
        .await
        .is_err()
    {
        return false;
    }
    match bus::request_name(Bus::Session, NAME).await {
        Ok(reply) => {
            eprintln!("caelum-shell: {NAME}: {reply:?}");
            true
        }
        Err(e) => {
            eprintln!("caelum-shell: {NAME}: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_follow_kde() {
        assert_eq!(
            item_id("/org/ayatana/NotificationItem/x", ":1.9"),
            ":1.9/org/ayatana/NotificationItem/x"
        );
        assert_eq!(
            item_id("org.kde.StatusNotifierItem-4896-1", ":1.9"),
            "org.kde.StatusNotifierItem-4896-1/StatusNotifierItem"
        );
        assert_eq!(
            item_id(":1.7/StatusNotifierItem", ":1.9"),
            ":1.7/StatusNotifierItem"
        );
        assert_eq!(
            split_id(":1.9/org/blueman/sni"),
            (":1.9", "/org/blueman/sni")
        );
        assert_eq!(split_id(":1.9"), (":1.9", "/StatusNotifierItem"));
    }
}
