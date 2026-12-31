//! xdg-activation: focus handed from one client to another (a launcher
//! starting an app, a notification's action, a link opening a browser).
//!
//! Policy (focus-stealing prevention as in KWin and Mutter): a token may
//! activate when its creator has the keyboard, or created it with the
//! serial of a click on its surface, no older than its focus. Activation
//! within [`TOKEN_LIFE`] raises and focuses the window, even minimized;
//! anything else marks the window as asking for attention.

use std::borrow::Cow;
use std::time::Duration;

use caelum_ipc::Request;
use smithay::delegate_xdg_activation;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};

use crate::shell::window_id;
use crate::state::State;

/// How long a token may be used to take focus.
const TOKEN_LIFE: Duration = Duration::from_secs(10);
/// How long an unused token is remembered: after [`TOKEN_LIFE`] it only
/// marks its window as asking for attention, for an app that starts slowly.
/// Many are never used, and each keeps the surface it was made for, with
/// that surface's icon buffers and their descriptors.
const TOKEN_KEPT: Duration = Duration::from_secs(60);

/// Whether a token may take focus, decided when it was created.
struct MayActivate(bool);

impl State {
    fn token_may_activate(&self, data: &XdgActivationTokenData) -> bool {
        let Some(creator) = data.client_id.as_ref() else {
            return false;
        };
        let keyboard = self.seat.get_keyboard();
        let kbd_client = keyboard
            .and_then(|k| k.current_focus())
            .and_then(|f| f.wl_surface().map(Cow::into_owned))
            .and_then(|s| s.client())
            .map(|c| c.id());
        // Whatever serial it gives: a menu item's click is older than the
        // focus its window got back when the menu closed (KWin's
        // `requestToken` asks no serial of the active window either).
        if kbd_client.as_ref() == Some(creator) {
            return true;
        }
        let ptr_client = self
            .pointer
            .current_focus()
            .and_then(|s| s.client())
            .map(|c| c.id());
        let enter = self.pointer.last_enter();
        data.serial.as_ref().is_some_and(|(serial, _)| {
            ptr_client.as_ref() == Some(creator)
                && enter.is_none_or(|e| serial.is_no_older_than(&e))
        })
    }
}

impl State {
    /// A token for [`Request::ActivationToken`]: the launcher running a
    /// D-Bus runner's match hands it to that runner, as KRunner hands over
    /// its focused window's token. The control socket may already activate
    /// any window (`ActivateWindow`), so the token may activate, within
    /// [`TOKEN_LIFE`] as any other.
    pub(crate) fn ipc_activation_token(&mut self) -> String {
        self.expire_tokens();
        let (token, data) = self.protocols.activation.create_external_token(None);
        data.user_data.insert_if_missing(|| MayActivate(true));
        (**token).to_owned()
    }

    fn expire_tokens(&mut self) {
        self.protocols
            .activation
            .retain_tokens(|_, data| data.timestamp.elapsed() < TOKEN_KEPT);
    }
}

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.protocols.activation
    }

    /// Every token is kept for a while (a refused one still marks its window
    /// urgent).
    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        self.expire_tokens();
        let may = self.token_may_activate(&data);
        // KWin shows a granted token's application starting.
        if may && let Some(app) = data.app_id.clone() {
            self.fx_startup_added(&app);
        }
        data.user_data.insert_if_missing(|| MayActivate(may));
        true
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        let Some(window) = self.window_for_surface(&surface) else {
            return;
        };
        // A token is good for one activation.
        self.protocols.activation.remove_token(&token);
        // KWin's `activateSurface` ends the startup feedback.
        self.fx_startup_clear(None);
        let may = data.user_data.get::<MayActivate>().is_some_and(|m| m.0)
            && data.timestamp.elapsed() < TOKEN_LIFE;
        if may {
            self.toplevel_request(Request::ActivateWindow {
                id: window_id(&window),
            });
        } else {
            self.wm_set_urgent(&window, true);
        }
    }
}
delegate_xdg_activation!(State);
