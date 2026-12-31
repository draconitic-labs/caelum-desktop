//! Shortcuts: `config.shortcuts` parsed into a keysym table, matched the
//! way KWin and kglobalacceld match them, plus the keys the WM keeps while
//! a move, the switcher or the kill mode is active.
//!
//! - A shortcut fires on press. Its key's release is kept from clients too.
//! - Matching (KWin `Xkb::modifiersRelevantForGlobalShortcuts`): the
//!   modified keysym with Shift dropped when Shift produced it, except for
//!   letters (so `Alt+asciitilde` and `Super+Shift+d` both work).
//!   kglobalacceld's normalization: `ISO_Left_Tab` is `Shift+Tab` and
//!   `Sys_Req` is `Alt+Print`.
//! - A modifier-only shortcut (a lone `Super`) fires when the modifiers
//!   are released with no other key, button or scroll in between
//!   (kglobalacceld's `PressingModifierOnly` state).
//! - During a move or resize every key is kept: arrows move the pointer by
//!   8 (Ctrl 1, Alt 32), Enter and Space finish, Escape cancels (KWin
//!   `Window::keyPressEvent`).
//! - While the switcher is open, the walk shortcuts step it, Enter accepts,
//!   Escape cancels, arrows move, other keys are kept; releasing the
//!   shortcut's modifiers accepts (KWin `TabBox::modifiersReleased`).
//! - Escape cancels the kill mode. While the overview is open its keys
//!   (Escape, Enter, arrows) go to it and other keys to nobody.
//! - While the session is locked every key goes to the lock surface except
//!   the shortcuts kscreenlocker allows (`globalaccel.cpp`): volume and
//!   microphone, media, brightness, keyboard layout, sleep; never from a
//!   printable key without a modifier other than Shift. A lock ends the
//!   WM's modes and every input grab.
//! - A surface holding a keyboard-shortcuts-inhibitor (a VM viewer, a
//!   remote desktop) gets the keys of every shortcut; a mode the user
//!   already opened (move, switcher, overview, kill) keeps its keys.

use std::collections::HashMap;

use caelum_config::{Action, Shortcut};
use smithay::backend::input::KeyState;
use smithay::desktop::Window;
use smithay::input::keyboard::{KeysymHandle, ModifiersState, keysyms as k, xkb};
use smithay::utils::{Point, SERIAL_COUNTER};

use crate::state::State;

const SHIFT: u8 = 1;
const CTRL: u8 = 2;
const ALT: u8 = 4;
const SUPER: u8 = 8;

/// Whether `action`, bound to the key `sym` (0: modifier-only) with the
/// modifiers `bits`, may run while the session is locked: kscreenlocker's
/// allow-list in Caelum's actions (plus microphone volume and seeking),
/// and its rule that a printable key without a modifier other than Shift
/// is never a shortcut there (it would read out the password).
fn runs_while_locked(action: &Action, sym: u32, bits: u8) -> bool {
    if printable_unmodified(sym, bits) {
        return false;
    }
    use Action as A;
    matches!(
        action,
        A::VolumeUp { .. }
            | A::VolumeDown { .. }
            | A::MuteToggle
            | A::MicVolumeUp
            | A::MicVolumeDown
            | A::MicMuteToggle
            | A::MediaPlayPause
            | A::MediaPause
            | A::MediaStop
            | A::MediaNext
            | A::MediaPrevious
            | A::MediaSeek { .. }
            | A::BrightnessUp { .. }
            | A::BrightnessDown { .. }
            | A::KeyboardBrightnessUp
            | A::KeyboardBrightnessDown
            | A::KeyboardBacklightToggle
            | A::KeyboardLayoutNext
            | A::KeyboardLayoutLast
            | A::Suspend
            | A::Hibernate
    )
}

/// A printable key without a modifier other than Shift: never a shortcut
/// while locked (it would read out the password).
pub(super) fn printable_unmodified(sym: u32, bits: u8) -> bool {
    bits & !SHIFT == 0 && (0x20..=0x7e).contains(&sym)
}

