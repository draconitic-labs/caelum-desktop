//! `wp_color_representation_manager_v1` v1, as KWin 6.8.4 offers it:
//! alpha mode premultiplied-electrical only; the coefficient and range
//! pairs identity/full and BT.601, BT.709, BT.2020 each limited and full;
//! chroma location checked and otherwise ignored. A commit whose buffer
//! is YCbCr with identity coefficients set, or RGB with others, is the
//! `pixel_format` error.
//!
//! What KWin does in its shader, Caelum leaves to the driver: a YCbCr
//! dmabuf is imported as an external EGL image, and the committed
//! coefficients and range go into that import as
//! `EGL_YUV_COLOR_SPACE_HINT_EXT` and `EGL_SAMPLE_RANGE_HINT_EXT`
//! (EGL_EXT_image_dma_buf_import; `vendor/smithay-yuv-hints.patch`), so
//! the driver's conversion uses the matrix and range the client named
//! instead of its default (BT.601 limited). A buffer is imported when it
//! is created (to check it), before any hint: when a commit changes a
//! buffer's hints, the renderer's cached import of it is dropped, and the
//! next draw imports it again with them.

use std::sync::Mutex;

use smithay::backend::allocator::Buffer as _;
use smithay::reexports::wayland_protocols::wp::color_representation::v1::server::{
    wp_color_representation_manager_v1::{self, WpColorRepresentationManagerV1},
    wp_color_representation_surface_v1::{
        self, AlphaMode, Coefficients, Range, WpColorRepresentationSurfaceV1,
    },
};
use smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
};
use smithay::wayland::compositor::{
    BufferAssignment, Cacheable, SurfaceAttributes, add_post_commit_hook, with_states,
};

use crate::state::State;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, WpColorRepresentationManagerV1, _>(1, ());
}

/// The pairs offered, KWin's list.
const SUPPORTED: [(Coefficients, Range); 7] = [
    (Coefficients::Identity, Range::Full),
    (Coefficients::Bt601, Range::Limited),
    (Coefficients::Bt601, Range::Full),
    (Coefficients::Bt709, Range::Limited),
    (Coefficients::Bt709, Range::Full),
    (Coefficients::Bt2020, Range::Limited),
    (Coefficients::Bt2020, Range::Full),
];

/// The surface's coefficients and range, double-buffered; `None` when
/// unset.
#[derive(Debug, Default, Clone, Copy)]
struct Repr(Option<(Coefficients, Range)>);

impl Cacheable for Repr {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        *into = self;
    }
}

/// The surface's live representation object.
#[derive(Debug, Default)]
struct Object(Mutex<Option<WpColorRepresentationSurfaceV1>>);

fn object(surface: &WlSurface) -> Option<WpColorRepresentationSurfaceV1> {
    with_states(surface, |states| {
        states.data_map.get::<Object>()?.0.lock().unwrap().clone()
    })
}

fn set_pending(surface: &WlSurface, repr: Option<(Coefficients, Range)>) {
    with_states(surface, |states| {
        states.cached_state.get::<Repr>().pending().0 = repr;
    });
}

/// DRM fourcc codes of the YCbCr formats (`drm_fourcc.h`).
const YUV: [&[u8; 4]; 49] = [
    b"NV12", b"NV21", b"NV16", b"NV61", b"NV24", b"NV42", b"NV15", b"NV20", b"NV30", b"P010",
    b"P012", b"P016", b"P210", b"P030", b"YUYV", b"YVYU", b"UYVY", b"VYUY", b"AYUV", b"XYUV",
    b"VU24", b"VU30", b"Y210", b"Y212", b"Y216", b"Y410", b"Y412", b"Y416", b"XV30", b"XV36",
    b"XV48", b"Y0L0", b"X0L0", b"Y0L2", b"X0L2", b"YUV9", b"YVU9", b"YU11", b"YV11", b"YU12",
    b"YV12", b"YU16", b"YV16", b"YU24", b"YV24", b"Q410", b"Q401", b"YU08", b"YU10",
];

fn is_yuv(code: u32) -> bool {
    YUV.iter().any(|c| u32::from_le_bytes(**c) == code)
}

/// The buffer's fourcc, if Caelum knows the buffer.
fn fourcc(buffer: &WlBuffer) -> Option<u32> {
    if let Ok(d) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
        return Some(d.format().code as u32);
    }
    smithay::wayland::shm::with_buffer_contents(buffer, |_, _, data| {
        smithay::wayland::shm::shm_format_to_fourcc(data.format).map(|f| f as u32)
    })
    .ok()
    .flatten()
}

