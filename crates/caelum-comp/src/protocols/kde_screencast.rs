//! `zkde_screencast_unstable_v1`, KWin's screen-cast protocol: Spectacle
//! records screens, windows and regions through it. Each stream is an ordinary cast
//! (`cast.rs`) owned by its Wayland object: `created(node)` when PipeWire
//! has the node, `closed` when the cast ends, `failed` when it cannot
//! start. Privileged: hidden from security-context sandboxes.
//!
//! Regions are served at their output's own scale whatever scale the
//! client asks for (an area cast crops one output's mirror). Virtual
//! outputs are refused: Caelum has none.

use caelum_ipc::{CastSource, CursorMode};
use smithay::output::Output;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use self::proto::zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1};
use self::proto::zkde_screencast_unstable_v1::{self, ZkdeScreencastUnstableV1};
use super::cast::Owner;
use crate::state::State;

/// Generated from `protocols/zkde-screencast-unstable-v1.xml`
/// (plasma-wayland-protocols `cd65734`, LGPL-2.1-or-later).
#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    unused_imports,
    unused_variables,
    missing_docs,
    clippy::all,
    clippy::pedantic
)]
pub mod proto {
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/zkde-screencast-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/zkde-screencast-unstable-v1.xml");
}

/// The protocol's pointer modes.
const POINTER_EMBEDDED: u32 = 2;
const POINTER_METADATA: u32 = 4;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, ZkdeScreencastUnstableV1, _>(6, ());
}

impl GlobalDispatch<ZkdeScreencastUnstableV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZkdeScreencastUnstableV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<ZkdeScreencastUnstableV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &ZkdeScreencastUnstableV1,
        request: zkde_screencast_unstable_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use zkde_screencast_unstable_v1::Request;
        let (stream, source, pointer) = match request {
            Request::StreamOutput {
                stream,
                output,
                pointer,
            } => {
                let source = Output::from_resource(&output)
                    .map(|o| CastSource::Output { name: o.name() })
                    .ok_or_else(|| "the output is gone".to_string());
                (stream, source, pointer)
            }
            Request::StreamWindow {
                stream,
                window_uuid,
                pointer,
            } => {
                let source = crate::kwin::window_id(&window_uuid)
                    .map(|id| CastSource::Window { id })
                    .ok_or_else(|| format!("no window {window_uuid}"));
                (stream, source, pointer)
            }
            Request::StreamRegion {
                stream,
                x,
                y,
                width,
                height,
                pointer,
                ..
            } => {
                let rect = caelum_ipc::Rect {
                    x,
                    y,
                    w: width.min(i32::MAX as u32) as i32,
                    h: height.min(i32::MAX as u32) as i32,
                };
                (stream, Ok(CastSource::Area { rect }), pointer)
            }
            Request::StreamVirtualOutput { stream, .. }
            | Request::StreamVirtualOutputWithDescription { stream, .. } => {
                (stream, Err("Caelum has no virtual outputs".to_string()), 0)
            }
            _ => return,
        };
        let stream = data_init.init(stream, ());
        let cursor = match pointer {
            POINTER_EMBEDDED => CursorMode::Embedded,
            POINTER_METADATA => CursorMode::Metadata,
            _ => CursorMode::Hidden,
        };
        let started = source.and_then(|s| state.cast_start(Owner::Kde(stream.clone()), s, cursor));
        if let Err(e) = started {
            tracing::info!("kde screencast refused: {e}");
            stream.failed(e);
        }
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        stream: &ZkdeScreencastStreamUnstableV1,
        request: zkde_screencast_stream_unstable_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        match request {
            zkde_screencast_stream_unstable_v1::Request::Close => {
                state.cast_owner_gone(&Owner::Kde(stream.clone()));
            }
        }
    }

    fn destroyed(
        state: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        stream: &ZkdeScreencastStreamUnstableV1,
        _: &(),
    ) {
        state.cast_owner_gone(&Owner::Kde(stream.clone()));
    }
}

/// Tells a stream its PipeWire node (`created`, and `serial` from v6).
pub fn send_ready(stream: &ZkdeScreencastStreamUnstableV1, node_id: u32, serial: Option<u64>) {
    if stream.version() >= 6
        && let Some(s) = serial
    {
        stream.serial((s >> 32) as u32, s as u32);
    }
    stream.created(node_id);
}
