//! `org.caelum.Sounds1` on the session bus: other Caelum processes ask the
//! shell to play a KNotification event's sound instead of each holding its
//! own sound-server connection (caelum-polkit's `authenticate`, as
//! polkit-kde-agent's dialog plays it). Served where the shell may own
//! names (`bus::may_own_names`); the volume item delivers the calls.

use crate::bus::{self, Bus};
use std::sync::Arc;

/// The name, path and interface caelum-polkit calls (`caelum-polkit/src/sound.rs`).
pub const NAME: &str = "org.caelum.Sounds";
pub const PATH: &str = "/org/caelum/Sounds";

type Deliver = Arc<dyn Fn(String, String) + Send + Sync>;

struct Sounds {
    deliver: Deliver,
}

/// A component or event name, which names a file: letters, digits, `.`,
/// `_` and `-`, not starting with `.`.
pub fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[zbus::interface(name = "org.caelum.Sounds1")]
impl Sounds {
    /// Plays event `event` of `component` as KNotification would: its
    /// `notifyrc` `Sound`, when its `Action` has `Sound`.
    fn play_event(&self, component: String, event: String) {
        if valid(&component) && valid(&event) {
            (self.deliver)(component, event);
        }
    }
}

/// Serves the interface and takes the name; whether it owns the name.
pub async fn run(deliver: impl Fn(String, String) + Send + Sync + 'static) -> bool {
    if !bus::may_own_names(Bus::Session) {
        return false;
    }
    let sounds = Sounds {
        deliver: Arc::new(deliver),
    };
    if let Err(e) = bus::serve(Bus::Session, PATH, sounds).await {
        eprintln!("caelum-shell: {NAME}: {e}");
        return false;
    }
    match bus::request_name(Bus::Session, NAME).await {
        Ok(
            zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner,
        ) => true,
        Ok(reply) => {
            eprintln!("caelum-shell: {NAME}: {reply:?}");
            false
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
    fn names_that_could_leave_the_config_dirs_are_refused() {
        assert!(valid("polkit-kde-authentication-agent-1"));
        assert!(valid("plasma_workspace"));
        for bad in [
            "",
            "../kdeglobals",
            "a/b",
            ".hidden",
            "x y",
            &"a".repeat(129),
        ] {
            assert!(!valid(bad), "{bad}");
        }
    }
}
