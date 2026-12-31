//! Global shortcuts that IPC clients grab (`caelum-kglobalaccel`, which
//! serves applications' runtime registrations through `org.kde.kglobalaccel`
//! and, through KDE's portal backend, the GlobalShortcuts portal). Matched
//! the way kglobalacceld matches them, after the compositor's own table.
//!
//! - A grab is one to four chords. The last is matched like the
//!   compositor's own shortcuts (`keys::chords`: Shift dropped when it made
//!   the keysym, the Latin keysym for other layouts); the earlier ones must
//!   be the presses just before, which reached the focused client
//!   (kglobalacceld's active sequence: the last four non-modifier presses,
//!   cleared by a match; the shortest matching sequence wins).
//! - A matched press is kept from clients, and so is its release. The
//!   grabbing connection gets Pressed, Repeated at the keyboard's repeat
//!   delay and rate while the key is held (KWin repeats shortcut keys
//!   itself), and Released. A press of a key whose release was lost
//!   releases it first.
//! - A modifier-only grab fires when its modifiers are let go with nothing
//!   in between (the compositor's tap rule): Pressed, then Released.
//! - None while a surface inhibits shortcuts. While the session is locked
//!   only grabs marked `while_locked`, and never from a printable key
//!   without a modifier other than Shift.
//! - Grabs and held keys end with their connection.

use std::collections::VecDeque;
use std::time::Duration;

use caelum_ipc::{Event, GlobalGrab, KeyPhase};
use smithay::input::keyboard::KeysymHandle;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use super::keys::{Parsed, chords, parse, printable_unmodified};
use crate::state::State;

/// The most chords a sequence has (`QKeySequence`'s limit).
const MAX_CHORDS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chord {
    Key(u32, u8),
    Mods(u8),
}

#[derive(Debug)]
struct Grab {
    id: u32,
    chords: Vec<Chord>,
    while_locked: bool,
}

struct Held {
    code: u32,
    client: u64,
    id: u32,
    repeat: Option<RegistrationToken>,
}

/// The grabs of every connection, the recent presses and the held keys.
#[derive(Default)]
pub struct GlobalKeys {
    /// Per IPC connection, in the order they first grabbed.
    clients: Vec<(u64, Vec<Grab>)>,
    /// Both lookup chords of the last presses, oldest first.
    recent: VecDeque<[(u32, u8); 2]>,
    held: Vec<Held>,
}

fn grab_from(g: &GlobalGrab) -> Option<Grab> {
    if g.keys.is_empty() || g.keys.len() > MAX_CHORDS {
        return None;
    }
    let mut chords = Vec::with_capacity(g.keys.len());
    for (i, k) in g.keys.iter().enumerate() {
        match parse(k) {
            Ok(Parsed::Key(sym, mods)) => chords.push(Chord::Key(sym, mods)),
            // A lone modifier only as a whole shortcut.
            Ok(Parsed::ModifierOnly(m)) if g.keys.len() == 1 && i == 0 => {
                chords.push(Chord::Mods(m));
            }
            Ok(Parsed::ModifierOnly(_)) => return None,
            Err(e) => {
                tracing::warn!("global shortcut {:?}: {e}", g.keys);
                return None;
            }
        }
    }
    Some(Grab {
        id: g.id,
        chords,
        while_locked: g.while_locked,
    })
}

impl GlobalKeys {
    /// The grab a press matches: its chords `now` (primary, Latin), the
    /// presses before it in `recent`. Shortest sequence first, then the
    /// connection that grabbed first.
    fn find(&self, now: [(u32, u8); 2], locked: bool) -> Option<(u64, u32)> {
        let mut best: Option<(usize, u64, u32)> = None;
        for (client, grabs) in &self.clients {
            for g in grabs {
                if locked && !g.while_locked {
                    continue;
                }
                let n = g.chords.len();
                let Some(Chord::Key(s, m)) = g.chords.last() else {
                    continue;
                };
                if !now.contains(&(*s, *m)) || n - 1 > self.recent.len() {
                    continue;
                }
                let before = self.recent.iter().skip(self.recent.len() + 1 - n);
                let prefix_ok = g.chords[..n - 1]
                    .iter()
                    .zip(before)
                    .all(|(c, seen)| matches!(c, Chord::Key(s, m) if seen.contains(&(*s, *m))));
                if prefix_ok && best.is_none_or(|(len, ..)| n < len) {
                    best = Some((n, *client, g.id));
                }
            }
        }
        best.map(|(_, c, id)| (c, id))
    }

