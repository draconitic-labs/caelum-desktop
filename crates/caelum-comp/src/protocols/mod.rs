//! Extra Wayland protocols, the idle policy and the clipboard bridge: what
//! KWin offers applications beyond the basics.
//!
//! One file per protocol family, each with its `delegate_*!` and handler
//! impls for `State`. Globals are created in [`Protocols::new`]; their state
//! lives in the fields of [`Protocols`] (`State::protocols`).

pub mod activation;
pub mod bell;
pub mod blur;
pub mod capture;
pub mod cast;
pub mod clipboard;
pub mod clipboard_x11;
pub mod color_management;
pub mod color_representation;
pub mod commit_timing;
pub mod eis;
pub mod external_brightness;
pub mod fixes;
pub mod frame;
pub mod gamma;
pub mod idle;
pub mod image_copy;
pub mod input;
pub mod kde_effects;
pub mod kde_screencast;
pub mod keystate;
pub mod lock;
pub mod kde_output;
pub mod output_management;
pub mod palette;
pub mod picker;
pub mod plasma_shell;
pub mod pointer_meta;
pub mod remote;
pub mod screencopy;
pub mod shadow;
pub mod simple;
pub mod toplevel;
pub mod toplevel_drag;
pub mod warp;
pub mod xwayland_grab;

use caelum_config::Config;
use smithay::backend::renderer::element::RenderElementStates;
use smithay::output::Output;
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::wayland::alpha_modifier::AlphaModifierState;
use smithay::wayland::content_type::ContentTypeState;
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::fifo::FifoManagerState;
use smithay::wayland::fractional_scale::FractionalScaleManagerState;
use smithay::wayland::idle_inhibit::IdleInhibitManagerState;
use smithay::wayland::input_method::InputMethodManagerState;
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::pointer_gestures::PointerGesturesState;
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::security_context::SecurityContextState;
use smithay::wayland::shell::kde::decoration::KdeDecorationState;
use smithay::wayland::shell::xdg::dialog::XdgDialogState;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::tablet_manager::TabletManagerState;
use smithay::wayland::text_input::TextInputManagerState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
use smithay::wayland::xdg_activation::XdgActivationState;
use smithay::wayland::xdg_foreign::XdgForeignState;
use smithay::wayland::xdg_toplevel_icon::XdgToplevelIconManager;
use smithay::wayland::xdg_toplevel_tag::XdgToplevelTagManager;

use crate::state::State;

/// Globals and state of the extra protocols, owned by `State`.
pub struct Protocols {
    pub viewporter: ViewporterState,
    pub fractional_scale: FractionalScaleManagerState,
    pub cursor_shape: CursorShapeManagerState,
    pub single_pixel: SinglePixelBufferState,
    pub content_type: ContentTypeState,
    pub alpha_modifier: AlphaModifierState,
    pub xdg_foreign: XdgForeignState,
    pub xdg_dialog: XdgDialogState,
    pub toplevel_icon: XdgToplevelIconManager,
    pub toplevel_tag: XdgToplevelTagManager,
    pub system_bell: bell::SystemBell,
    pub presentation: PresentationState,
    pub kde_decoration: KdeDecorationState,
    pub security_context: SecurityContextState,
    pub tablet: TabletManagerState,
    pub relative_pointer: RelativePointerManagerState,
    pub pointer_gestures: PointerGesturesState,
    pub pointer_constraints: PointerConstraintsState,
    pub shortcuts_inhibit: KeyboardShortcutsInhibitState,
    pub virtual_keyboard: VirtualKeyboardManagerState,
    /// Only while an input method is connected (`State::text_input_follow_input_method`).
    pub text_input: Option<TextInputManagerState>,
    pub input_method: InputMethodManagerState,
    pub dwell: input::Dwell,
    /// The surface whose input capture Meta+Shift+Esc released
    /// (`input.rs`, `release_input_capture`).
    pub input_released: Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    pub activation: XdgActivationState,
    pub fifo: FifoManagerState,
    pub output_management: output_management::OutputManagement,
    /// The Display page's protocols (`kde_output.rs`).
    pub kde_output: kde_output::KdeOutput,
    pub idle: idle::Idle,
    pub idle_inhibit: IdleInhibitManagerState,
    pub lock: lock::Lock,
    pub clipboard: clipboard::Clipboard,
    pub toplevels: toplevel::Toplevels,
    pub capture: capture::Capture,
    pub screencopy: screencopy::Screencopy,
    pub image_copy: image_copy::ImageCopy,
    pub cast: cast::CastState,
    pub picker: Option<picker::Picker>,
    pub gamma: gamma::GammaControls,
    /// Output and surface colour descriptions (`color.rs`).
    pub color: crate::color::ColorState,
    pub color_management: color_management::ColorManagement,
    /// Remote input: the key merge, the EIS server (remote.rs, eis.rs).
    pub remote: remote::Remote,
    /// Frames rendered on any output (the presentation sequence for
    /// backends without a hardware counter).
    pub frame_seq: u64,
    /// KWin's D-Bus screenshots and window picks (`kwin/`).
    pub kwin: crate::kwin::Kwin,
    /// Xwayland's keyboard grabs (`xwayland_grab.rs`).
    pub xwayland_grabs: xwayland_grab::XwaylandGrabs,
    /// Windows dragged along with drags (`toplevel_drag.rs`).
    pub toplevel_drag: toplevel_drag::ToplevelDrags,
    /// Background blur (`blur.rs`).
    pub blur: blur::Blur,
    /// Lock and modifier key states told to clients (`keystate.rs`).
    pub keystate: keystate::Keystates,
}

