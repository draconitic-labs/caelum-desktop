//! Protocols whose handling is a delegate and a few lines: viewporter,
//! fractional scale, cursor shape, single-pixel buffer, content type,
//! alpha modifier, xdg-foreign, xdg-dialog, xdg-toplevel-icon,
//! xdg-toplevel-tag, xdg-system-bell, presentation time, KDE server
//! decoration and security context.

use std::cell::RefCell;
use std::sync::Arc;

use caelum_config::DecorationPolicy;
use smithay::backend::renderer::element::RenderElementStates;
use smithay::desktop::utils::{
    OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
    surface_primary_scanout_output,
};
use smithay::desktop::{Window, layer_map_for_output};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel;
use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::{
    Mode as KdeMode, OrgKdeKwinServerDecoration,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, WEnum};
use smithay::utils::{Monotonic, SERIAL_COUNTER};
use smithay::wayland::compositor::{add_post_commit_hook, get_parent, get_role, with_states};
use smithay::wayland::fractional_scale::{FractionalScaleHandler, with_fractional_scale};
use smithay::wayland::presentation::Refresh;
use smithay::wayland::security_context::{
    SecurityContext, SecurityContextHandler, SecurityContextListenerSource,
};
use smithay::wayland::shell::kde::decoration::{KdeDecorationHandler, KdeDecorationState};
use smithay::wayland::shell::xdg::ToplevelSurface;
use smithay::wayland::shell::xdg::dialog::XdgDialogHandler;
use smithay::wayland::xdg_foreign::{XdgForeignHandler, XdgForeignState};
use smithay::wayland::xdg_toplevel_icon::XdgToplevelIconHandler;
use smithay::wayland::xdg_toplevel_tag::XdgToplevelTagHandler;
use smithay::{
    delegate_alpha_modifier, delegate_content_type, delegate_cursor_shape,
    delegate_fractional_scale, delegate_kde_decoration, delegate_presentation,
    delegate_security_context, delegate_single_pixel_buffer, delegate_viewporter,
    delegate_xdg_dialog, delegate_xdg_foreign, delegate_xdg_toplevel_icon,
    delegate_xdg_toplevel_tag,
};

use crate::state::{ClientState, State};

delegate_viewporter!(State);
delegate_single_pixel_buffer!(State);
delegate_content_type!(State);
delegate_alpha_modifier!(State);
delegate_cursor_shape!(State);
delegate_presentation!(State);

/// True for clients that may use privileged globals (screen capture,
/// clipboard control, input injection, output control, locking): every
/// client except those that came through a security-context listener
/// (Flatpak and other sandboxes).
pub fn unsandboxed(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_none_or(|s| s.security_context.is_none())
}

impl FractionalScaleHandler for State {
    /// The preferred scale is the one of the output the surface (or its
    /// root) is shown on, else of the output its window is on, else of
    /// the first output. A surface with no role yet gets it at its first
    /// commit instead (`first_commit_scale`).
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        if get_role(&surface).is_none() {
            with_states(&surface, |s| {
                s.data_map
                    .insert_if_missing_threadsafe(ScaleAtCommit::default)
            });
            add_post_commit_hook::<State, _>(&surface, |state, _, surface| {
                state.first_commit_scale(surface)
            });
            return;
        }
        self.send_preferred_scale(&surface);
    }
}
delegate_fractional_scale!(State);

/// Set on a surface whose preferred scale waits for its first commit.
#[derive(Default)]
struct ScaleAtCommit(std::sync::atomic::AtomicBool);

impl State {
    /// Sends `surface` the preferred scale of the output it is shown on
    /// (see [`State::new_fractional_scale`]).
    fn send_preferred_scale(&self, surface: &WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let output = with_states(&root, |s| surface_primary_scanout_output(&root, s))
            .or_else(|| self.outputs_for_surface(&root).into_iter().next())
            .or_else(|| self.outputs.first().map(|o| o.output.clone()));
        if let Some(output) = output {
            let scale = output.current_scale().fractional_scale();
            with_states(surface, |s| {
                with_fractional_scale(s, |fs| fs.set_preferred_scale(scale));
            });
        }
    }

    /// The first commit of a surface that had no role when its client
    /// asked for its fractional scale. KWin sends a preferred scale only
    /// once the surface has one, so a bare surface hears nothing; Qt
    /// relies on that while it reconnects after a compositor restart: it
    /// makes its surfaces again before its screens are back, and a scale
    /// event then (QWaylandWindow::setScale, devicePixelRatio) reads a
    /// screen it no longer has and crashes (Spectacle). The first commit
    /// comes with the role, before the first buffer, so that buffer is
    /// still drawn at the right scale.
    fn first_commit_scale(&self, surface: &WlSurface) {
        let due = with_states(surface, |s| {
            s.data_map
                .get::<ScaleAtCommit>()
                .is_some_and(|f| !f.0.swap(true, std::sync::atomic::Ordering::Relaxed))
        });
        if due {
            self.send_preferred_scale(surface);
        }
    }
}