/// What to do with a key event.
pub enum Filter {
    /// Send it to the focused client.
    Forward,
    /// Keep it from clients (already handled).
    Keep,
    /// Keep it and run the action once the key is processed.
    Run(Action),
    /// Keep it and activate the window whose own shortcut it is, once the
    /// key is processed (`window_keys.rs`).
    Activate(Window),
}

/// kglobalacceld's modifier-only states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tap {
    #[default]
    Normal,
    /// Only modifiers have been pressed since the last other input.
    Pressing,
    /// One of them was released (the shortcut fired); waiting for the rest.
    Releasing,
}

/// The parsed shortcut table and the keyboard state the WM tracks.
#[derive(Default)]
pub struct Keys {
    /// Built from the config on first use; `None` after a reload.
    table: Option<Table>,
    tap: Tap,
    tap_mods: u8,
    /// Keys whose press the WM kept: their release is kept too.
    kept: Vec<u32>,
}

#[derive(Default)]
struct Table {
    keys: HashMap<(u32, u8), Action>,
    modifier_only: HashMap<u8, Action>,
}

impl Keys {
    /// The config changed: rebuild the table on the next key.
    pub fn invalidate(&mut self) {
        self.table = None;
    }

    /// A pointer button or scroll: a held modifier is no longer a tap.
    pub fn cancel_tap(&mut self) {
        self.tap = Tap::Normal;
    }
}

fn mod_bit(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        "shift" => Some(SHIFT),
        "ctrl" | "control" => Some(CTRL),
        "alt" => Some(ALT),
        "super" | "meta" | "logo" | "win" => Some(SUPER),
        _ => None,
    }
}

/// The modifier a modifier key sets (by its unshifted keysym).
fn modifier_key(sym: u32) -> Option<u8> {
    match sym {
        k::KEY_Shift_L | k::KEY_Shift_R => Some(SHIFT),
        k::KEY_Control_L | k::KEY_Control_R => Some(CTRL),
        k::KEY_Alt_L | k::KEY_Alt_R | k::KEY_Meta_L | k::KEY_Meta_R => Some(ALT),
        k::KEY_Super_L | k::KEY_Super_R | k::KEY_Hyper_L | k::KEY_Hyper_R => Some(SUPER),
        _ => None,
    }
}

fn mods_bits(m: &ModifiersState) -> u8 {
    let mut b = 0;
    if m.shift {
        b |= SHIFT;
    }
    if m.ctrl {
        b |= CTRL;
    }
    if m.alt {
        b |= ALT;
    }
    if m.logo {
        b |= SUPER;
    }
    b
}

/// Lowercases Latin and Latin-1 letters (Qt keys ignore case).
fn lower(sym: u32) -> u32 {
    match sym {
        0x41..=0x5a | 0xc0..=0xd6 | 0xd8..=0xde => sym + 0x20,
        _ => sym,
    }
}

/// kglobalacceld's `correctKeyEvent`, plus case folding.
fn normalize(sym: u32, mods: u8) -> (u32, u8) {
    match sym {
        k::KEY_ISO_Left_Tab => (k::KEY_Tab, mods | SHIFT),
        k::KEY_Sys_Req => (k::KEY_Print, mods | ALT),
        _ => (lower(sym), mods),
    }
}

fn is_letter(sym: u32) -> bool {
    char::from_u32(xkb::keysym_to_utf32(sym.into())).is_some_and(char::is_alphabetic)
}

/// One `keys` entry: `Super+Alt+t`, `XF86AudioMute`, `Super`.
pub(super) enum Parsed {
    Key(u32, u8),
    ModifierOnly(u8),
}

pub(super) fn parse(s: &str) -> Result<Parsed, String> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    let (last, mods) = parts.split_last().ok_or("empty")?;
    let mut bits = 0;
    for m in mods {
        bits |= mod_bit(m).ok_or_else(|| format!("unknown modifier {m:?}"))?;
    }
    if let Some(b) = mod_bit(last) {
        return Ok(Parsed::ModifierOnly(bits | b));
    }
    // A lone "+" key is written "plus"; split leaves "" for "Ctrl++".
    let mut sym = xkb::keysym_from_name(last, xkb::KEYSYM_NO_FLAGS).raw();
    if sym == k::KEY_NoSymbol {
        sym = xkb::keysym_from_name(last, xkb::KEYSYM_CASE_INSENSITIVE).raw();
    }
    if sym == k::KEY_NoSymbol {
        return Err(format!("unknown key {last:?}"));
    }
    let (sym, bits) = normalize(sym, bits);
    Ok(Parsed::Key(sym, bits))
}