/// The EGL import hints for a pair.
fn hints((c, r): (Coefficients, Range)) -> Option<(i32, i32)> {
    let space = match c {
        Coefficients::Bt601 => 0x327F,
        Coefficients::Bt709 => 0x3280,
        Coefficients::Bt2020 => 0x3281,
        _ => return None,
    };
    let range = match r {
        Range::Full => 0x3282,
        _ => 0x3283,
    };
    Some((space, range))
}

/// On commit: the `pixel_format` check, then the hints for the new
/// buffer's import.
fn committed(state: &mut State, surface: &WlSurface) {
    let (repr, buffer) = with_states(surface, |states| {
        let repr = states.cached_state.get::<Repr>().current().0;
        let buffer = match &states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .buffer
        {
            Some(BufferAssignment::NewBuffer(b)) => Some(b.clone()),
            _ => None,
        };
        (repr, buffer)
    });
    let Some(buffer) = buffer else {
        return;
    };
    if let Some(repr) = repr
        && let Some(code) = fourcc(&buffer)
    {
        let yuv = is_yuv(code);
        if yuv != (repr.0 != Coefficients::Identity) {
            if let Some(o) = object(surface) {
                o.post_error(
                    wp_color_representation_surface_v1::Error::PixelFormat,
                    if yuv {
                        "the buffer is YCbCr but the coefficients are identity"
                    } else {
                        "the buffer is RGB but the coefficients are not identity"
                    },
                );
            }
            return;
        }
    }
    // Unset (the object destroyed) takes the hints off again.
    if let Ok(d) = smithay::wayland::dmabuf::get_dmabuf(&buffer)
        && d.set_yuv_hints(repr.and_then(hints))
    {
        state.backend.renderer().forget_dmabuf(d);
    }
}

fn committed_hook(state: &mut State, _: &DisplayHandle, surface: &WlSurface) {
    committed(state, surface);
}

impl GlobalDispatch<WpColorRepresentationManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WpColorRepresentationManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let m = data_init.init(resource, ());
        m.supported_alpha_mode(AlphaMode::PremultipliedElectrical);
        for (c, r) in SUPPORTED {
            m.supported_coefficients_and_ranges(c, r);
        }
        m.done();
    }
}

impl Dispatch<WpColorRepresentationManagerV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        resource: &WpColorRepresentationManagerV1,
        request: wp_color_representation_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let wp_color_representation_manager_v1::Request::GetSurface { id, surface } = request
        else {
            return;
        };
        let first = with_states(&surface, |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(Object::default)
        });
        if object(&surface).is_some() {
            resource.post_error(
                wp_color_representation_manager_v1::Error::SurfaceExists,
                "the surface already has a color representation object",
            );
            return;
        }
        let o = data_init.init(id, surface.downgrade());
        with_states(&surface, |states| {
            *states.data_map.get::<Object>().unwrap().0.lock().unwrap() = Some(o);
        });
        if first {
            add_post_commit_hook::<State, _>(&surface, committed_hook);
        }
    }
}

impl Dispatch<WpColorRepresentationSurfaceV1, Weak<WlSurface>> for State {
    fn request(
        _: &mut State,
        _: &Client,
        resource: &WpColorRepresentationSurfaceV1,
        request: wp_color_representation_surface_v1::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use wp_color_representation_surface_v1::{Error, Request};
        let Ok(surface) = surface.upgrade() else {
            if !matches!(request, Request::Destroy) {
                resource.post_error(Error::Inert, "the surface was destroyed");
            }
            return;
        };
        match request {
            Request::SetAlphaMode { alpha_mode } => {
                if alpha_mode != WEnum::Value(AlphaMode::PremultipliedElectrical) {
                    resource.post_error(Error::AlphaMode, "unsupported alpha mode");
                }
            }
            Request::SetCoefficientsAndRange {
                coefficients,
                range,
            } => {
                let pair = match (coefficients, range) {
                    (WEnum::Value(c), WEnum::Value(r)) => {
                        SUPPORTED.into_iter().find(|p| *p == (c, r))
                    }
                    _ => None,
                };
                match pair {
                    Some(p) => set_pending(&surface, Some(p)),
                    None => resource
                        .post_error(Error::Coefficients, "unsupported coefficients and range"),
                }
            }
            Request::SetChromaLocation { chroma_location } => {
                if !matches!(chroma_location, WEnum::Value(_)) {
                    resource.post_error(Error::ChromaLocation, "invalid chroma location");
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        resource: &WpColorRepresentationSurfaceV1,
        surface: &Weak<WlSurface>,
    ) {
        // Unsetting is double-buffered: the next commit drops it.
        if let Ok(surface) = surface.upgrade() {
            set_pending(&surface, None);
            with_states(&surface, |states| {
                let mut o = states.data_map.get::<Object>().unwrap().0.lock().unwrap();
                if o.as_ref() == Some(resource) {
                    *o = None;
                }
            });
        }
    }
}
