//! The `caelum-ipc` server: JSON lines on a Unix socket.
//!
//! Every request gets exactly one `Reply` (for `Subscribe`, after the
//! `Snapshot`). Subscribers then get an event per change (C8). Window
//! changes are coalesced: a window that changes several times while one
//! batch of client requests is dispatched produces one `WindowChanged`, sent
//! from `State::after_dispatch`.

use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use caelum_ipc::{
    Event, LineBuffer, PROTOCOL_VERSION, Request, ScreenshotRegion, WindowInfo, encode,
};
use smithay::desktop::Window;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, Mode, PostAction, RegistrationToken};

use crate::shell::window_id;
use crate::state::State;

/// A client that falls this far behind is dropped.
const MAX_BACKLOG: usize = 16 << 20;

struct IpcClient {
    id: u64,
    stream: UnixStream,
    lines: LineBuffer,
    out: Vec<u8>,
    subscribed: bool,
    /// The name it subscribed with (`caelum-shell`, ...).
    name: String,
}

#[derive(Default)]
pub struct IpcServer {
    path: PathBuf,
    clients: Vec<IpcClient>,
    next_id: u64,
    /// Windows changed since the last flush (coalesced `WindowChanged`).
    dirty_windows: Vec<u64>,
    outputs_dirty: bool,
    retry: Option<RegistrationToken>,
}

impl IpcServer {
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn has_subscribers(&self) -> bool {
        self.clients.iter().any(|c| c.subscribed)
    }

    fn broadcast(&mut self, event: &Event) {
        if !self.has_subscribers() {
            return;
        }
        let line = encode(event);
        for c in self.clients.iter_mut().filter(|c| c.subscribed) {
            c.out.extend_from_slice(&line);
        }
    }