impl std::fmt::Debug for Protocols {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Protocols").finish_non_exhaustive()
    }
}

impl Protocols {
    /// Creates the extra globals; called once from `State::new`.
    pub fn new(
        dh: &DisplayHandle,
        config: &Config,
        primary: &smithay::wayland::selection::primary_selection::PrimarySelectionState,
    ) -> Protocols {
        use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeDefault;
        let kde_default = if config.windows.decorations.prefer_server_side {
            KdeDefault::Server
        } else {
            KdeDefault::Client
        };
        let mut toplevel_icon = XdgToplevelIconManager::new::<State>(dh);
        // Sizes the panel's task manager draws at 1x and 2x.
        for size in [16, 22, 32, 48, 64] {
            toplevel_icon.add_icon_size(size);
        }
        input::virtual_pointer_global(dh);
        frame::tearing_global(dh);
        commit_timing::global(dh);
        output_management::global(dh);
        kde_output::global(dh);
        kde_screencast::global(dh);
        shadow::global(dh);
        palette::global(dh);
        toplevel_drag::global(dh);
        kde_effects::global(dh);
        blur::global(dh);
        warp::global(dh);
        keystate::global(dh);
        plasma_shell::global(dh);
        fixes::global(dh);
        color_representation::global(dh);
        Protocols {
            viewporter: ViewporterState::new::<State>(dh),
            fractional_scale: FractionalScaleManagerState::new::<State>(dh),
            cursor_shape: CursorShapeManagerState::new::<State>(dh),
            single_pixel: SinglePixelBufferState::new::<State>(dh),
            content_type: ContentTypeState::new::<State>(dh),
            alpha_modifier: AlphaModifierState::new::<State>(dh),
            xdg_foreign: XdgForeignState::new::<State>(dh),
            xdg_dialog: XdgDialogState::new::<State>(dh),
            toplevel_icon,
            toplevel_tag: XdgToplevelTagManager::new::<State>(dh),
            system_bell: bell::SystemBell::new(dh),
            presentation: PresentationState::new::<State>(dh, libc::CLOCK_MONOTONIC as u32),
            kde_decoration: KdeDecorationState::new::<State>(dh, kde_default),
            security_context: SecurityContextState::new::<State, _>(dh, simple::unsandboxed),
            tablet: TabletManagerState::new::<State>(dh),
            relative_pointer: RelativePointerManagerState::new::<State>(dh),
            pointer_gestures: PointerGesturesState::new::<State>(dh),
            pointer_constraints: PointerConstraintsState::new::<State>(dh),
            shortcuts_inhibit: KeyboardShortcutsInhibitState::new::<State>(dh),
            virtual_keyboard: VirtualKeyboardManagerState::new::<State, _>(dh, simple::unsandboxed),
            text_input: None,
            input_method: InputMethodManagerState::new::<State, _>(dh, simple::unsandboxed),
            dwell: input::Dwell::default(),
            input_released: None,
            activation: XdgActivationState::new::<State>(dh),
            fifo: FifoManagerState::new::<State>(dh),
            output_management: output_management::OutputManagement::default(),
            kde_output: kde_output::KdeOutput::default(),
            idle: idle::Idle::new(dh),
            idle_inhibit: IdleInhibitManagerState::new::<State>(dh),
            lock: lock::Lock::new(dh),
            clipboard: clipboard::Clipboard::new(dh, primary),
            toplevels: toplevel::Toplevels::new(dh),
            capture: capture::Capture::default(),
            screencopy: screencopy::Screencopy::new(dh),
            image_copy: image_copy::ImageCopy::new(dh),
            cast: cast::CastState::default(),
            picker: None,
            gamma: gamma::GammaControls::new(dh),
            color: crate::color::ColorState::default(),
            color_management: color_management::ColorManagement::new(dh),
            remote: remote::Remote::default(),
            frame_seq: 0,
            kwin: crate::kwin::Kwin::default(),
            xwayland_grabs: xwayland_grab::XwaylandGrabs::new(dh),
            toplevel_drag: toplevel_drag::ToplevelDrags::default(),
            blur: blur::Blur::default(),
            keystate: keystate::Keystates::default(),
        }
    }
}

