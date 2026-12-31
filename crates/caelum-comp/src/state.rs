//! The compositor's state: one concrete struct, the calloop loop's data.
//!
//! Protocol handlers live in the module of their protocol (`shell/`, `seat`,
//! `output`, `backend/`, `protocols/`, `wm/`) and are `impl … for State`.

use std::path::PathBuf;
use std::sync::Arc;

use caelum_config::Config;
use smithay::desktop::{LayerSurface, PopupGrab, PopupManager, Space, Window};
use smithay::input::pointer::PointerHandle;
use smithay::input::{Seat, SeatState};
use smithay::reexports::calloop::channel;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction, RegistrationToken,
};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Clock, Monotonic};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::selection::primary_selection::PrimarySelectionState;
use smithay::wayland::shell::wlr_layer::WlrLayerShellState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::socket::ListeningSocketSource;

use crate::backend::Backend;
use crate::cursor::Cursor;
use crate::ipc::IpcServer;
use crate::output::OutputState;

/// Per-client data every Wayland client carries.
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Set for clients that connected through a sandbox's security-context
    /// listener; privileged globals are hidden from them (`protocols`).
    pub security_context: Option<smithay::wayland::security_context::SecurityContext>,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, reason: DisconnectReason) {
        if let DisconnectReason::ProtocolError(e) = reason {
            tracing::warn!("disconnected a client: {e}");
        }
    }
}

pub struct State {
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, State>,
    pub loop_signal: LoopSignal,
    /// The Wayland socket's name (the clients' `WAYLAND_DISPLAY`).
    pub socket_name: String,
    /// The socket this compositor bound itself (not an inherited one):
    /// removed at shutdown. Dropping the event loop would not remove it,
    /// because Smithay's X11 WM source keeps a handle to the loop.
    listener: Option<RegistrationToken>,
    /// A copy of caelum-session's listening socket, which stops accepting
    /// when this compositor quits (`handoff::stop_accepting`).
    inherited: Option<std::os::unix::net::UnixListener>,
    /// caelum-session's readiness pipe (`handoff.rs`).
    pub ready: Option<std::fs::File>,
    pub clock: Clock<Monotonic>,
    pub config: Config,
    /// The file the config came from, when given on the command line.
    pub config_path: Option<PathBuf>,

    pub backend: Backend,
    /// Mapped toplevels, bottom of the stack first.
    pub space: Space<Window>,
    pub popups: PopupManager,
    /// Toplevels created but not yet mapped (no buffer committed yet).
    pub pending_windows: Vec<Window>,
    /// Per-output render state, in the order outputs were added.
    pub outputs: Vec<OutputState>,
    /// Outputs whose frame is under way (`watchdog.rs`).
    pub frames: crate::watchdog::Frames,
    /// Connected outputs that are turned off: no global, not in the space,
    /// still listed for the Display page (`output_toggle.rs`).
    pub outputs_off: Vec<smithay::output::Output>,

    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<State>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub layer_shell_state: WlrLayerShellState,

    pub seat: Seat<State>,
    pub pointer: PointerHandle<State>,
    pub cursor: Cursor,
    /// What the pointer was last given to focus, and whether the screen
    /// changed since (`State::pointer_refresh`).
    pub pointer_hit: crate::input::SurfaceHit,
    pub pointer_stale: bool,
    /// The grab of the open menu, the innermost one (`shell/xdg.rs`).
    pub popup_grab: Option<PopupGrab<State>>,
    /// Drag-and-drop icon following the pointer.
    pub dnd_icon: Option<WlSurface>,
    /// The window that has (or last had) keyboard focus; what the taskbar
    /// shows as active. A layer surface taking focus does not change it.
    pub active_window: Option<Window>,
    /// The layer surface that had the keyboard before a menu or popup took
    /// it (`State::set_keyboard_focus`).
    pub layer_before: Option<LayerSurface>,
    pub ipc: IpcServer,
    /// The pending keepalive for frame callbacks of hidden surfaces (K2).
    pub keepalive: Option<RegistrationToken>,

    /// Window management state.
    pub wm: crate::wm::Wm,
    /// Extra protocol globals.
    pub protocols: crate::protocols::Protocols,
    /// The idle-inhibition names' link (`power/`).
    pub power: crate::power::Power,
}