    fn find_mods(&self, mods: u8, locked: bool) -> Option<(u64, u32)> {
        self.clients.iter().find_map(|(client, grabs)| {
            grabs
                .iter()
                .find(|g| g.chords == [Chord::Mods(mods)] && (!locked || g.while_locked))
                .map(|g| (*client, g.id))
        })
    }

    /// Whether an application grabbed the single key `chord` (KWin's
    /// `globalShortcutsByKey`, which matches whole sequences).
    pub(super) fn grabbed(&self, chord: (u32, u8)) -> bool {
        self.clients.iter().any(|(_, grabs)| {
            grabs
                .iter()
                .any(|g| g.chords == [Chord::Key(chord.0, chord.1)])
        })
    }

    fn remember(&mut self, now: [(u32, u8); 2]) {
        if self.recent.len() == MAX_CHORDS - 1 {
            self.recent.pop_front();
        }
        self.recent.push_back(now);
    }
}

impl State {
    /// `Request::SetGlobalShortcuts` from IPC connection `client`.
    pub fn wm_set_global_shortcuts(
        &mut self,
        client: u64,
        grabs: Vec<GlobalGrab>,
    ) -> Result<Option<String>, String> {
        let parsed: Vec<Grab> = grabs.iter().filter_map(grab_from).collect();
        let refused = grabs.len() - parsed.len();
        let ids: Vec<u32> = parsed.iter().map(|g| g.id).collect();
        let gk = &mut self.wm.global_keys;
        match gk.clients.iter_mut().find(|(c, _)| *c == client) {
            Some((_, g)) => *g = parsed,
            None => gk.clients.push((client, parsed)),
        }
        // A held key whose grab went away stops repeating; its release is
        // still kept and reported (the client ignores it).
        for i in 0..self.wm.global_keys.held.len() {
            let h = &self.wm.global_keys.held[i];
            if h.client == client
                && !ids.contains(&h.id)
                && let Some(t) = self.wm.global_keys.held[i].repeat.take()
            {
                self.loop_handle.remove(t);
            }
        }
        Ok((refused > 0).then(|| format!("{refused} grabs could not be parsed")))
    }

    /// Hook: IPC connection `client` closed (`ipc.rs`).
    pub fn wm_global_keys_client_gone(&mut self, client: u64) {
        self.wm.global_keys.clients.retain(|(c, _)| *c != client);
        let (gone, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.wm.global_keys.held)
            .into_iter()
            .partition(|h| h.client == client);
        self.wm.global_keys.held = kept;
        for h in gone {
            if let Some(t) = h.repeat {
                self.loop_handle.remove(t);
            }
        }
    }

    fn global_now_ms(&self) -> u32 {
        let t: Duration = self.clock.now().into();
        t.as_millis() as u32
    }

    fn global_send(&mut self, client: u64, id: u32, phase: KeyPhase) {
        let time_ms = self.global_now_ms();
        self.ipc_send_to(client, &Event::GlobalShortcut { id, phase, time_ms });
    }

    /// Hook in the key filter: a non-modifier press no compositor shortcut
    /// or mode took. True when a grab took it (the caller keeps the key).
    pub(super) fn wm_global_press(
        &mut self,
        keysym: &KeysymHandle<'_>,
        bits: u8,
        code: u32,
        locked: bool,
    ) -> bool {
        if self.shortcuts_inhibited() {
            return false;
        }
        let now = chords(keysym, bits);
        let found = if locked && printable_unmodified(keysym.modified_sym().raw(), bits) {
            None
        } else {
            self.wm.global_keys.find(now, locked)
        };
        let Some((client, id)) = found else {
            if !locked {
                self.wm.global_keys.remember(now);
            }
            return false;
        };
        self.wm.global_keys.recent.clear();
        self.global_send(client, id, KeyPhase::Pressed);
        let repeat = self.global_repeat_timer(code);
        self.wm.global_keys.held.push(Held {
            code,
            client,
            id,
            repeat,
        });
        true
    }

    /// Repeats a held grab at the keyboard's delay and rate (none at rate 0).
    fn global_repeat_timer(&mut self, code: u32) -> Option<RegistrationToken> {
        let kb = &self.config.input.keyboard;
        if kb.repeat_rate_hz == 0 {
            return None;
        }
        let delay = Duration::from_millis(u64::from(kb.repeat_delay_ms));
        let every = Duration::from_micros(1_000_000 / u64::from(kb.repeat_rate_hz));
        self.loop_handle
            .insert_source(Timer::from_duration(delay), move |_, _, state| {
                let Some(h) = state.wm.global_keys.held.iter().find(|h| h.code == code) else {
                    return TimeoutAction::Drop;
                };
                let (client, id) = (h.client, h.id);
                state.global_send(client, id, KeyPhase::Repeated);
                TimeoutAction::ToDuration(every)
            })
            .ok()
    }