    fn send_to(&mut self, id: u64, event: &Event) {
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == id) {
            c.out.extend_from_slice(&encode(event));
        }
    }

    /// Writes what each client can take; returns the ids of broken clients
    /// and whether any client still has bytes waiting.
    fn flush(&mut self) -> (Vec<u64>, bool) {
        let mut broken = Vec::new();
        let mut pending = false;
        for c in &mut self.clients {
            while !c.out.is_empty() {
                match c.stream.write(&c.out) {
                    Ok(0) => {
                        broken.push(c.id);
                        break;
                    }
                    Ok(n) => {
                        c.out.drain(..n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        broken.push(c.id);
                        break;
                    }
                }
            }
            if c.out.len() > MAX_BACKLOG {
                broken.push(c.id);
            } else if !c.out.is_empty() {
                pending = true;
            }
        }
        (broken, pending)
    }

    /// Removes the socket file (on exit).
    pub fn close(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl State {
    /// Binds the IPC socket next to the Wayland socket and starts accepting.
    pub fn start_ipc(&mut self) -> Result<(), String> {
        let path = caelum_config::paths::ipc_socket_for(&self.socket_name);
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(format!(
                    "{} is in use by another compositor",
                    path.display()
                ));
            }
            // A socket left by a compositor that did not exit cleanly.
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        self.ipc.path = path;
        self.loop_handle
            .insert_source(
                Generic::new(listener, Interest::READ, Mode::Level),
                |_, listener, state| {
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => state.ipc_accept(stream),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(e) => {
                                tracing::warn!("ipc accept: {e}");
                                break;
                            }
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| format!("ipc source: {e}"))?;
        Ok(())
    }

    fn ipc_accept(&mut self, stream: UnixStream) {
        let id = self.ipc.next_id;
        self.ipc.next_id += 1;
        let watched = match stream
            .set_nonblocking(true)
            .and_then(|()| stream.try_clone())
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("ipc client: {e}");
                return;
            }
        };
        // The client's source is the only thing that removes it (by
        // returning `Remove`): calloop cannot unregister a source from
        // inside its own callback.
        let res = self.loop_handle.insert_source(
            Generic::new(watched, Interest::READ, Mode::Level),
            move |_, _, state| {
                Ok(if state.ipc_readable(id) {
                    PostAction::Continue
                } else {
                    PostAction::Remove
                })
            },
        );
        match res {
            Ok(_) => self.ipc.clients.push(IpcClient {
                id,
                stream,
                lines: LineBuffer::default(),
                out: Vec::new(),
                subscribed: false,
                name: String::new(),
            }),
            Err(e) => tracing::warn!("ipc client source: {e}"),
        }
    }

    /// Reads and handles a client's requests; false when it has gone.
    fn ipc_readable(&mut self, id: u64) -> bool {
        crate::stats::part("a caelum-ipc request");
        let mut requests = Vec::new();
        let mut alive = true;
        {
            let Some(c) = self.ipc.clients.iter_mut().find(|c| c.id == id) else {
                return false;
            };
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match c.stream.read(&mut chunk) {
                    Ok(0) => {
                        alive = false;
                        break;
                    }
                    Ok(n) => c.lines.push(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        alive = false;
                        break;
                    }
                }
            }
            while let Some(msg) = c.lines.pop::<Request>() {
                requests.push(msg);
            }
            if c.lines.overflowed() {
                alive = false;
            }
        }
        for req in requests {
            let reply = match req {
                Ok(req) => self.handle_request(id, req),
                Err(e) => Err(format!("malformed request: {e}")),
            };
            let (ok, message) = match reply {
                Ok(m) => (true, m),
                Err(m) => (false, Some(m)),
            };
            self.ipc.send_to(id, &Event::Reply { ok, message });
        }
        // Write the replies first: a client that sends its requests and
        // then shuts down its write side (socat) still reads them.
        self.ipc_flush();
        if !alive {
            self.ipc.clients.retain(|c| c.id != id);
            self.protocols_ipc_client_gone(id);
            self.wm_global_keys_client_gone(id);
            return false;
        }
        self.ipc.clients.iter().any(|c| c.id == id)
    }

    pub(crate) fn handle_request(
        &mut self,
        client: u64,
        req: Request,
    ) -> Result<Option<String>, String> {
        match req {
            Request::Subscribe {
                client: name,
                version,
            } => {
                if version != PROTOCOL_VERSION {
                    tracing::info!(name, version, "ipc client speaks another protocol version");
                }
                let snapshot = self.ipc_snapshot();
                if let Some(c) = self.ipc.clients.iter_mut().find(|c| c.id == client) {
                    c.subscribed = true;
                    c.name = name;
                }
                self.ipc.send_to(client, &snapshot);
                let activities = self.wm_activities_event();
                self.ipc.send_to(client, &activities);
                for ev in self.background_events() {
                    self.ipc.send_to(client, &ev);
                }
                Ok(None)
            }
            Request::ActivateWindow { id } => {
                let w = self.window_by_id(id).ok_or("no such window")?;
                self.wm_switcher_close(false);
                self.wm_activate(&w);
                Ok(None)
            }
            Request::CloseWindow { id } => {
                let w = self.window_by_id(id).ok_or("no such window")?;
                self.wm_close(&w);
                Ok(None)
            }
            Request::RunAction { action } => self.run_action(action).map(|()| None),
            Request::Screenshot { region, path } => {
                let (output, crop) = match region {
                    ScreenshotRegion::Screen => (
                        self.output_at(self.pointer.current_location())
                            .ok_or("no output")?,
                        None,
                    ),
                    ScreenshotRegion::Window => {
                        let w = self.active_window.clone().ok_or("no active window")?;
                        let frame = self.window_frame(&w).ok_or("window not mapped")?;
                        let output = self
                            .space
                            .outputs_for_element(&w)
                            .into_iter()
                            .next()
                            .ok_or("window is on no output")?;
                        (output, Some(frame))
                    }
                    ScreenshotRegion::Select => {
                        return Err("interactive selection belongs to the shell".into());
                    }
                };
                self.screenshot(&output, crop, Path::new(&path))?;
                Ok(Some(path))
            }
            Request::ReloadConfig => self.reload_config().map(|()| None),
            Request::StartScreencast { source, cursor } => self
                .cast_start(crate::protocols::cast::Owner::Ipc(client), source, cursor)
                .map(|()| None),
            Request::PickArea => self
                .picker_start(
                    crate::protocols::picker::Asker::Ipc(client),
                    crate::protocols::picker::Kind2::Area,
                )
                .map(|()| None),
            Request::PickColor => self
                .picker_start(
                    crate::protocols::picker::Asker::Ipc(client),
                    crate::protocols::picker::Kind2::Color,
                )
                .map(|()| None),
            Request::StopScreencast { stream } => {
                self.cast_stop_request(client, stream).map(|()| None)
            }
            Request::ScreenshotSource { source, path } => {
                self.screenshot_source(source, Path::new(&path))?;
                Ok(Some(path))
            }
            Request::SetClipboard { text } => {
                self.set_clipboard_text(text);
                Ok(None)
            }
            Request::ConfigureOutput {
                name,
                enabled,
                mode,
                scale,
                position,
                vrr,
            } => self
                .configure_output_request(&name, enabled, mode, scale, position, vrr)
                .map(|()| None),
            Request::SetDwellClick { enabled } => {
                self.set_dwell_click(enabled);
                Ok(None)
            }
            Request::InhibitIdle { inhibit } => {
                self.ipc_inhibit_idle(client, inhibit);
                Ok(None)
            }
            Request::Quit => {
                self.loop_signal.stop();
                Ok(None)
            }
            Request::RemoteDesktop { devices } => {
                self.remote_grant(client, devices);
                Ok(None)
            }
            Request::RemoteInput { input } => self.remote_input(client, input).map(|()| None),
            Request::ScreensOff => {
                self.screens_off_when_released();
                Ok(None)
            }
            Request::ExpectEis => {
                let pid = self
                    .ipc_peer_pid(client)
                    .ok_or("cannot tell the client's process")?;
                self.remote_expect(client, pid).map(Some)
            }
            Request::SetGlobalShortcuts { grabs } => self.wm_set_global_shortcuts(client, grabs),
            Request::ActivationToken => Ok(Some(self.ipc_activation_token())),
            Request::Frames => Ok(Some(self.frames_text())),
            other => self.wm_handle_request(other),
        }
    }

    /// The process at the other end of IPC connection `client`.
    pub(crate) fn ipc_peer_pid(&self, client: u64) -> Option<i32> {
        let c = self.ipc.clients.iter().find(|c| c.id == client)?;
        crate::protocols::eis::peer_pid(std::os::fd::AsRawFd::as_raw_fd(&c.stream))
    }

    fn ipc_snapshot(&self) -> Event {
        Event::Snapshot {
            version: PROTOCOL_VERSION,
            windows: self.wm_window_infos(),
            desktops: self.wm_desktop_infos(),
            current_desktop: self.wm.desktop,
            active_window: self.active_window.as_ref().map(window_id),
            outputs: self.output_infos(),
            show_desktop: self.wm.show_desktop,
            locked: self.is_locked(),
        }
    }

    /// What the IPC reports about a window.
    pub fn window_info(&self, w: &Window) -> WindowInfo {
        self.wm_window_info(w)
    }

    pub fn ipc_window_added(&mut self, w: &Window) {
        self.toplevel_added(w);
        self.wm_restore_dirty();
        if self.ipc.has_subscribers() {
            let window = self.window_info(w);
            self.ipc.broadcast(&Event::WindowAdded { window });
        }
    }

    /// Notes a change; one `WindowChanged` goes out per dispatch batch.
    pub fn ipc_window_changed(&mut self, w: &Window) {
        let id = window_id(w);
        self.toplevel_changed(id);
        self.wm_x11_window_changed(w);
        self.wm_restore_dirty();
        if self.ipc.has_subscribers() && !self.ipc.dirty_windows.contains(&id) {
            self.ipc.dirty_windows.push(id);
        }
    }

    pub fn ipc_window_removed(&mut self, id: u64) {
        self.toplevel_removed(id);
        self.wm_restore_dirty();
        self.ipc.dirty_windows.retain(|&d| d != id);
        self.ipc.broadcast(&Event::WindowRemoved { id });
    }

    pub fn ipc_active_window_changed(&mut self) {
        self.toplevel_active_changed();
        self.wm_x11_active_changed();
        let id = self.active_window.as_ref().map(window_id);
        self.ipc.broadcast(&Event::ActiveWindow { id });
    }

    pub fn ipc_outputs_changed(&mut self) {
        self.toplevels_outputs_changed();
        self.output_management_changed();
        self.ipc.outputs_dirty = true;
        self.wm_outputs_changed();
        self.eis_outputs_changed();
        self.wm_x11_desktops_changed();
    }

    /// Sends the coalesced changes and writes out what is buffered.
    pub fn flush_ipc_changes(&mut self) {
        if self.ipc.has_subscribers() {
            for id in std::mem::take(&mut self.ipc.dirty_windows) {
                if let Some(w) = self.window_by_id(id) {
                    let window = self.window_info(&w);
                    self.ipc.broadcast(&Event::WindowChanged { window });
                }
            }
            if std::mem::take(&mut self.ipc.outputs_dirty) {
                let outputs = self.output_infos();
                self.ipc.broadcast(&Event::OutputsChanged { outputs });
            }
        } else {
            self.ipc.dirty_windows.clear();
            self.ipc.outputs_dirty = false;
        }
        self.ipc_flush();
    }

    /// Whether any IPC client subscribes to events.
    pub fn ipc_has_subscribers(&self) -> bool {
        self.ipc.has_subscribers()
    }

    /// Whether a subscriber named `name` is connected.
    pub fn ipc_has_subscriber(&self, name: &str) -> bool {
        self.ipc
            .clients
            .iter()
            .any(|c| c.subscribed && c.name == name)
    }

    /// Sends an event to every subscriber (shell-bound actions, etc.).
    pub fn ipc_broadcast(&mut self, event: &Event) {
        self.ipc.broadcast(event);
    }

    /// Sends an event to one IPC connection (answers that come later).
    pub fn ipc_send_to(&mut self, client: u64, event: &Event) {
        self.ipc.send_to(client, event);
    }

    pub(crate) fn ipc_flush(&mut self) {
        let (broken, pending) = self.ipc.flush();
        for id in broken {
            // Its read source then sees EOF and removes it.
            if let Some(c) = self.ipc.clients.iter_mut().find(|c| c.id == id) {
                let _ = c.stream.shutdown(std::net::Shutdown::Both);
                c.out.clear();
                c.subscribed = false;
            }
        }
        // A client whose socket is full gets the rest a little later.
        if pending && self.ipc.retry.is_none() {
            let token = self.loop_handle.insert_source(
                Timer::from_duration(Duration::from_millis(5)),
                |_, _, state| {
                    state.ipc.retry = None;
                    state.ipc_flush();
                    TimeoutAction::Drop
                },
            );
            self.ipc.retry = token.ok();
        }
    }
}
