//! KWin's `/Effects` (`org.kde.kwin.Effects`, `effect/effecthandler.cpp`,
//! KWin 6.8.4). System Settings' Desktop Effects and Animations pages ask
//! `areEffectsSupported` at load, so they list the effects Caelum has; an
//! effect's own settings page writes kwinrc and calls `reconfigureEffect`,
//! which reads Plasma's files again at once (the settings sync would after
//! its 300 ms of quiet). `loadEffect`, `unloadEffect` and `toggleEffect`
//! turn an effect on or off for now, without writing kwinrc, as KWin does;
//! the next reload of the settings takes Plasma's flag again.

use caelum_config::Config;
use smithay::reexports::calloop::channel::Sender;

use super::dbus::Call;
use crate::state::State;

/// From the D-Bus thread.
pub enum EffectsCall {
    /// The ids of the effects that are on.
    Loaded(async_channel::Sender<Vec<String>>),
    /// `loadEffect` (`Some(true)`), `unloadEffect` (`Some(false)`) or
    /// `toggleEffect` (`None`): whether the effect changed.
    Set {
        id: String,
        on: Option<bool>,
        reply: async_channel::Sender<bool>,
    },
}

/// Each effect's id with its flag: `effects`' `[Plugins]` flags and the
/// screen edge glow, `screenedge`.
fn flags(config: &mut Config) -> Vec<(&'static str, &mut bool)> {
    let mut v = config.effects.flags_mut();
    v.push(("screenedge", &mut config.screen_edges.glow));
    v.sort_by_key(|(id, _)| *id);
    v
}

/// `listOfEffects`: the ids of the effects Caelum has.
fn ids() -> Vec<String> {
    flags(&mut Config::default())
        .into_iter()
        .map(|(id, _)| id.to_owned())
        .collect()
}

fn supported(id: &str) -> bool {
    ids().iter().any(|i| i == id)
}

pub struct Effects {
    pub calls: Sender<Call>,
}

impl Effects {
    async fn loaded(&self) -> Vec<String> {
        let (reply, answer) = async_channel::bounded(1);
        if self
            .calls
            .send(Call::Effects(EffectsCall::Loaded(reply)))
            .is_err()
        {
            return Vec::new();
        }
        answer.recv().await.unwrap_or_default()
    }

    async fn set(&self, id: String, on: Option<bool>) -> bool {
        let (reply, answer) = async_channel::bounded(1);
        if self
            .calls
            .send(Call::Effects(EffectsCall::Set { id, on, reply }))
            .is_err()
        {
            return false;
        }
        answer.recv().await.unwrap_or(false)
    }
}

#[zbus::interface(name = "org.kde.kwin.Effects")]
impl Effects {
    /// The effects animating now: Caelum does not track that per effect,
    /// so none.
    #[zbus(property, name = "activeEffects")]
    fn active_effects(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property, name = "loadedEffects")]
    async fn loaded_effects(&self) -> Vec<String> {
        self.loaded().await
    }

    #[zbus(property, name = "listOfEffects")]
    fn list_of_effects(&self) -> Vec<String> {
        ids()
    }

    /// The effect's settings are read again (Plasma's files, now).
    #[zbus(name = "reconfigureEffect")]
    async fn reconfigure_effect(&self, name: String) {
        if supported(&name) {
            super::settings_dbus::reconfigure(&self.calls).await;
        }
    }

    /// True when it was off and is on now.
    #[zbus(name = "loadEffect")]
    async fn load_effect(&self, name: String) -> bool {
        self.set(name, Some(true)).await
    }

    #[zbus(name = "toggleEffect")]
    async fn toggle_effect(&self, name: String) {
        self.set(name, None).await;
    }

    #[zbus(name = "unloadEffect")]
    async fn unload_effect(&self, name: String) {
        self.set(name, Some(false)).await;
    }

    #[zbus(name = "isEffectLoaded")]
    async fn is_effect_loaded(&self, name: String) -> bool {
        self.loaded().await.contains(&name)
    }

    #[zbus(name = "isEffectSupported")]
    fn is_effect_supported(&self, name: String) -> bool {
        supported(&name)
    }

    /// One answer per name, in order (the settings pages drop the list
    /// when the counts differ).
    #[zbus(name = "areEffectsSupported")]
    fn are_effects_supported(&self, names: Vec<String>) -> Vec<bool> {
        let ids = ids();
        names.iter().map(|n| ids.contains(n)).collect()
    }

    /// `"<id>:\n"` for an effect that is on (KWin adds its Qt
    /// properties), else empty.
    #[zbus(name = "supportInformation")]
    async fn support_information(&self, name: String) -> String {
        if self.loaded().await.contains(&name) {
            format!("{name}:\n")
        } else {
            String::new()
        }
    }

    #[zbus(name = "debug")]
    fn debug(&self, _name: String, _parameter: String) -> String {
        String::new()
    }
}

impl State {
    pub(super) fn kwin_effects_call(&mut self, call: EffectsCall) {
        match call {
            EffectsCall::Loaded(reply) => {
                let mut config = self.config.clone();
                let on = flags(&mut config)
                    .into_iter()
                    .filter(|(_, on)| **on)
                    .map(|(id, _)| id.to_owned())
                    .collect();
                let _ = reply.try_send(on);
            }
            EffectsCall::Set { id, on, reply } => {
                let _ = reply.try_send(self.kwin_set_effect(&id, on));
            }
        }
    }

    /// Turns effect `id` on or off (`None`: the other way) until the next
    /// reload; whether it changed.
    fn kwin_set_effect(&mut self, id: &str, on: Option<bool>) -> bool {
        let old = self.config.effects.clone();
        let Some((_, flag)) = flags(&mut self.config).into_iter().find(|(i, _)| *i == id) else {
            return false;
        };
        let want = on.unwrap_or(!*flag);
        if *flag == want {
            return false;
        }
        *flag = want;
        self.fx_effects_reloaded(&old);
        self.queue_redraw_all();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_are_kwins_default_ones() {
        let ids = ids();
        assert_eq!(ids.len(), 32);
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert!(supported("screenedge") && supported("blur") && !supported("wobblywindows"));
        // Every one but the magic lamp is on by default, as in KWin.
        assert!(
            flags(&mut Config::default())
                .iter()
                .all(|(id, on)| **on == (*id != "magiclamp"))
        );
    }
}