impl XdgForeignHandler for State {
    fn xdg_foreign_state(&mut self) -> &mut XdgForeignState {
        &mut self.protocols.xdg_foreign
    }
}
delegate_xdg_foreign!(State);

/// Modality is the WM's business (it keeps a modal dialog above its
/// parent); the protocol state is kept by Smithay for it to read.
impl XdgDialogHandler for State {
    fn modal_changed(&mut self, toplevel: ToplevelSurface, is_modal: bool) {
        if let Some(w) = self.wm_window_for_toplevel(toplevel.wl_surface()) {
            self.modality_changed(&w, is_modal);
        }
    }
}
delegate_xdg_dialog!(State);

impl State {
    /// `w`, a Wayland or X11 window, became modal or no longer is.
    pub(crate) fn modality_changed(&mut self, w: &Window, is_modal: bool) {
        // A modal dialog's parent dims (`wm::effects`, KWin's dialogparent).
        self.fx_modality_changed(w);
        // Its main window takes no input from now on: the focus it has goes
        // to the dialog, as it would at the next click.
        if is_modal
            && let Some(active) = self.active_window.clone()
            && self.wm_find_modal(&active).as_ref() == Some(w)
        {
            self.focus_window(w, SERIAL_COUNTER.next_serial());
        }
    }
}

/// Icons are kept in the toplevel's cached state by Smithay; the shell
/// shows theme icons by app id, so nothing more is needed here.
impl XdgToplevelIconHandler for State {
    fn set_icon(&mut self, _toplevel: XdgToplevel, _surface: WlSurface) {}
}
delegate_xdg_toplevel_icon!(State);

impl XdgToplevelTagHandler for State {}
delegate_xdg_toplevel_tag!(State);

// The system bell: `bell.rs`.

/// GTK3 and older Qt apps ask for server-side decorations through KDE's
/// protocol instead of xdg-decoration. A surface's object, the mode its
/// client last asked for (KWin's `ServerSideDecorationInterface`) and the
/// mode it was last told.
#[derive(Clone)]
struct Kde {
    object: OrgKdeKwinServerDecoration,
    asked: Option<KdeMode>,
    sent: Option<KdeMode>,
}

#[derive(Default)]
struct KdeDecoration(RefCell<Option<Kde>>);

fn kde_decoration(surface: &WlSurface) -> Option<Kde> {
    with_states(surface, |s| {
        s.data_map
            .get::<KdeDecoration>()
            .and_then(|k| k.0.borrow().clone())
    })
}

fn set_kde_decoration(surface: &WlSurface, value: Option<Kde>) {
    with_states(surface, |s| {
        s.data_map.insert_if_missing(KdeDecoration::default);
        if let Some(k) = s.data_map.get::<KdeDecoration>() {
            *k.0.borrow_mut() = value;
        }
    });
}

impl State {
    /// The mode a surface with a KDE decoration object is told, as KWin's
    /// `preferredDecorationMode` and `configureServerDecoration` pick it
    /// from the window's decoration policy: none for none, server-side for
    /// server and shadow, and for the client's preference what the client
    /// asked for (GTK 3 asks for client-side on header-bar windows), the
    /// manager's default until it asks (server-side when the config
    /// prefers it). `None` without such an object.
    pub fn kde_decoration_mode(&self, surface: &WlSurface) -> Option<KdeMode> {
        let asked = kde_decoration(surface)?.asked;
        let policy = self
            .window_for_surface(surface)
            .map(|w| crate::wm::WmData::get(&w).decoration.get())
            .unwrap_or_default();
        let default = if self.config.windows.decorations.prefer_server_side {
            KdeMode::Server
        } else {
            KdeMode::Client
        };
        Some(match policy {
            DecorationPolicy::None => KdeMode::None,
            DecorationPolicy::Server | DecorationPolicy::Shadow => KdeMode::Server,
            DecorationPolicy::ClientPreference => asked.unwrap_or(default),
        })
    }

    /// Tells `surface`'s KDE decoration object the mode that goes with its
    /// window's policy, if it changed (KWin's `configureDecoration`, run
    /// when the policy or the client's wish changes). The toplevel's xdg
    /// state, which the title-bar code reads, is left to the caller.
    pub fn kde_decoration_send(&self, surface: &WlSurface) {
        let (Some(mut kde), Some(mode)) =
            (kde_decoration(surface), self.kde_decoration_mode(surface))
        else {
            return;
        };
        if kde.sent != Some(mode) {
            kde.object.mode(mode);
            kde.sent = Some(mode);
            set_kde_decoration(surface, Some(kde));
        }
    }