/// A key [`parse`] gave, written back in Caelum's syntax: the modifiers
/// in Qt's order and the keysym's name (`Super+Ctrl+Alt+Shift+comma`).
pub(super) fn chord_name((sym, mods): (u32, u8)) -> String {
    let mut s = String::new();
    for (bit, name) in [
        (SUPER, "Super"),
        (CTRL, "Ctrl"),
        (ALT, "Alt"),
        (SHIFT, "Shift"),
    ] {
        if mods & bit != 0 {
            s.push_str(name);
            s.push('+');
        }
    }
    s.push_str(&xkb::keysym_get_name(sym.into()));
    s
}

impl Table {
    fn build(shortcuts: &[Shortcut]) -> Table {
        let mut t = Table::default();
        for sc in shortcuts {
            for key in &sc.keys {
                match parse(key) {
                    Ok(Parsed::Key(sym, mods)) => {
                        t.keys
                            .entry((sym, mods))
                            .or_insert_with(|| sc.action.clone());
                    }
                    Ok(Parsed::ModifierOnly(mods)) => {
                        t.modifier_only
                            .entry(mods)
                            .or_insert_with(|| sc.action.clone());
                    }
                    Err(e) => tracing::warn!("shortcut {key:?}: {e}"),
                }
            }
        }
        t
    }

    /// The action for a pressed key (KWin's matching; then the Latin
    /// keysym of the key for non-Latin layouts).
    fn lookup(&self, keysym: &KeysymHandle<'_>, mods: u8) -> Option<&Action> {
        let [first, latin] = chords(keysym, mods);
        self.keys.get(&first).or_else(|| self.keys.get(&latin))
    }
}

/// The keys a pressed key matches for a window's own shortcut: those of
/// [`chords`], and the modified keysym with every modifier (a key recorded
/// with the Shift that made it, `Shift+exclam`).
pub(super) fn window_chords(keysym: &KeysymHandle<'_>, mods: u8) -> [(u32, u8); 3] {
    let [first, latin] = chords(keysym, mods);
    [first, latin, normalize(keysym.modified_sym().raw(), mods)]
}

/// The table keys a pressed key matches, in order: the modified keysym
/// with Shift dropped when Shift made it (except for letters), then the
/// Latin keysym of the key with every modifier (the first again when the
/// layout has none).
pub(super) fn chords(keysym: &KeysymHandle<'_>, mods: u8) -> [(u32, u8); 2] {
    let sym = keysym.modified_sym().raw();
    let base = keysym.raw_syms().first().map_or(sym, |s| s.raw());
    let mut m = mods;
    if m & SHIFT != 0 && sym != base && !is_letter(sym) {
        m &= !SHIFT;
    }
    let first = normalize(sym, m);
    let latin = keysym
        .raw_latin_sym_or_raw_current_sym()
        .map_or(first, |l| normalize(l.raw(), mods));
    [first, latin]
}