impl State {
    pub fn new(
        display: Display<State>,
        event_loop: &mut EventLoop<'static, State>,
        backend: Backend,
        config: Config,
        config_path: Option<PathBuf>,
        socket: Option<&str>,
        inherited: Option<(std::os::unix::net::UnixListener, String)>,
    ) -> Result<State, String> {
        let dh = display.handle();
        let loop_handle = event_loop.handle();

        let mut own_listener = None;
        let mut inherited_copy = None;
        let socket_name = match inherited {
            Some((listener, name)) => {
                inherited_copy = Some(
                    listener
                        .try_clone()
                        .map_err(|e| format!("inherited wayland socket: {e}"))?,
                );
                crate::handoff::insert_listener(&loop_handle, listener)?;
                name
            }
            None => {
                let listener = match socket {
                    Some(name) => ListeningSocketSource::with_name(name),
                    None => ListeningSocketSource::new_auto(),
                }
                .map_err(|e| format!("wayland socket: {e}"))?;
                let name = listener.socket_name().to_string_lossy().into_owned();
                let token = loop_handle
                    .insert_source(listener, |stream, _, state: &mut State| {
                        if let Err(e) = state
                            .display_handle
                            .insert_client(stream, Arc::new(ClientState::default()))
                        {
                            tracing::warn!("adding wayland client: {e}");
                        }
                    })
                    .map_err(|e| format!("wayland socket source: {e}"))?;
                own_listener = Some(token);
                name
            }
        };
        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    crate::stats::part("clients' requests");
                    // SAFETY: the display is owned by this source and never dropped while it runs.
                    unsafe {
                        display
                            .get_mut()
                            .dispatch_clients(state)
                            .map_err(std::io::Error::other)?;
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| format!("wayland display source: {e}"))?;

        let compositor_state = CompositorState::new::<State>(&dh);
        let shm_state = ShmState::new::<State>(&dh, Vec::new());
        let output_manager_state = OutputManagerState::new_with_xdg_output::<State>(&dh);
        let mut seat_state = SeatState::new();
        let data_device_state = DataDeviceState::new::<State>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<State>(&dh);
        let xdg_shell_state = XdgShellState::new::<State>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<State>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<State>(&dh);

        let mut seat = seat_state.new_wl_seat(&dh, backend.seat_name());
        let kb = &config.input.keyboard;
        let xkb = smithay::input::keyboard::XkbConfig {
            rules: "",
            model: &kb.model,
            layout: &kb.layout,
            variant: &kb.variant,
            options: (!kb.options.is_empty()).then(|| kb.options.clone()),
        };
        seat.add_keyboard(xkb, kb.repeat_delay_ms as i32, kb.repeat_rate_hz as i32)
            .map_err(|e| format!("keyboard ({}/{}): {e:?}", kb.layout, kb.variant))?;
        let pointer = seat.add_pointer();
        let cursor = Cursor::new(&config.theme.cursor_theme, config.theme.cursor_size);
        let protocols = crate::protocols::Protocols::new(&dh, &config, &primary_selection_state);

        let mut state = State {
            display_handle: dh,
            loop_handle,
            loop_signal: event_loop.get_signal(),
            socket_name,
            listener: own_listener,
            inherited: inherited_copy,
            ready: None,
            clock: Clock::new(),
            config,
            config_path,
            backend,
            space: Space::default(),
            popups: PopupManager::default(),
            pending_windows: Vec::new(),
            outputs: Vec::new(),
            frames: Default::default(),
            outputs_off: Vec::new(),
            compositor_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            primary_selection_state,
            xdg_shell_state,
            xdg_decoration_state,
            layer_shell_state,
            seat,
            pointer,
            cursor,
            pointer_hit: None,
            pointer_stale: false,
            popup_grab: None,
            dnd_icon: None,
            active_window: None,
            layer_before: None,
            ipc: IpcServer::default(),
            keepalive: None,
            wm: crate::wm::Wm::default(),
            protocols,
            power: Default::default(),
        };
        state
            .backend
            .init_globals(&state.display_handle, &mut state.shm_state);
        Ok(state)
    }

    /// Runs `ask`, which may read files, on a thread, then `then` on the
    /// event loop with its answer (`None` if the thread failed). A disk that
    /// is busy takes seconds to open a file, and the desktop would stand
    /// still for it.
    pub(crate) fn ask<T: Send + 'static>(
        &self,
        ask: impl FnOnce() -> T + Send + 'static,
        then: impl FnOnce(&mut State, Option<T>) + 'static,
    ) {
        let (tx, rx) = channel::channel();
        let mut then = Some(then);
        let source = self.loop_handle.insert_source(rx, move |event, _, state| {
            let answer = match event {
                channel::Event::Msg(answer) => Some(answer),
                channel::Event::Closed => None,
            };
            if let Some(then) = then.take() {
                then(state, answer);
            }
        });
        if let Err(e) = source {
            tracing::warn!("a thread's answer: {e}");
        }
        let spawned = std::thread::Builder::new()
            .name("files".into())
            .spawn(move || tx.send(ask()));
        if let Err(e) = spawned {
            tracing::warn!("a thread for files: {e}");
        }
    }

    /// Runs after every dispatch of the event loop: cleanup and coalesced
    /// notifications, so each burst of client requests costs one pass.
    pub fn after_dispatch(&mut self) {
        crate::stats::part("after the events");
        self.space.refresh();
        self.popups.cleanup();
        self.popup_grab_ended();
        for o in &self.outputs {
            smithay::desktop::layer_map_for_output(&o.output).cleanup();
        }
        self.pointer_refresh();
        self.protocols_after_dispatch();
        self.flush_ipc_changes();
        if let Err(e) = self.display_handle.flush_clients() {
            tracing::warn!("flushing clients: {e}");
        }
    }

    /// Environment for programs the compositor starts.
    pub fn child_env(&self) -> Vec<(String, String)> {
        let display = self
            .wm
            .xwayland
            .display
            .map(|n| ("DISPLAY".into(), format!(":{n}")));
        let mut env: Vec<(String, String)> = vec![
            ("WAYLAND_DISPLAY".into(), self.socket_name.clone()),
            (
                "XCURSOR_THEME".into(),
                self.config.theme.cursor_theme.clone(),
            ),
            (
                "XCURSOR_SIZE".into(),
                self.config.theme.cursor_size.to_string(),
            ),
        ];
        env.extend(display);
        env
    }

    /// A clean quit (the session ends with it). The Wayland socket stops
    /// taking clients before they lose this compositor: a Qt client
    /// reconnects at once (QT_WAYLAND_RECONNECT), and one that got into
    /// the socket's backlog only to see it close crashes (KWin's wrapper
    /// also closes the socket first).
    pub fn shutdown(&mut self) {
        self.ipc.close();
        if let Some(t) = self.listener.take() {
            // Drops the listening socket, which unlinks it and its lock.
            self.loop_handle.remove(t);
        }
        if let Some(l) = self.inherited.take() {
            crate::handoff::stop_accepting(&l);
        }
    }
}
