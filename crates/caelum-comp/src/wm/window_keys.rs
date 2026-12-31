//! A window's own shortcut, which activates it: KWin's "Set Window
//! Shortcut…" (`Window::setShortcut`, `Workspace::setupWindowShortcut`,
//! `Workspace::windowShortcutUpdated`).
//!
//! - The window menu's entry and the "Setup Window Shortcut" shortcut ask
//!   the shell for a key ([`Event::WindowShortcutDialog`], KWin's
//!   `ShortcutDialog`, at the top-left of the client area); its OK sends
//!   `Request::SetWindowShortcut`.
//! - A key is taken only when it is free: no compositor shortcut, no
//!   application's grab and no other window has it
//!   (`Workspace::shortcutAvailable`). Otherwise the window is left without
//!   one, as KWin's `setShortcut` leaves it.
//! - The `shortcut` window rule decides first (`checkShortcut`): its keys
//!   are candidates, the window keeps its own when it is listed, else takes
//!   the first free one. A forced rule disables the menu entry.
//! - The key activates the window, raising it and switching to its desktop
//!   (KWin's `_k_session:` action, `activateWindow(window, true)`). It is
//!   matched after the compositor's shortcuts and before applications'
//!   grabs, never while locked or while a surface inhibits shortcuts.
//! - The window's caption shows it ([`super::caption`]).

use caelum_ipc::Event;
use smithay::desktop::Window;
use smithay::input::keyboard::KeysymHandle;

use super::WmData;
use super::keys::{Parsed, chord_name, parse, window_chords};
use crate::shell::window_id;
use crate::state::State;

/// A window's shortcut: the key in Caelum's syntax and what it matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowKey {
    /// Keysym names, modifiers in Qt's order (`Super+Ctrl+a`).
    pub keys: String,
    chord: (u32, u8),
}

impl WindowKey {
    /// One key with its modifiers; `None` for a lone modifier or a name
    /// that is no keysym.
    fn new(keys: &str) -> Option<WindowKey> {
        match parse(keys) {
            Ok(Parsed::Key(sym, mods)) => Some(WindowKey {
                keys: chord_name((sym, mods)),
                chord: (sym, mods),
            }),
            _ => None,
        }
    }
}

impl State {
    /// "Set Window Shortcut…": asks the shell for `w`'s key, over its client
    /// area (KWin's `setupWindowShortcut`).
    pub fn wm_setup_window_shortcut(&mut self, w: &Window) {
        let at = self.wm_loc(w);
        let keys = WmData::get(w)
            .shortcut
            .borrow()
            .as_ref()
            .map(|k| k.keys.clone());
        self.ipc_broadcast(&Event::WindowShortcutDialog {
            id: window_id(w),
            x: at.x,
            y: at.y,
            keys,
        });
    }

    /// The shell's answer: `keys` for `w`, or none, as the rules allow
    /// (KWin's `setShortcut` → `checkShortcut`).
    pub fn wm_set_window_shortcut(&mut self, w: &Window, keys: Option<String>) {
        let wanted = self.wm_rules_shortcut(w, keys.into_iter().collect(), false);
        if self.wm_take_shortcut(w, &wanted) {
            self.wm_shortcut_changed(w);
        }
    }

    /// KWin's `Window::setShortcut` once the rules have spoken: none for no
    /// keys; the one `w` has if listed; else the first free one, or none.
    /// True if it changed.
    pub(super) fn wm_take_shortcut(&mut self, w: &Window, keys: &[String]) -> bool {
        let keys: Vec<WindowKey> = keys.iter().filter_map(|k| WindowKey::new(k)).collect();
        let had = WmData::get(w).shortcut.borrow().clone();
        let next = match &had {
            Some(h) if keys.iter().any(|k| k.chord == h.chord) => had.clone(),
            _ => keys.into_iter().find(|k| self.wm_shortcut_free(w, k.chord)),
        };
        let changed = next != had;
        WmData::get(w).shortcut.replace(next);
        changed
    }

    /// The caption and the window lists follow a new shortcut (KWin's
    /// `setShortcutInternal`).
    pub(super) fn wm_shortcut_changed(&mut self, w: &Window) {
        self.ipc_window_changed(w);
        for o in self.space.outputs_for_element(w) {
            self.queue_redraw(&o);
        }
    }

    /// Whether `w` may take `chord` (KWin's `shortcutAvailable`): no
    /// compositor shortcut, application grab or other window has it.
    fn wm_shortcut_free(&mut self, w: &Window, chord: (u32, u8)) -> bool {
        let other = |o: &Window| {
            o != w
                && WmData::get(o)
                    .shortcut
                    .borrow()
                    .as_ref()
                    .is_some_and(|k| k.chord == chord)
        };
        !self.wm_key_bound(chord)
            && !self.wm.global_keys.grabbed(chord)
            && !self.wm.stack.iter().any(other)
    }

    /// The window whose own shortcut a pressed key is, if any.
    pub(super) fn wm_shortcut_window(&self, keysym: &KeysymHandle<'_>, mods: u8) -> Option<Window> {
        if self.shortcuts_inhibited() {
            return None;
        }
        let now = window_chords(keysym, mods);
        self.wm
            .stack
            .iter()
            .find(|w| {
                WmData::get(w)
                    .shortcut
                    .borrow()
                    .as_ref()
                    .is_some_and(|k| now.contains(&k.chord))
            })
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::WindowKey;

    #[test]
    fn keys_are_written_as_keysym_names_in_qts_order() {
        let k = |s: &str| WindowKey::new(s).map(|k| k.keys);
        assert_eq!(k("Ctrl+Super+A").as_deref(), Some("Super+Ctrl+a"));
        assert_eq!(k("Shift+Alt+0x2c").as_deref(), Some("Alt+Shift+comma"));
        assert_eq!(k("Ctrl+plus").as_deref(), Some("Ctrl+plus"));
        assert_eq!(k("Super+F2").as_deref(), Some("Super+F2"));
        assert_eq!(k("Super"), None, "a lone modifier");
        assert_eq!(k("Ctrl+bogus"), None);
        assert_eq!(
            WindowKey::new("ctrl+super+a"),
            WindowKey::new("Super+Ctrl+a"),
            "the same key"
        );
    }
}