impl State {
    /// Hook in the keyboard filter (`input.rs` `on_key`).
    pub fn wm_filter_key(
        &mut self,
        mods: &ModifiersState,
        keysym: &KeysymHandle<'_>,
        state: KeyState,
    ) -> Filter {
        let code = keysym.raw_code().raw();
        let pressed = state == KeyState::Pressed;
        if !pressed && let Some(i) = self.wm.keys.kept.iter().position(|&c| c == code) {
            self.wm.keys.kept.swap_remove(i);
            self.wm_global_release(code);
            return Filter::Keep;
        }
        let bits = mods_bits(mods);
        let base = keysym.raw_syms().first().map_or(0, |s| s.raw());
        // Modifier keys always reach clients: Smithay sends modifier
        // changes only with forwarded keys, so a kept one would stick.
        if let Some(bit) = modifier_key(base) {
            self.wm_modifier_key(bit, bits, pressed);
            return Filter::Forward;
        }
        // A release whose press the client saw goes to the client.
        if !pressed {
            return Filter::Forward;
        }
        self.wm.keys.tap = Tap::Normal;
        let sym = keysym.modified_sym().raw();
        // A key still listed lost its release (kglobalacceld `releaseHeldKey`).
        self.wm.keys.kept.retain(|&c| c != code);
        self.wm_global_release(code);
        if self.is_locked() {
            // KWin's LockScreenFilter: the lock surface gets the key unless
            // it is a shortcut the lock screen allows.
            return match self.wm_shortcut(keysym, bits) {
                Some(a) if self.wm_may_run(&a, sym, bits) => {
                    self.wm.keys.kept.push(code);
                    Filter::Run(a)
                }
                _ if self.wm_global_press(keysym, bits, code, true) => {
                    self.wm.keys.kept.push(code);
                    Filter::Keep
                }
                _ => Filter::Forward,
            };
        }
        self.wm.keys.kept.push(code);
        if self.wm.grab.is_some() {
            self.wm_grab_key(sym, bits);
            return Filter::Keep;
        }

        let action = self.wm_shortcut(keysym, bits);

        if self.wm.switcher.is_some() {
            match action {
                Some(a @ Action::WalkWindows { .. }) => Filter::Run(a),
                _ => {
                    self.wm_switcher_key(sym);
                    Filter::Keep
                }
            }
        } else if sym == k::KEY_Escape && self.wm.kill_mode {
            self.wm_end_kill();
            Filter::Keep
        } else if (sym == k::KEY_Return || sym == k::KEY_KP_Enter) && self.wm.kill_mode {
            // Enter picks the window under the pointer, as a left click.
            self.wm_end_kill();
            let pos = self.pointer.current_location();
            if let (crate::input::Under::Window(w) | crate::input::Under::Titlebar(w, _), _) =
                self.under(pos)
                && let Err(e) = self.wm_kill(&w)
            {
                tracing::info!("kill window: {e}");
            }
            Filter::Keep
        } else if self.wm.overview.is_some() {
            match action {
                Some(a @ (Action::Overview | Action::Grid | Action::PresentWindows { .. })) => {
                    Filter::Run(a)
                }
                _ => {
                    // Text goes to the search field (KWin forwards what the
                    // window heap does not take).
                    // Space picks the selected window while there are any.
                    let plain = !(mods.ctrl || mods.alt || mods.logo);
                    let heap = self
                        .wm
                        .overview
                        .as_ref()
                        .is_some_and(|o| !o.slots.is_empty());
                    let typed = !(sym == k::KEY_space && heap)
                        && self.wm_overview_type(keysym.modified_sym().key_char(), plain);
                    if !typed {
                        self.wm_overview_key(sym);
                    }
                    Filter::Keep
                }
            }
        } else {
            match action {
                Some(a) if self.wm_may_run(&a, sym, bits) => Filter::Run(a),
                // Then the windows' own shortcuts, then what applications
                // registered (`global_keys.rs`).
                _ => {
                    if let Some(w) = self.wm_shortcut_window(keysym, bits) {
                        Filter::Activate(w)
                    } else if self.wm_global_press(keysym, bits, code, false) {
                        Filter::Keep
                    } else {
                        self.wm.keys.kept.pop();
                        Filter::Forward
                    }
                }
            }
        }
    }

    /// Whether a compositor shortcut is bound to `chord`, a key [`parse`]
    /// gave.
    pub(super) fn wm_key_bound(&mut self, chord: (u32, u8)) -> bool {
        let table = self
            .wm
            .keys
            .table
            .get_or_insert_with(|| Table::build(&self.config.shortcuts));
        table.keys.contains_key(&chord)
    }

    /// The action bound to the key, building the table on first use.
    fn wm_shortcut(&mut self, keysym: &KeysymHandle<'_>, bits: u8) -> Option<Action> {
        let table = self
            .wm
            .keys
            .table
            .get_or_insert_with(|| Table::build(&self.config.shortcuts));
        table.lookup(keysym, bits).cloned()
    }