    /// Hook in the key filter: key `code` came up (or went down again with
    /// its release lost). Reports Released for the grab it held.
    pub(super) fn wm_global_release(&mut self, code: u32) {
        let Some(i) = self.wm.global_keys.held.iter().position(|h| h.code == code) else {
            return;
        };
        let h = self.wm.global_keys.held.swap_remove(i);
        if let Some(t) = h.repeat {
            self.loop_handle.remove(t);
        }
        self.global_send(h.client, h.id, KeyPhase::Released);
    }

    /// Hook in the modifier tap: the modifiers `mods` were tapped and no
    /// compositor shortcut took them.
    pub(super) fn wm_global_tap(&mut self, mods: u8) {
        if self.shortcuts_inhibited() {
            return;
        }
        let locked = self.is_locked();
        if let Some((client, id)) = self.wm.global_keys.find_mods(mods, locked) {
            self.global_send(client, id, KeyPhase::Pressed);
            self.global_send(client, id, KeyPhase::Released);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grab(id: u32, keys: &[&str]) -> GlobalGrab {
        GlobalGrab {
            id,
            keys: keys.iter().map(|k| (*k).to_owned()).collect(),
            while_locked: id >= 100,
        }
    }

    fn set(gk: &mut GlobalKeys, client: u64, grabs: &[GlobalGrab]) {
        gk.clients
            .push((client, grabs.iter().filter_map(grab_from).collect()));
    }

    fn chord(s: &str) -> [(u32, u8); 2] {
        match parse(s).unwrap() {
            Parsed::Key(sym, m) => [(sym, m), (sym, m)],
            Parsed::ModifierOnly(_) => panic!(),
        }
    }

    #[test]
    fn single_chords_and_sequences() {
        let mut gk = GlobalKeys::default();
        set(
            &mut gk,
            1,
            &[
                grab(1, &["Super+k"]),
                grab(2, &["Ctrl+x", "Ctrl+y"]),
                grab(3, &["Ctrl+y"]),
                grab(4, &["Super"]),
                grab(5, &["Super", "k"]),
            ],
        );
        // The unparsable modifier-in-a-sequence grab is refused.
        assert_eq!(gk.clients[0].1.len(), 4);
        assert_eq!(gk.find(chord("Super+k"), false), Some((1, 1)));
        assert_eq!(gk.find(chord("Super+K"), false), Some((1, 1)));
        // kglobalacceld checks the shortest suffix first: Ctrl+y alone wins.
        gk.remember(chord("Ctrl+x"));
        assert_eq!(gk.find(chord("Ctrl+y"), false), Some((1, 3)));
        assert_eq!(gk.find_mods(8, false), Some((1, 4)));
        assert_eq!(gk.find(chord("Alt+k"), false), None);
    }

    #[test]
    fn sequence_needs_its_prefix() {
        let mut gk = GlobalKeys::default();
        set(&mut gk, 7, &[grab(2, &["Ctrl+x", "Ctrl+y"])]);
        assert_eq!(gk.find(chord("Ctrl+y"), false), None);
        gk.remember(chord("Ctrl+x"));
        assert_eq!(gk.find(chord("Ctrl+y"), false), Some((7, 2)));
        // Something typed in between breaks it.
        gk.remember(chord("a"));
        assert_eq!(gk.find(chord("Ctrl+y"), false), None);
        // The ring keeps the last three presses before the current one.
        for k in ["b", "c", "Ctrl+x"] {
            gk.remember(chord(k));
        }
        assert_eq!(gk.recent.len(), 3);
        assert_eq!(gk.find(chord("Ctrl+y"), false), Some((7, 2)));
    }

    #[test]
    fn locked_needs_the_allow_list_and_first_client_wins() {
        let mut gk = GlobalKeys::default();
        set(&mut gk, 1, &[grab(1, &["XF86AudioPlay"])]);
        set(
            &mut gk,
            2,
            &[grab(100, &["XF86AudioPlay"]), grab(101, &["Super"])],
        );
        assert_eq!(gk.find(chord("XF86AudioPlay"), false), Some((1, 1)));
        assert_eq!(gk.find(chord("XF86AudioPlay"), true), Some((2, 100)));
        assert_eq!(gk.find_mods(8, true), Some((2, 101)));
    }
}