impl State {
    /// Hook: after every dispatch of the event loop (`State::after_dispatch`).
    pub fn protocols_after_dispatch(&mut self) {
        self.lock_after_dispatch();
        self.clipboard_after_dispatch();
        self.toplevels_after_dispatch();
        self.capture_after_dispatch();
        self.output_management_after_dispatch();
        self.kde_output_after_dispatch();
        self.color_after_dispatch();
        self.toplevel_drag_after_dispatch();
        self.text_input_follow_input_method();
    }

    /// Hook: after a frame of `output` was rendered (each backend's
    /// `render`), with the damage the frame repaired (`None`: unknown, treat
    /// as full). Backends without a real flip time (headless, winit) also
    /// call [`State::protocols_frame_presented`] right after.
    pub fn protocols_frame_rendered(&mut self, output: &Output, states: &RenderElementStates) {
        self.protocols.frame_seq += 1;
        self.lock_frame_rendered(output, states);
        self.frame_paced(output);
        self.capture_frame_rendered(output);
    }

    /// Hook: an IPC client disconnected (`ipc.rs`): what it held ends.
    pub fn protocols_ipc_client_gone(&mut self, client: u64) {
        self.idle_ipc_client_gone(client);
        self.cast_client_gone(client);
        self.picker_client_gone(client);
        self.remote_ipc_client_gone(client);
    }

    /// Hook: the config was reloaded (`action.rs`).
    pub fn protocols_config_reloaded(&mut self) {
        self.idle_rearm();
        self.color_config_reloaded();
        self.night_light_config_reloaded();
        self.brightness_config_reloaded();
        self.eis_keymap_changed();
        // Custom modes and mirrors edited in the file; priorities and the
        // rest show.
        for (o, _) in self.outputs_known() {
            crate::custom_modes::sync(&o, self.config.output(&o.name()));
        }
        self.mirrors_update();
        self.kde_output_changed();
    }

    /// Hook: the frame just rendered on `output` is on screen now.
    pub fn protocols_frame_presented(
        &mut self,
        output: &Output,
        states: &RenderElementStates,
        at: Option<std::time::Duration>,
    ) {
        simple::present_now(self, output, states, at);
    }

    /// Hook for a backend that presents later (DRM: keep the result with the
    /// frame and call `.presented(..)` at its page flip): the presentation
    /// feedback of every surface shown in this frame of `output`.
    pub fn frame_feedback(
        &self,
        output: &Output,
        states: &RenderElementStates,
    ) -> Option<smithay::desktop::utils::OutputPresentationFeedback> {
        Some(simple::take_presentation_feedback(self, output, states))
    }
}