    /// Whether a shortcut may run now: never for a surface that inhibits
    /// shortcuts, and while locked only those the lock screen allows.
    fn wm_may_run(&self, action: &Action, sym: u32, bits: u8) -> bool {
        // The escape hatch from a capturing surface works through it, as
        // KWin checks it inside the capture's own filter.
        let inhibited = self.shortcuts_inhibited() && *action != Action::ReleaseInputCapture;
        !inhibited && (!self.is_locked() || runs_while_locked(action, sym, bits))
    }

    /// Hook (`protocols/lock.rs`, a lock begins): ends what would take
    /// input meant for the lock surface. A move or resize is undone, the
    /// switcher and the overview close without activating, the kill mode
    /// ends, an open menu closes, and any other client grab ends.
    pub fn wm_locked(&mut self) {
        self.popup_grab_leave(None);
        self.wm_cancel_grab();
        self.wm_switcher_close(false);
        self.wm_overview_close(None);
        if self.wm.kill_mode {
            self.wm_end_kill();
        }
        self.wm.keys.cancel_tap();
        let pointer = self.pointer.clone();
        if pointer.is_grabbed() {
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), 0);
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.is_grabbed()
        {
            keyboard.unset_grab(self);
        }
    }

    /// A modifier key: the modifier-only state machine, and the switcher
    /// closing when its modifiers are let go.
    fn wm_modifier_key(&mut self, bit: u8, bits: u8, pressed: bool) {
        let keys = &mut self.wm.keys;
        if pressed {
            keys.tap = Tap::Pressing;
            keys.tap_mods = bit | bits;
            return;
        }
        if keys.tap == Tap::Pressing {
            keys.tap = Tap::Releasing;
            if keys.table.is_none() {
                keys.table = Some(Table::build(&self.config.shortcuts));
            }
            let tapped = keys.tap_mods;
            let action = keys
                .table
                .as_ref()
                .and_then(|t| t.modifier_only.get(&tapped))
                .cloned();
            match action {
                Some(a) if self.wm_may_run(&a, 0, bits) => {
                    self.loop_handle.insert_idle(move |s| {
                        if let Err(e) = s.run_shortcut(a) {
                            tracing::info!("shortcut: {e}");
                        }
                    });
                }
                _ => self.wm_global_tap(tapped),
            }
        }
        let keys = &mut self.wm.keys;
        keys.tap_mods = bits & !bit;
        if keys.tap_mods == 0 {
            keys.tap = Tap::Normal;
        }
        if let Some(s) = &self.wm.switcher {
            let held = (s.hold_alt && bits & ALT != 0)
                || (s.hold_super && bits & SUPER != 0)
                || (s.hold_ctrl && bits & CTRL != 0);
            if !held {
                self.wm_switcher_close(true);
            }
        }
        self.wm_activities_modifiers(bits & ALT != 0, bits & SUPER != 0, bits & CTRL != 0);
    }

    /// A key pressed while the switcher is open (not a walk shortcut).
    fn wm_switcher_key(&mut self, sym: u32) {
        let same_app = self.wm.switcher.as_ref().is_some_and(|s| s.same_app);
        let none = (false, false, false);
        match sym {
            k::KEY_Escape => self.wm_switcher_close(false),
            k::KEY_Return | k::KEY_KP_Enter | k::KEY_space => self.wm_switcher_close(true),
            k::KEY_Left | k::KEY_Up => self.wm_walk_windows(true, same_app, none),
            k::KEY_Right | k::KEY_Down => self.wm_walk_windows(false, same_app, none),
            _ => {}
        }
    }

    /// A key pressed during a move or resize (KWin `keyPressEvent`).
    fn wm_grab_key(&mut self, sym: u32, bits: u8) {
        let d = if bits & CTRL != 0 {
            1
        } else if bits & ALT != 0 {
            32
        } else {
            8
        };
        let delta = match sym {
            k::KEY_Left | k::KEY_KP_Left => (-d, 0),
            k::KEY_Right | k::KEY_KP_Right => (d, 0),
            k::KEY_Up | k::KEY_KP_Up => (0, -d),
            k::KEY_Down | k::KEY_KP_Down => (0, d),
            k::KEY_Return | k::KEY_KP_Enter | k::KEY_space => {
                let pointer = self.pointer.clone();
                pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), 0);
                return;
            }
            k::KEY_Escape => {
                self.wm_cancel_grab();
                return;
            }
            _ => return,
        };
        let p = self.pointer.current_location().to_i32_round() + Point::from(delta);
        self.wm_warp_pointer(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> (u32, u8) {
        match parse(s).unwrap() {
            Parsed::Key(sym, m) => (sym, m),
            Parsed::ModifierOnly(_) => panic!("{s} is modifier-only"),
        }
    }

    #[test]
    fn parses_names_and_modifiers() {
        assert_eq!(key("Super+Alt+t"), (u32::from('t'), SUPER | ALT));
        assert_eq!(key("Super+D"), (u32::from('d'), SUPER));
        assert_eq!(key("Alt+Shift+Tab"), (k::KEY_Tab, ALT | SHIFT));
        assert_eq!(key("Alt+ISO_Left_Tab"), (k::KEY_Tab, ALT | SHIFT));
        assert_eq!(
            key("XF86AudioRaiseVolume"),
            (k::KEY_XF86AudioRaiseVolume, 0)
        );
        assert_eq!(key("Ctrl+Alt+Delete"), (k::KEY_Delete, CTRL | ALT));
        assert_eq!(key("Super+Next"), (k::KEY_Next, SUPER));
        assert_eq!(key("Alt+asciitilde"), (k::KEY_asciitilde, ALT));
        assert!(matches!(parse("Super"), Ok(Parsed::ModifierOnly(SUPER))));
        assert!(matches!(parse("Meta+Shift"), Ok(Parsed::ModifierOnly(m)) if m == SUPER | SHIFT));
        assert!(parse("Super+NotAKey").is_err());
        assert!(parse("Hyperr+a").is_err());
    }

    #[test]
    fn locked_runs_only_lock_screen_shortcuts() {
        use Action as A;
        let allowed = [
            (A::VolumeUp { step: 5 }, k::KEY_XF86AudioRaiseVolume),
            (A::MuteToggle, k::KEY_XF86AudioMute),
            (A::MicMuteToggle, k::KEY_XF86AudioMicMute),
            (A::MediaPlayPause, k::KEY_XF86AudioPlay),
            (A::MediaNext, k::KEY_XF86AudioNext),
            (A::BrightnessDown { step: 5 }, k::KEY_XF86MonBrightnessDown),
        ];
        for (a, sym) in &allowed {
            assert!(runs_while_locked(a, *sym, 0), "{a:?}");
        }
        assert!(runs_while_locked(
            &A::KeyboardLayoutNext,
            u32::from('k'),
            SUPER | ALT
        ));
        assert!(runs_while_locked(&A::VolumeUp { step: 5 }, 0, CTRL | ALT));
        // A printable key without a modifier other than Shift would type
        // the password: never a shortcut while locked.
        assert!(!runs_while_locked(&A::MuteToggle, u32::from('m'), 0));
        assert!(!runs_while_locked(&A::MuteToggle, u32::from('M'), SHIFT));
        assert!(!runs_while_locked(&A::MediaNext, k::KEY_space, 0));
        assert!(runs_while_locked(&A::MuteToggle, u32::from('m'), CTRL));
        // Everything else waits for the unlock.
        let refused = [
            A::CloseWindow,
            A::KillWindow,
            A::Overview,
            A::ShowDesktop,
            A::WalkWindows {
                reverse: false,
                same_app: false,
            },
            A::SwitchDesktop { index: 1 },
            A::ToggleLauncher,
            A::ClipboardMenu,
            A::Screenshot {
                region: caelum_config::ScreenshotRegion::Screen,
            },
            A::Lock,
            A::LogoutPrompt,
            A::LogoutConfirm,
            A::RebootConfirm,
            A::PowerOffConfirm,
            A::Logout,
            A::PowerOff,
            A::Reboot,
            A::ReloadConfig,
            A::Launch {
                desktop_id: "org.kde.konsole.desktop".into(),
            },
            A::Spawn {
                command: vec!["foot".into()],
            },
        ];
        for a in &refused {
            assert!(!runs_while_locked(a, k::KEY_F1, SUPER), "{a:?}");
            assert!(!runs_while_locked(a, 0, SUPER), "{a:?}");
        }
    }
}