    /// Sends the mode and puts it into the toplevel's xdg state, where the
    /// title-bar code reads it (Smithay sends no xdg-decoration event for
    /// a toplevel without an xdg-decoration object).
    fn kde_decoration_apply(&mut self, surface: &WlSurface) {
        self.kde_decoration_send(surface);
        let toplevel = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .find(|t| t.wl_surface() == surface)
            .cloned();
        if let Some(t) = toplevel {
            self.decoration_settle(&t);
        }
    }
}

/// KWin's handling: the object is told its mode when it is made and
/// whenever its window's policy or the client's wish changes; a request
/// for the mode the client already asked for (its acknowledgement) changes
/// nothing, so the two sides cannot loop.
impl KdeDecorationHandler for State {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.protocols.kde_decoration
    }

    fn new_decoration(&mut self, surface: &WlSurface, decoration: &OrgKdeKwinServerDecoration) {
        let kde = Kde {
            object: decoration.clone(),
            asked: None,
            sent: None,
        };
        set_kde_decoration(surface, Some(kde));
        self.kde_decoration_apply(surface);
    }

    fn request_mode(
        &mut self,
        surface: &WlSurface,
        decoration: &OrgKdeKwinServerDecoration,
        mode: WEnum<KdeMode>,
    ) {
        let asked = match mode {
            WEnum::Value(m) => m,
            WEnum::Unknown(_) => KdeMode::Client,
        };
        let mut kde = kde_decoration(surface).unwrap_or(Kde {
            object: decoration.clone(),
            asked: None,
            sent: None,
        });
        if kde.asked == Some(asked) {
            return;
        }
        // The protocol answers every new wish with a mode event.
        kde.asked = Some(asked);
        kde.sent = None;
        set_kde_decoration(surface, Some(kde));
        self.kde_decoration_apply(surface);
    }

    fn release(&mut self, _decoration: &OrgKdeKwinServerDecoration, surface: &WlSurface) {
        set_kde_decoration(surface, None);
    }
}
delegate_kde_decoration!(State);

/// Clients connecting through a sandbox's listener socket carry their
/// security context, which hides the privileged globals from them.
impl SecurityContextHandler for State {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        let res = self
            .loop_handle
            .insert_source(source, move |stream, _, state| {
                let data = ClientState {
                    security_context: Some(context.clone()),
                    ..ClientState::default()
                };
                if let Err(e) = state.display_handle.insert_client(stream, Arc::new(data)) {
                    tracing::warn!("adding sandboxed client: {e}");
                }
            });
        if let Err(e) = res {
            tracing::warn!("security context listener: {e}");
        }
    }
}
delegate_security_context!(State);

/// Collects the presentation feedback of every surface shown in a frame of
/// `output`. The backend reports it with `presented` when the frame reaches
/// the screen (headless and winit: right after rendering; DRM: at the flip).
pub fn take_presentation_feedback(
    state: &State,
    output: &Output,
    states: &RenderElementStates,
) -> OutputPresentationFeedback {
    let mut feedback = OutputPresentationFeedback::new(output);
    let flags = |s: &WlSurface, _: &_| surface_presentation_feedback_flags_from_states(s, states);
    for w in state.space.elements() {
        if state.space.outputs_for_element(w).contains(output) {
            w.take_presentation_feedback(&mut feedback, surface_primary_scanout_output, flags);
        }
    }
    for l in layer_map_for_output(output).layers() {
        l.take_presentation_feedback(&mut feedback, surface_primary_scanout_output, flags);
    }
    feedback
}

/// Reports a frame of `output` as presented at `at` (monotonic; headless:
/// its virtual vblank) or now (winit, which has no flip time).
pub fn present_now(
    state: &mut State,
    output: &Output,
    states: &RenderElementStates,
    at: Option<std::time::Duration>,
) {
    let mut feedback = take_presentation_feedback(state, output, states);
    let refresh = output
        .current_mode()
        .map(|m| m.refresh)
        .filter(|&r| r > 0)
        .map_or(Refresh::Unknown, |mhz| {
            Refresh::fixed(std::time::Duration::from_nanos(
                1_000_000_000_000 / mhz as u64,
            ))
        });
    let when = at.map_or_else(|| state.clock.now(), smithay::utils::Time::from);
    let seq = state.protocols.frame_seq;
    use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;
    // A tearing frame (headless) is shown when composed, not at a vblank.
    let tearing = state
        .outputs
        .iter()
        .any(|o| &o.output == output && o.tearing);
    let kind = if tearing { Kind::empty() } else { Kind::Vsync };
    feedback.presented::<_, Monotonic>(when, refresh, seq, kind);
}
