//! DRM/KMS backend for the real session: a libseat session, the renderer
//! on one GPU (the card `gpu::pick` chooses, the *primary*), outputs on
//! every card with a monitor, atomic
//! modesetting through Smithay's `DrmCompositor` (direct scan-out and the
//! cursor plane on the primary, C3), frames started at `vblank − r̂` (C4),
//! libinput, VT switching, session pause/resume, and card and connector
//! hotplug.
//!
//! This is the only code that opens a card's primary node, and only
//! through libseat. Anything that fails while starting returns an error,
//! so the compositor exits non-zero at once and the session manager goes
//! back to the login screen.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use caelum_config::{AccelProfile, Config, Vrr};
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::{Allocator as _, Buffer as _, Fourcc, Modifier};
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::drm::compositor::{FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements};
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmDeviceNotifier, DrmError, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, DrmSurface, NodeType, VrrSupport};
use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::input::InputEvent;
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{Id, RenderElement, RenderElementStates};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{Bind, Color32F, ImportDma, Renderer as _};
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{UdevBackend, UdevEvent};
use smithay::backend::SwapBuffersError;
use smithay::desktop::layer_map_for_output;
use smithay::desktop::utils::{OutputPresentationFeedback, surface_primary_scanout_output};
use smithay::input::keyboard::LedState;
use smithay::output::{Mode as WlMode, Output};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::drm::Device as _;
use smithay::reexports::drm::control::{
    Device as ControlDevice, ModeTypeFlags, RawResourceHandle, connector, crtc, plane, property,
};
use smithay::reexports::input::{self as libinput, DeviceCapability, Libinput};
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::backend::renderer::element::utils::select_dmabuf_feedback;
use smithay::utils::{Buffer as BufferCoords, DeviceFd, Size};
use smithay::wayland::dmabuf::{DmabufFeedback, DmabufFeedbackBuilder};
use smithay::wayland::drm_lease::DrmLeaseState;
use smithay::wayland::drm_syncobj::{DrmSyncobjHandler, DrmSyncobjState, supports_syncobj_eventfd};
use smithay::wayland::presentation::Refresh;

use crate::BackendKind;
use crate::backend::gamma::{KmsGamma, Sent, Table};
use crate::backend::kms::{self, ModeKey};
use crate::backend::multigpu::{self, DamageRing, Gpu};
use crate::backend::vkcopy::{self, FrameElement, VkCopy};
use crate::backend::{Imp, edid, gpu, modeset};
use crate::output::FrameEnd;
use crate::protocols::capture::{Mirror, fill_from_buffer, fill_from_frame};
use crate::render::{CaelumElement, clear_color, output_elements_counted, post_render};
use crate::state::State;

mod drm_lease;

type Allocator = GbmAllocator<DrmDeviceFd>;
type Exporter = GbmFramebufferExporter<DrmDeviceFd>;
/// What a queued frame carries to its page flip.
type FrameData = Option<OutputPresentationFeedback>;
type Manager = DrmOutputManager<Allocator, Exporter, FrameData, DrmDeviceFd>;

/// Scan-out formats in order of preference (8 bit; the swapchain and the
/// planes agree on these on NVIDIA and Intel).
const COLOR_FORMATS: [Fourcc; 3] = [Fourcc::Argb8888, Fourcc::Xrgb8888, Fourcc::Abgr8888];
/// 10 bits per channel, for outputs whose colours are converted (KWin's
/// `PreferAccuracy`).
const DEEP_FORMATS: [Fourcc; 4] = [
    Fourcc::Argb2101010,
    Fourcc::Xrgb2101010,
    Fourcc::Abgr2101010,
    Fourcc::Xbgr2101010,
];

pub struct Udev {
    session: LibSeatSession,
    pub renderer: GlesRenderer,
    pub render_node: DrmNode,
    /// The cards driven; the first is the primary, whose GPU renders.
    cards: Vec<Kms>,
    /// The primary's GBM device, for the offscreen buffers of outputs on
    /// copy paths.
    primary_gbm: GbmDevice<DrmDeviceFd>,
    surfaces: Vec<Surface>,
    libinput: Libinput,
    /// Every input device, for config reloads; keyboards also get LEDs.
    devices: Vec<libinput::Device>,
    pub syncobj: Option<DrmSyncobjState>,
    /// Lease states of cards that went, one per node, for client objects
    /// still bound to them (`drm_lease.rs`).
    retired_leases: Vec<DrmLeaseState>,
    /// Copy engines lost so far, per card name: the backoff of the
    /// automatic retries ([`retry_delay`]).
    copy_losses: Vec<(String, u32)>,
}

/// A card whose connectors Caelum drives.
struct Kms {
    /// Its primary node (`/dev/dri/card3`).
    node: DrmNode,
    /// `card3`
    name: String,
    fd: DrmDeviceFd,
    manager: Manager,
    /// The NVIDIA rules (no overlay planes) apply to this card's planes.
    nvidia: bool,
    /// Non-desktop connectors offered for lease (`udev/drm_lease.rs`).
    leases: drm_lease::Leases,
    /// Its DRM event source, removed with the card.
    events: Option<RegistrationToken>,
    /// How frames reach its outputs (`backend/multigpu.rs`).
    path: multigpu::Path,
    /// The copy engine of the push and pull paths.
    copy: Option<VkCopy>,
}

/// One lit connector.
struct Surface {
    /// The card whose connector this is.
    card: DrmNode,
    output: Output,
    connector: connector::Handle,
    crtc: crtc::Handle,
    drm: DrmOutput<Allocator, Exporter, FrameData, DrmDeviceFd>,
    feedback: Option<SurfaceFeedback>,
    vrr_support: VrrSupport,
    vrr: Vrr,
    /// The CRTC's gamma LUT, when it has one (`backend/gamma.rs`).
    gamma: Option<KmsGamma>,
    /// The modeset properties last asked for (`modeset_state`).
    modeset_tried: Vec<(RawResourceHandle, property::Handle, u64)>,
    /// On a copy path: the primary's render of this output.
    offscreen: Option<Offscreen>,
    /// The GPU's work for the last frame, when it was drawn here.
    drawn: SyncPoint,
    /// The fence of the frame in flight, which tells when that was.
    fence: Option<std::os::fd::OwnedFd>,
    /// Frames since the last page flip that the driver refused or that
    /// could not be drawn for now.
    failed: u32,
    /// Frames since the last page flip that the watchdog gave up.
    lost: u32,
}

/// So many failed frames in a row are no passing trouble: the mode is set
/// again, and after as many more the output waits for the watchdog.
const MAX_FAILED: u32 = 30;

impl Surface {
    /// The next frame paints everything: every swapchain buffer, and on a
    /// copy path the primary's offscreen render too (a colour change damages
    /// no element; a resume may have lost video memory).
    fn repaint_all(&mut self) {
        self.drm.reset_buffers();
        if let Some(o) = &mut self.offscreen {
            o.age = 0;
        }
    }

    /// The next frame is a modeset: a blocking commit, in which NVIDIA's
    /// driver gives up flips it still waits for (it refuses other commits
    /// until then).
    fn set_mode_again(&mut self) {
        self.repaint_all();
        self.drm.with_compositor(|c| {
            if let Err(e) = c.reset_state() {
                tracing::warn!(output = self.output.name(), "reading the CRTC's state: {e}");
            }
            c.surface().force_modeset();
        });
    }
}

/// The primary's render of an output on a copy path, which the copy engine
/// moves to the output's card.
struct Offscreen {
    buffer: Dmabuf,
    /// Damage on the primary; age 1 after the first frame, so its damage is
    /// the frame's change.
    tracker: OutputDamageTracker,
    age: usize,
    ring: DamageRing,
    id: Id,
    /// The fence of the last render into `buffer`, which copies wait for.
    rendered: SyncPoint,
}

/// Per-surface dmabuf feedback: the render-node tranche, and one that
/// prefers the primary plane's formats for windows that could be scanned
/// out directly.
#[derive(Clone)]
struct SurfaceFeedback {
    render: DmabufFeedback,
    scanout: DmabufFeedback,
}

impl Udev {
    pub fn new(config: &Config, handle: &LoopHandle<'static, State>) -> Result<Udev, String> {
        let (mut session, notifier) =
            LibSeatSession::new().map_err(|e| format!("libseat session: {e}"))?;
        let card =
            gpu::pick(config).ok_or("no DRM card with a configured or connected connector")?;
        tracing::info!(
            card = card.name,
            seat = session.seat(),
            active = session.is_active(),
            "udev backend"
        );
        let opened = open_card(&mut session, &card.primary_node())?;
        // SAFETY: the GBM device outlives the display (both live in `Udev`, the display inside the renderer).
        let display = unsafe { EGLDisplay::new(opened.gbm.clone()) }
            .map_err(|e| format!("EGL on {}: {e}", card.name))?;
        let render_node = EGLDevice::device_for_display(&display)
            .ok()
            .and_then(|d| d.try_get_render_node().ok().flatten())
            .or_else(|| {
                opened
                    .node
                    .node_with_type(NodeType::Render)
                    .and_then(Result::ok)
            })
            // A plain framebuffer (simpledrm, Hyper-V, QEMU's std VGA): Mesa
            // draws in software and only shows through this node.
            .unwrap_or(opened.node);
        let context = EGLContext::new_with_priority(&display, ContextPriority::High)
            .map_err(|e| format!("EGL context: {e}"))?;
        if let Some(path) = render_node.dev_path() {
            super::shaders::prepare(BackendKind::Udev, &path);
        }
        // SAFETY: the context is fresh, unshared and not current on any other thread.
        let renderer =
            unsafe { super::gles_renderer(context) }.map_err(|e| format!("GLES renderer: {e}"))?;
        let render_formats = renderer.egl_context().dmabuf_render_formats().clone();
        let primary_gbm = opened.gbm.clone();
        let primary = Kms::new(
            opened,
            Placement {
                name: card.name.clone(),
                path: multigpu::Path::Native,
                render_formats,
                import_node: Some(render_node),
                flags: GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                copy: None,
            },
            handle,
        )?;
        let mut cards = vec![primary];
        let secondaries = startup_secondaries(gpu::cards(), &card.name, |other| {
            open_secondary(
                &mut session,
                &cards[0],
                render_node,
                &renderer,
                other,
                handle,
            )
        });
        cards.extend(secondaries);

        let mut libinput = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(
            session.clone().into(),
        );
        log_libinput(&libinput);
        libinput
            .udev_assign_seat(&session.seat())
            .map_err(|()| format!("libinput: cannot assign {}", session.seat()))?;
        handle
            .insert_source(
                LibinputInputBackend::new(libinput.clone()),
                |mut event, _, state| {
                    match &mut event {
                        InputEvent::DeviceAdded { device } => device_added(state, device),
                        InputEvent::DeviceRemoved { device } => {
                            if let Imp::Udev(u) = &mut state.backend.imp {
                                u.devices.retain(|d| d != device);
                            }
                            state.input_devices_changed();
                        }
                        _ => {}
                    }
                    state.process_input_event(event);
                },
            )
            .map_err(|e| format!("libinput source: {e}"))?;

        handle
            .insert_source(notifier, |event, _, state| match event {
                SessionEvent::PauseSession => pause(state),
                SessionEvent::ActivateSession => activate(state),
            })
            .map_err(|e| format!("session source: {e}"))?;

        let udev = UdevBackend::new(session.seat()).map_err(|e| format!("udev: {e}"))?;
        handle
            .insert_source(udev, move |event, _, state| card_event(state, event))
            .map_err(|e| format!("udev source: {e}"))?;

        Ok(Udev {
            session,
            renderer,
            render_node,
            cards,
            primary_gbm,
            surfaces: Vec::new(),
            libinput,
            devices: Vec::new(),
            syncobj: None,
            retired_leases: Vec::new(),
            copy_losses: Vec::new(),
        })
    }

    /// The card at `node`, if it is driven.
    fn card(&self, node: DrmNode) -> Option<&Kms> {
        self.cards.iter().find(|c| c.node == node)
    }

    fn card_mut(&mut self, node: DrmNode) -> Option<&mut Kms> {
        self.cards.iter_mut().find(|c| c.node == node)
    }

    pub fn seat_name(&self) -> String {
        self.session.seat()
    }

    /// Ctrl+Alt+F`n`.
    pub fn change_vt(&mut self, vt: i32) {
        if let Err(e) = self.session.change_vt(vt) {
            tracing::warn!(vt, "switching VT: {e}");
        }
    }

    /// The next frame of `output` repaints everything.
    pub fn reset_damage(&mut self, output: &Output) {
        if let Some(s) = self.surfaces.iter_mut().find(|s| &s.output == output) {
            s.repaint_all();
        }
    }

    /// Swapchain depth: the first of [`DEEP_FORMATS`] (`deep`) or of
    /// [`COLOR_FORMATS`] that the renderer and the primary plane take; the
    /// format stays as it is if none does.
    pub fn set_deep(&mut self, output: &Output, deep: bool) {
        let Some(s) = self.surfaces.iter().find(|s| &s.output == output) else {
            return;
        };
        let want: &[Fourcc] = if deep { &DEEP_FORMATS } else { &COLOR_FORMATS };
        let current = s.drm.format();
        if want.contains(&current) {
            return;
        }
        let Some(card) = self.cards.iter().find(|c| c.node == s.card) else {
            return;
        };
        let render = card.render_formats(&self.renderer);
        for &code in want {
            let modifiers: Vec<_> = render
                .iter()
                .filter(|f| f.code == code)
                .map(|f| f.modifier)
                .collect();
            if modifiers.is_empty() {
                continue;
            }
            let allocator = card.manager.allocator().clone();
            match s
                .drm
                .with_compositor(|c| c.set_format(allocator, code, modifiers))
            {
                Ok(()) => {
                    tracing::info!(output = output.name(), ?code, "color: swapchain format");
                    return;
                }
                Err(e) => tracing::debug!(output = output.name(), ?code, "color: format: {e}"),
            }
        }
        tracing::info!(
            output = output.name(),
            ?current,
            deep,
            "color: swapchain format kept"
        );
    }

    /// Turns `output` off: its surface goes, and Smithay clears the CRTC.
    pub fn output_off(&mut self, output: &Output) {
        self.surfaces.retain(|s| &s.output != output);
    }

    /// Whether the session is in front, not another VT.
    pub fn is_active(&self) -> bool {
        self.session.is_active()
    }

    /// DPMS: blanks the connector (the CRTC goes inactive) or prepares a
    /// full frame to light it again.
    pub fn set_power(&mut self, output: &Output, on: bool) {
        let Some(s) = self.surfaces.iter().find(|s| &s.output == output) else {
            return;
        };
        if on {
            s.drm.reset_buffers();
        } else if let Err(e) = s.drm.with_compositor(|c| c.clear()) {
            tracing::warn!(output = output.name(), "DPMS off: {e}");
        }
    }

    /// Switches `output` to `mode`, one its connector offers or a custom
    /// one (a modeset; for output management).
    pub fn set_mode(&mut self, output: &Output, mode: WlMode) -> Result<(), String> {
        let Udev {
            surfaces,
            cards,
            renderer,
            ..
        } = self;
        let s = surfaces
            .iter_mut()
            .find(|s| &s.output == output)
            .ok_or("output not lit")?;
        let card = cards
            .iter_mut()
            .find(|c| c.node == s.card)
            .ok_or("output's card gone")?;
        let info = card
            .manager
            .device()
            .get_connector(s.connector, false)
            .map_err(|e| format!("connector: {e}"))?;
        // One the monitor offers, else a custom mode made of its timings.
        let drm_mode = info
            .modes()
            .iter()
            .copied()
            .find(|m| WlMode::from(*m) == mode)
            .or_else(|| {
                crate::custom_modes::added(output)
                    .into_iter()
                    .find(|(m, _)| *m == mode)
                    .map(|(_, t)| crate::custom_modes::drm_mode(&t))
            })
            .ok_or("the monitor does not offer that mode")?;
        match card.copy.as_mut() {
            Some(copy) => s
                .drm
                .use_mode::<_, FrameElement<'static>>(
                    drm_mode,
                    copy,
                    &DrmOutputRenderElements::default(),
                )
                .map_err(|e| format!("mode switch: {e}")),
            None => s
                .drm
                .use_mode::<_, CaelumElement<GlesRenderer>>(
                    drm_mode,
                    renderer,
                    &DrmOutputRenderElements::default(),
                )
                .map_err(|e| format!("mode switch: {e}")),
        }
    }

    /// Whether the driver of `output`'s card flips without waiting for
    /// vblank (`DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP`).
    pub fn can_tear(&self, output: &Output) -> bool {
        self.surfaces
            .iter()
            .find(|s| &s.output == output)
            .filter(|s| self.card(s.card).is_some_and(Kms::native))
            .is_some_and(|s| s.drm.with_compositor(|c| c.supports_async_page_flips()))
    }

    /// Applies a VRR policy to `output` now (`auto` then follows
    /// fullscreen windows frame by frame). Returns whether VRR is on.
    pub fn set_vrr(&mut self, output: &Output, vrr: Vrr) -> Result<bool, String> {
        let s = self
            .surfaces
            .iter_mut()
            .find(|s| &s.output == output)
            .ok_or("output not lit")?;
        if vrr == Vrr::On && s.vrr_support == VrrSupport::NotSupported {
            return Err("the monitor has no variable refresh".into());
        }
        s.vrr = vrr;
        if vrr != Vrr::Auto && s.vrr_support != VrrSupport::NotSupported {
            s.drm
                .with_compositor(|c| c.use_vrr(vrr == Vrr::On))
                .map_err(|e| format!("VRR: {e}"))?;
        }
        Ok(s.drm.with_compositor(|c| c.vrr_enabled()))
    }

    pub fn gamma_size(&self, output: &Output) -> u32 {
        self.surfaces
            .iter()
            .find(|s| &s.output == output)
            .and_then(|s| s.gamma.as_ref())
            .map_or(0, |g| g.kms.size)
    }

    /// Records `output`'s gamma table; `render` commits it at the next
    /// frame start. Returns whether it changed.
    pub fn set_gamma(&mut self, output: &Output, table: Option<Table>) -> bool {
        self.surfaces
            .iter_mut()
            .find(|s| &s.output == output)
            .and_then(|s| s.gamma.as_mut())
            .is_some_and(|g| g.state.set(table))
    }

    pub fn update_leds(&mut self, leds: LedState) {
        for d in self
            .devices
            .iter_mut()
            .filter(|d| d.has_capability(DeviceCapability::Keyboard))
        {
            d.led_update(leds.into());
        }
    }

    /// Applies a reloaded config to input devices and VRR policies.
    pub fn input_devices(&self) -> Vec<crate::kwin::devices::InputDevice> {
        self.devices.iter().map(super::input_devices::record).collect()
    }

    pub fn config_reloaded(&mut self, config: &Config) {
        for d in &mut self.devices {
            configure_device(d, config);
        }
        for s in &mut self.surfaces {
            s.vrr = config
                .output(&s.output.name())
                .map(|c| c.vrr)
                .unwrap_or_default();
        }
    }
}

/// A card's primary node, opened through libseat.
struct Opened {
    fd: DrmDeviceFd,
    node: DrmNode,
    drm: DrmDevice,
    events: DrmDeviceNotifier,
    gbm: GbmDevice<DrmDeviceFd>,
}

fn open_card(session: &mut LibSeatSession, path: &Path) -> Result<Opened, String> {
    let owned = session
        .open(
            path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )
        .map_err(|e| format!("opening {} through libseat: {e}", path.display()))?;
    let device = DeviceFd::from(owned);
    wrap_card(device.clone(), path).inspect_err(|_| release(session, device))
}

/// Gives a card the open failed on back to libseat, so logind does not
/// keep it taken and a later try can open it again. Every other handle to
/// `device` must be gone; if one is not, the fd just closes with it.
fn release(session: &mut LibSeatSession, device: DeviceFd) {
    if let Ok(fd) = TryInto::<std::os::fd::OwnedFd>::try_into(device) {
        let _ = session.close(fd);
    }
}

fn wrap_card(device: DeviceFd, path: &Path) -> Result<Opened, String> {
    let fd = DrmDeviceFd::new(device);
    let node = DrmNode::from_file(&fd).map_err(|e| format!("{}: {e}", path.display()))?;
    let (drm, events) = DrmDevice::new(fd.clone(), true)
        .map_err(|e| format!("DRM device {}: {e}", path.display()))?;
    let gbm = GbmDevice::new(fd.clone()).map_err(|e| format!("GBM on {}: {e}", path.display()))?;
    Ok(Opened {
        fd,
        node,
        drm,
        events,
        gbm,
    })
}

/// How a card is driven: what [`Kms::new`] needs besides the opened node.
struct Placement {
    name: String,
    path: multigpu::Path,
    /// What the card's renderer (the primary's GLES, or the copy engine)
    /// takes as swapchain buffers.
    render_formats: FormatSet,
    /// Client buffers its exporter may import (the primary's render node).
    import_node: Option<DrmNode>,
    flags: GbmBufferFlags,
    copy: Option<VkCopy>,
}

impl Kms {
    /// Wraps an opened card: its `DrmOutputManager` allocates swapchains
    /// its renderer takes, and its page flips end the frames of its
    /// outputs.
    fn new(
        opened: Opened,
        placement: Placement,
        handle: &LoopHandle<'static, State>,
    ) -> Result<Kms, String> {
        let Placement {
            name,
            path,
            render_formats,
            import_node,
            flags,
            copy,
        } = placement;
        let Opened {
            fd,
            node,
            drm,
            events,
            gbm,
        } = opened;
        let driver = drm.get_driver().map_err(|e| format!("DRM driver: {e}"))?;
        let nvidia = driver
            .name()
            .to_string_lossy()
            .to_lowercase()
            .contains("nvidia");
        let allocator = GbmAllocator::new(gbm.clone(), flags);
        let exporter = GbmFramebufferExporter::new(gbm.clone(), import_node);
        let manager = DrmOutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm),
            COLOR_FORMATS,
            render_formats,
        );
        let token = handle
            .insert_source(events, move |event, metadata, state| match event {
                DrmEvent::VBlank(crtc) => frame_finish(state, node, crtc, metadata),
                DrmEvent::Error(e) => tracing::warn!(?node, "DRM: {e}"),
            })
            .map_err(|e| format!("DRM event source: {e}"))?;
        Ok(Kms {
            node,
            name,
            fd,
            manager,
            nvidia,
            leases: drm_lease::Leases::default(),
            events: Some(token),
            path,
            copy,
        })
    }

    /// Formats the card's renderer binds as swapchain buffers.
    fn render_formats(&self, renderer: &GlesRenderer) -> FormatSet {
        card_formats(self.path, self.copy.as_ref(), renderer)
    }

    fn native(&self) -> bool {
        self.path == multigpu::Path::Native
    }
}

/// Formats the renderer of a card on `path` binds as swapchain buffers:
/// the copy engine's, LINEAR ones the primary renders (direct), or all the
/// primary renders (its own card).
fn card_formats(path: multigpu::Path, copy: Option<&VkCopy>, renderer: &GlesRenderer) -> FormatSet {
    match (copy, path) {
        (Some(copy), _) => copy.supported_formats().unwrap_or_default(),
        (None, multigpu::Path::Direct) => linear(renderer.egl_context().dmabuf_render_formats()),
        (None, _) => renderer.egl_context().dmabuf_render_formats().clone(),
    }
}

fn linear(formats: &FormatSet) -> FormatSet {
    formats
        .iter()
        .filter(|f| f.modifier == Modifier::Linear)
        .copied()
        .collect()
}

/// The secondaries driven from the start: the cards with a monitor
/// connected (`gpu::secondaries`), each opened with `open`. A card that
/// fails is logged and skipped; the primary is already up.
fn startup_secondaries<K>(
    cards: Vec<gpu::Card>,
    primary: &str,
    mut open: impl FnMut(&gpu::Card) -> Result<Option<K>, String>,
) -> Vec<K> {
    let mut opened = Vec::new();
    for card in gpu::secondaries(cards, primary) {
        match open(&card) {
            Ok(Some(k)) => opened.push(k),
            Ok(None) => {}
            Err(e) => tracing::warn!(card = card.name, "multi-GPU: not driving: {e}"),
        }
    }
    opened
}

/// The path the rule gives `card` next to the primary (`render_node`,
/// NVIDIA or not) and its copy engine: the only place a secondary reaches
/// Vulkan. Reads sysfs and Vulkan; opens no card node.
fn plan_secondary(
    card: &gpu::Card,
    primary_nvidia: bool,
    render_node: DrmNode,
) -> Result<(multigpu::Path, Option<VkCopy>), String> {
    let node_path = card.primary_node();
    let node =
        DrmNode::from_path(&node_path).map_err(|e| format!("{}: {e}", node_path.display()))?;
    let driver = gpu::driver(&card.name).unwrap_or_default();
    let nvidia = driver.contains("nvidia");
    let primary_gpu = Gpu {
        nvidia: primary_nvidia,
        vulkan: primary_nvidia && vkcopy::available(render_node),
    };
    let card_gpu = Gpu {
        nvidia,
        vulkan: nvidia && vkcopy::available(node),
    };
    let path = multigpu::path_for(primary_gpu, card_gpu, false);
    let copy = match path {
        multigpu::Path::Dark(_) => None,
        multigpu::Path::Push => Some(
            VkCopy::new(render_node, vkcopy::Mode::Push)?
                .cached_targets(multigpu::cpu_cached(&driver)),
        ),
        multigpu::Path::Pull => Some(VkCopy::new(node, vkcopy::Mode::Pull)?),
        multigpu::Path::Direct | multigpu::Path::Native => None,
    };
    Ok((path, copy))
}

/// Opens `card` next to the primary on the path the rule gives it, or
/// leaves it (`Ok(None)`, logged) when the path is dark. No DRM master is
/// taken for a dark card.
fn open_secondary(
    session: &mut LibSeatSession,
    primary: &Kms,
    render_node: DrmNode,
    renderer: &GlesRenderer,
    card: &gpu::Card,
    handle: &LoopHandle<'static, State>,
) -> Result<Option<Kms>, String> {
    let (path, copy) = plan_secondary(card, primary.nvidia, render_node)?;
    if let multigpu::Path::Dark(why) = path {
        tracing::warn!(card = card.name, "multi-GPU: its outputs stay dark: {why}");
        return Ok(None);
    }
    let node_path = card.primary_node();
    let render_formats = card_formats(path, copy.as_ref(), renderer);
    let opened = open_card(session, &node_path)?;
    let device = opened.fd.device_fd();
    tracing::info!(
        card = card.name,
        ?path,
        "multi-GPU: driving a secondary card"
    );
    let kms = Kms::new(
        opened,
        Placement {
            name: card.name.clone(),
            path,
            render_formats,
            import_node: None,
            // Nothing renders on the card itself: its buffers are scanned
            // out and written by the primary or a copy engine.
            flags: GbmBufferFlags::SCANOUT,
            copy,
        },
        handle,
    );
    match kms {
        Ok(k) => Ok(Some(k)),
        Err(e) => {
            release(session, device);
            Err(e)
        }
    }
}

/// What a udev event for a DRM card asks for.
#[derive(Debug, PartialEq, Eq)]
enum CardAction<N> {
    /// Drive the new card with this name, if it has connectors.
    Adopt(String),
    /// An undriven card changed: try it again (it failed before, or it was
    /// added while the session was away).
    Retry(libc::dev_t),
    /// Compare a driven card's connectors with its lit outputs.
    Rescan(N),
    /// A driven secondary went: forget its outputs.
    Remove(N),
    /// The primary went: the renderer and every texture lived on it.
    Quit,
    Ignore,
}

/// The rule behind [`card_event`]; `driven` maps a device number to its
/// driven card.
fn card_action<N>(
    event: &UdevEvent,
    primary: libc::dev_t,
    driven: impl Fn(libc::dev_t) -> Option<N>,
) -> CardAction<N> {
    match event {
        UdevEvent::Added { device_id, path } => match path.file_name().and_then(|n| n.to_str()) {
            Some(name) if driven(*device_id).is_none() && name.starts_with("card") => {
                CardAction::Adopt(name.to_owned())
            }
            _ => CardAction::Ignore,
        },
        UdevEvent::Changed { device_id } => match driven(*device_id) {
            Some(node) => CardAction::Rescan(node),
            None => CardAction::Retry(*device_id),
        },
        UdevEvent::Removed { device_id } if *device_id == primary => CardAction::Quit,
        UdevEvent::Removed { device_id } => {
            driven(*device_id).map_or(CardAction::Ignore, CardAction::Remove)
        }
    }
}

/// A udev event for a DRM card ([`card_action`]).
fn card_event(state: &mut State, event: UdevEvent) {
    let Imp::Udev(u) = &state.backend.imp else {
        return;
    };
    let primary = u.cards[0].node.dev_id();
    let action = card_action(&event, primary, |id| {
        u.cards
            .iter()
            .find(|c| c.node.dev_id() == id)
            .map(|c| c.node)
    });
    match action {
        CardAction::Adopt(name) => add_card(state, &name),
        CardAction::Retry(id) => {
            let name = DrmNode::from_dev_id(id)
                .ok()
                .and_then(|n| n.dev_path())
                .and_then(|p| p.file_name()?.to_str().map(str::to_owned));
            if let Some(name) = name {
                add_card(state, &name);
            }
        }
        CardAction::Rescan(node) => rescan_card(state, node),
        CardAction::Remove(node) => remove_card(state, node),
        CardAction::Quit => {
            tracing::error!("the GPU driving the outputs was removed; quitting");
            state.loop_signal.stop();
        }
        CardAction::Ignore => {}
    }
}

/// Drives the card `name` (hotplugged, or not driven yet) when it has
/// connectors.
fn add_card(state: &mut State, name: &str) {
    let Imp::Udev(u) = &state.backend.imp else {
        return;
    };
    if u.cards.iter().any(|c| c.name == name) {
        return;
    }
    let Some(card) = gpu::secondaries(gpu::cards(), "")
        .into_iter()
        .find(|c| c.name == name)
    else {
        return;
    };
    let handle = state.loop_handle.clone();
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    let Udev {
        session,
        cards,
        renderer,
        render_node,
        ..
    } = &mut **u;
    let kms = match open_secondary(session, &cards[0], *render_node, renderer, &card, &handle) {
        Ok(Some(k)) => k,
        Ok(None) => return,
        Err(e) => return tracing::warn!(card = name, "multi-GPU: not driving: {e}"),
    };
    let node = kms.node;
    cards.push(kms);
    if let Some(k) = cards.last_mut() {
        k.leases.init(&state.display_handle, &node);
    }
    rescan_card(state, node);
}

/// The secondary card at `node` went (unplugged, or its copy engine was
/// lost): its outputs go with it, and the device goes back to libseat.
fn remove_card(state: &mut State, node: DrmNode) {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    let Some(i) = u.cards.iter().position(|c| c.node == node) else {
        return;
    };
    let outputs: Vec<Output> = u
        .surfaces
        .iter()
        .filter(|s| s.card == node)
        .map(|s| s.output.clone())
        .collect();
    // Surfaces first: their swapchains belong to the card's device.
    u.surfaces.retain(|s| s.card != node);
    let mut card = u.cards.remove(i);
    if let Some(old) = card.leases.retire() {
        u.retired_leases.retain(|r| r.node() != old.node());
        u.retired_leases.push(old);
    }
    let token = card.events;
    let device = card.fd.device_fd();
    tracing::info!(card = card.name, "multi-GPU: card removed");
    drop(card);
    if let Some(t) = token {
        state.loop_handle.remove(t);
    }
    // Give the device back, so it can be opened again, once its event
    // source is dropped too: calloop defers that while the source is
    // dispatching (a flip that led here).
    state.loop_handle.insert_idle(move |state| {
        if let Imp::Udev(u) = &mut state.backend.imp {
            release(&mut u.session, device);
        }
    });
    for output in outputs {
        state.remove_output(&output);
    }
    prune_off(state);
}

/// Lights every connected connector the config does not disable, and
/// offers linux-drm-syncobj when the kernel can signal eventfds.
pub fn init_outputs(state: &mut State) -> Result<(), String> {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return Err("not the udev backend".into());
    };
    // Client buffers are used on the primary only, so their timelines are too.
    if supports_syncobj_eventfd(&u.cards[0].fd) {
        u.syncobj = Some(DrmSyncobjState::new::<State>(
            &state.display_handle,
            u.cards[0].fd.clone(),
        ));
    }
    let nodes: Vec<DrmNode> = u.cards.iter().map(|c| c.node).collect();
    for card in &mut u.cards {
        card.leases.init(&state.display_handle, &card.node);
    }
    for node in nodes {
        rescan_card(state, node);
    }
    let Imp::Udev(u) = &state.backend.imp else {
        unreachable!()
    };
    for card in &u.cards {
        if let Ok(res) = card.manager.device().resource_handles() {
            let crtcs: Vec<crtc::Handle> = u
                .surfaces
                .iter()
                .filter(|s| s.card == card.node)
                .map(|s| s.crtc)
                .collect();
            kms::log_device(card.manager.device(), &res, &crtcs);
        }
    }
    if u.surfaces.is_empty() {
        let names: Vec<&str> = u.cards.iter().map(|c| c.name.as_str()).collect();
        return Err(format!("no output could be lit on {}", names.join(", ")));
    }
    Ok(())
}

/// Rescans the card at `node` ([`rescan`]); a secondary with no
/// connector connected any more is let go ([`keep_card`]).
fn rescan_card(state: &mut State, node: DrmNode) {
    let connected = rescan(state, node);
    let primary = matches!(&state.backend.imp, Imp::Udev(u) if u.cards.first().is_some_and(|c| c.node == node));
    let driven = matches!(&state.backend.imp, Imp::Udev(u) if u.card(node).is_some());
    if driven && !keep_card(primary, connected) {
        tracing::info!(
            ?node,
            "multi-GPU: no monitor left on the card; letting it go"
        );
        remove_card(state, node);
    }
}

/// Secondaries are driven only while a connector is connected: until then
/// Caelum takes no DRM master on them and makes no copy engine. The
/// primary stays; a card whose connectors could not be read stays too.
fn keep_card(primary: bool, connected: Option<usize>) -> bool {
    primary || connected != Some(0)
}

/// Compares the connectors of the card at `node` with its lit outputs:
/// lights new ones, drops gone ones. Returns how many are connected
/// (desktop and leased alike), or `None` when they could not be read.
fn rescan(state: &mut State, node: DrmNode) -> Option<usize> {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return None;
    };
    let card = u.cards.iter_mut().find(|c| c.node == node)?;
    let dev = card.manager.device();
    let res = dev.resource_handles().ok()?;
    let mut connected = Vec::new();
    for handle in res.connectors() {
        if let Ok(info) = dev.get_connector(*handle, true)
            && info.state() == connector::State::Connected
        {
            connected.push(info);
        }
    }
    let count = connected.len();
    // Non-desktop connectors (VR headsets) are offered for lease instead.
    let (lease, connected): (Vec<_>, Vec<_>) = connected
        .into_iter()
        .partition(|c| drm_lease::non_desktop(dev, c.handle()));
    let card_name = &card.name;
    card.leases.offer(&lease, |info| {
        let name = kms::connector_name(info);
        let edid = std::fs::read(format!("/sys/class/drm/{card_name}-{name}/edid"))
            .ok()
            .and_then(|d| edid::parse(&d));
        let description = edid.map_or_else(
            || name.clone(),
            |e| format!("{} {}", e.manufacturer, e.name.unwrap_or_default()),
        );
        (name, description)
    });
    let gone: Vec<Output> = u
        .surfaces
        .iter()
        .filter(|s| s.card == node && !connected.iter().any(|c| c.handle() == s.connector))
        .map(|s| s.output.clone())
        .collect();
    for output in gone {
        if let Imp::Udev(u) = &mut state.backend.imp {
            u.surfaces.retain(|s| s.output != output);
        }
        tracing::info!(output = output.name(), "output disconnected");
        state.remove_output(&output);
    }
    prune_off(state);
    for info in connected {
        let lit = matches!(&state.backend.imp, Imp::Udev(u) if u.surfaces.iter().any(|s| s.card == node && s.connector == info.handle()));
        let name = kms::connector_name(&info);
        if lit {
            // A hotplug event or a resume: a link that went bad, or state
            // another session changed, gets a modeset (KWin's forced
            // modeset on `LinkStatus::Bad`).
            let output = match &state.backend.imp {
                Imp::Udev(u) => u
                    .surfaces
                    .iter()
                    .find(|s| s.card == node && s.connector == info.handle())
                    .map(|s| s.output.clone()),
                _ => None,
            };
            if let Some(output) = output {
                modeset_state(state, &output);
            }
            continue;
        }
        if state.config.output(&name).is_some_and(|c| !c.enabled) {
            if !state.outputs_off.iter().any(|o| o.name() == name) {
                let output = dormant(state, node, &info);
                state.output_off_add(output);
            }
            continue;
        }
        if let Err(e) = light(state, node, &res, &info) {
            tracing::warn!(output = name, "cannot light: {e}");
        }
    }
    if let Imp::Udev(u) = &mut state.backend.imp
        && let Some(card) = u.cards.iter_mut().find(|c| c.node == node)
    {
        let _ = match card.copy.as_mut() {
            Some(copy) => card
                .manager
                .try_to_restore_modifiers::<_, FrameElement<'static>>(
                    copy,
                    &DrmOutputRenderElements::default(),
                )
                .is_ok(),
            None => card
                .manager
                .try_to_restore_modifiers::<_, CaelumElement<GlesRenderer>>(
                    &mut u.renderer,
                    &DrmOutputRenderElements::default(),
                )
                .is_ok(),
        };
    }
    Some(count)
}

/// Forgets turned-off outputs whose monitor is connected to no driven card
/// any more: unplugged, its card let go, or its connector destroyed (a dock
/// unplugged). Connector names are unique across cards: the kernel numbers
/// each type globally.
fn prune_off(state: &mut State) {
    let Imp::Udev(u) = &state.backend.imp else {
        return;
    };
    let connected: Vec<String> = u
        .cards
        .iter()
        .flat_map(|card| {
            let dev = card.manager.device();
            dev.resource_handles()
                .map(|res| {
                    res.connectors()
                        .iter()
                        .filter_map(|h| dev.get_connector(*h, false).ok())
                        .filter(|i| i.state() == connector::State::Connected)
                        .map(|i| kms::connector_name(&i))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect();
    let gone: Vec<String> = state
        .outputs_off
        .iter()
        .map(|o| o.name())
        .filter(|n| !connected.contains(n))
        .collect();
    for name in gone {
        state.output_off_remove(&name);
    }
}

/// A connected output the config keeps off: known (modes, make, model)
/// but not lit (`output_toggle.rs`).
fn dormant(state: &State, node: DrmNode, info: &connector::Info) -> Output {
    let name = kms::connector_name(info);
    let card = match &state.backend.imp {
        Imp::Udev(u) => u.card(node).map(|c| c.name.clone()).unwrap_or_default(),
        _ => String::new(),
    };
    let edid = std::fs::read(format!("/sys/class/drm/{card}-{name}/edid"))
        .ok()
        .and_then(|d| edid::parse(&d));
    let make = edid
        .as_ref()
        .map_or("Unknown".to_owned(), |e| e.manufacturer.clone());
    let model = edid
        .as_ref()
        .and_then(|e| e.name.clone())
        .unwrap_or_else(|| "Unknown".to_owned());
    let size = edid.as_ref().and_then(|e| e.size_mm).or(info.size());
    let output = Output::new(
        name.clone(),
        crate::output::physical(&make, &model, size, kms::subpixel(info.subpixel())),
    );
    for m in info.modes() {
        output.add_mode(WlMode::from(*m));
    }
    let cfg = state.config.output(&name);
    crate::custom_modes::sync(&output, cfg);
    let modes = crate::custom_modes::with_offered(info.modes(), cfg);
    let keys: Vec<ModeKey> = modes.iter().map(ModeKey::of).collect();
    if let Some(i) = kms::pick_mode(&keys, cfg.and_then(|c| c.parsed_mode())) {
        let mode = WlMode::from(modes[i]);
        let position = cfg.and_then(|c| c.position).map(|[x, y]| (x, y).into());
        output.change_current_state(Some(mode), None, None, position);
        output.set_preferred(mode);
    }
    output
}

/// Lights the connected connector `name` (an output turned on again).
pub fn light_named(state: &mut State, name: &str) -> Result<Output, String> {
    let Imp::Udev(u) = &state.backend.imp else {
        return Err("not the udev backend".into());
    };
    let found = u.cards.iter().find_map(|card| {
        let dev = card.manager.device();
        let res = dev.resource_handles().ok()?;
        let info = res
            .connectors()
            .iter()
            .filter_map(|h| dev.get_connector(*h, true).ok())
            .find(|i| i.state() == connector::State::Connected && kms::connector_name(i) == name)?;
        Some((card.node, res, info))
    });
    let (node, res, info) = found.ok_or_else(|| format!("{name} is not connected"))?;
    light(state, node, &res, &info)?;
    state
        .outputs
        .iter()
        .map(|o| o.output.clone())
        .find(|o| o.name() == name)
        .ok_or_else(|| format!("{name} was not lit"))
}

/// Creates the output for `info`: configured mode, a free CRTC, the
/// primary and cursor planes (no overlay planes on NVIDIA), and the VRR
/// policy.
fn light(
    state: &mut State,
    node: DrmNode,
    res: &smithay::reexports::drm::control::ResourceHandles,
    info: &connector::Info,
) -> Result<(), String> {
    let name = kms::connector_name(info);
    let cfg = state.config.output(&name).cloned();
    let Imp::Udev(u) = &mut state.backend.imp else {
        return Ok(());
    };
    // The monitor's modes and the custom ones.
    let modes = crate::custom_modes::with_offered(info.modes(), cfg.as_ref());
    let keys: Vec<ModeKey> = modes.iter().map(ModeKey::of).collect();
    let index =
        kms::pick_mode(&keys, cfg.as_ref().and_then(|c| c.parsed_mode())).ok_or("no modes")?;
    let drm_mode = modes[index];
    let card = u.card(node).ok_or("card gone")?;
    let used: HashSet<crtc::Handle> = u
        .surfaces
        .iter()
        .filter(|s| s.card == node)
        .map(|s| s.crtc)
        .chain(card.leases.crtcs())
        .collect();
    let crtc = kms::pick_crtc(card.manager.device(), res, info, &used).ok_or("no free CRTC")?;
    let mut planes = card
        .manager
        .device()
        .planes(&crtc)
        .map_err(|e| format!("planes: {e}"))?;
    if card.nvidia {
        // Overlay planes misbehave on NVIDIA (Smithay's anvil disables them too).
        planes.overlay.clear();
    }
    if !card.native() {
        // A secondary card shows only the primary's frame: no client
        // buffer or cursor reaches its planes (a buffer from another GPU
        // may not import there, MG3).
        planes.overlay.clear();
        planes.cursor.clear();
    }
    let raw = std::fs::read(format!("/sys/class/drm/{}-{name}/edid", card.name)).ok();
    let edid = raw.as_deref().and_then(edid::parse);
    let make = edid
        .as_ref()
        .map_or("Unknown".to_owned(), |e| e.manufacturer.clone());
    let model = edid
        .as_ref()
        .and_then(|e| e.name.clone())
        .unwrap_or_else(|| "Unknown".to_owned());
    tracing::info!(output = name, mode = %keys[index], ?crtc, "lighting output");

    let wl_mode = WlMode::from(drm_mode);
    // The EDID's size as KWin reads it, else the connector's.
    let size = edid.as_ref().and_then(|e| e.size_mm).or(info.size());
    let physical = crate::output::physical(&make, &model, size, kms::subpixel(info.subpixel()));
    let output = state.add_output(&name, physical, wl_mode, None);
    // Every mode the monitor offers, and the custom ones, for output
    // management.
    for m in info.modes() {
        output.add_mode(WlMode::from(*m));
    }
    crate::custom_modes::sync(&output, cfg.as_ref());
    let Imp::Udev(u) = &mut state.backend.imp else {
        return Ok(());
    };
    let Some(card) = u.cards.iter_mut().find(|c| c.node == node) else {
        state.remove_output(&output);
        return Err("card gone".into());
    };
    let drm = match card.copy.as_mut() {
        Some(copy) => card
            .manager
            .initialize_output::<_, FrameElement<'static>>(
                crtc,
                drm_mode,
                &[info.handle()],
                &output,
                Some(planes),
                copy,
                &DrmOutputRenderElements::default(),
            )
            .map_err(|e| e.to_string()),
        None => card
            .manager
            .initialize_output::<_, CaelumElement<GlesRenderer>>(
                crtc,
                drm_mode,
                &[info.handle()],
                &output,
                Some(planes),
                &mut u.renderer,
                &DrmOutputRenderElements::default(),
            )
            .map_err(|e| e.to_string()),
    };
    let drm = match drm {
        Ok(d) => d,
        Err(e) => {
            state.remove_output(&output);
            return Err(format!("initialising {name}: {e}"));
        }
    };
    let vrr = cfg.map(|c| c.vrr).unwrap_or_default();
    let vrr_support = drm
        .with_compositor(|c| c.vrr_supported(info.handle()))
        .unwrap_or(VrrSupport::NotSupported);
    if vrr == Vrr::On && vrr_support != VrrSupport::NotSupported {
        // Before the first commit, so even a VRR change that needs a modeset is free.
        if let Err(e) = drm.with_compositor(|c| c.use_vrr(true)) {
            tracing::warn!(output = name, "VRR: {e}");
        }
    }
    let feedback = if card.native() {
        drm.with_compositor(|c| surface_feedback(&u.renderer, u.render_node, c.surface()))
    } else {
        // Clients render on the primary; nothing of theirs is scanned out.
        DmabufFeedbackBuilder::new(u.render_node.dev_id(), u.renderer.dmabuf_formats())
            .build()
            .ok()
            .map(|render| SurfaceFeedback {
                scanout: render.clone(),
                render,
            })
    };
    let gamma = if card.manager.device().is_atomic() {
        KmsGamma::discover(&card.fd, crtc)
    } else {
        None
    };
    match &gamma {
        Some(g) => tracing::info!(
            output = name,
            size = g.kms.size,
            left_set = g.state.is_dirty(),
            "gamma: GAMMA_LUT"
        ),
        None => tracing::info!(
            output = name,
            "gamma: no GAMMA_LUT; gamma clients get `failed`"
        ),
    }
    tracing::info!(output = name, ?vrr_support, ?vrr, "output lit");
    u.surfaces.push(Surface {
        card: node,
        output: output.clone(),
        connector: info.handle(),
        crtc,
        drm,
        feedback,
        vrr_support,
        vrr,
        gamma,
        modeset_tried: Vec::new(),
        offscreen: None,
        drawn: SyncPoint::signaled(),
        fence: None,
        failed: 0,
        lost: 0,
    });
    let vrr_on = u
        .surfaces
        .last()
        .is_some_and(|s| s.drm.with_compositor(|c| c.vrr_enabled()));
    if let Some(o) = state.output_state(&output) {
        o.vrr_capable = vrr_support != VrrSupport::NotSupported;
        o.frame_clock.set_vrr(vrr_on);
    }
    // After the push: an EDID profile picks the swapchain's depth.
    state.color_output_added(&output, edid.as_ref().map(|e| e.chromaticity));
    // Colour and link state the last DRM master left goes with the first
    // modeset (a forced one if Smithay found the CRTC already showing this
    // mode).
    modeset_state(state, &output);
    // Brightness devices find their monitor by its EDID.
    if let Some(raw) = raw {
        output
            .user_data()
            .insert_if_missing(|| crate::protocols::external_brightness::RawEdid(raw));
        state.brightness_output_added(&output);
    }
    // A limited RGB range is the gamma LUT's.
    state.gamma_reapply(&output);
    state.ipc_outputs_changed();
    state.queue_redraw(&output);
    Ok(())
}

/// Sets what `output`'s modesets write beside Smithay's own state: the
/// connector, CRTC and plane properties that differ from Caelum's
/// (`modeset.rs`). When something differs the next frame is a modeset;
/// a difference already tried (the driver refused it) is not retried until
/// the session comes back, except a link gone bad.
fn modeset_state(state: &mut State, output: &Output) {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    let Some(s) = u.surfaces.iter_mut().find(|s| &s.output == output) else {
        return;
    };
    let Some(card) = u.cards.iter().find(|c| c.node == s.card) else {
        return;
    };
    if !card.manager.device().is_atomic() {
        return;
    }
    let planes: Vec<plane::Handle> = s.drm.with_compositor(|c| {
        let p = c.surface().planes();
        p.primary
            .iter()
            .chain(&p.cursor)
            .map(|i| i.handle)
            .collect()
    });
    let props = modeset::read_output(&card.fd, s.connector, s.crtc, &planes);
    let info = card.fd.get_connector(s.connector, false).ok();
    let internal = info.as_ref().is_some_and(|i| {
        matches!(
            i.interface(),
            connector::Interface::EmbeddedDisplayPort
                | connector::Interface::LVDS
                | connector::Interface::DSI
        )
    });
    // The panel's own mode, which needs no scaling.
    let native = info
        .as_ref()
        .and_then(|i| {
            i.modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        })
        .is_none_or(|m| Some(WlMode::from(*m)) == output.current_mode());
    let cx = modeset::Context {
        nvidia: card.nvidia,
        internal,
        native_mode: native,
        mst: modeset::is_mst(&props),
    };
    let settings = modeset::drift(&props, &cx);
    let raw: Vec<_> = settings.iter().map(|v| (v.object, v.prop, v.to)).collect();
    let bad = modeset::link_bad(&settings);
    let retry = raw == s.modeset_tried && !bad;
    s.modeset_tried.clone_from(&raw);
    if settings.is_empty() {
        tracing::debug!(
            output = output.name(),
            "modeset: connector and CRTC state already Caelum's"
        );
        return;
    }
    if retry {
        return;
    }
    let changes: Vec<String> = settings
        .iter()
        .map(|v| format!("{} {}→{}", v.name, v.from, v.to))
        .collect();
    if bad {
        tracing::warn!(
            output = output.name(),
            "link-status Bad: retraining the link with a modeset"
        );
    }
    tracing::info!(
        output = output.name(),
        ?changes,
        "modeset: setting state another DRM master left"
    );
    s.drm.with_compositor(|c| {
        c.surface().set_modeset_properties(raw);
        c.surface().force_modeset();
    });
    state.queue_redraw(output);
}

fn surface_feedback(
    renderer: &GlesRenderer,
    render_node: DrmNode,
    surface: &DrmSurface,
) -> Option<SurfaceFeedback> {
    let render_formats = renderer.dmabuf_formats();
    let scanout_formats: FormatSet = surface
        .plane_info()
        .formats
        .intersection(&render_formats)
        .copied()
        .collect();
    let builder = DmabufFeedbackBuilder::new(render_node.dev_id(), render_formats);
    let render = builder.clone().build().ok()?;
    let scanout = builder
        .add_preference_tranche(
            surface.device_fd().dev_id().ok()?,
            Some(TrancheFlags::Scanout),
            scanout_formats,
        )
        .build()
        .ok()?;
    Some(SurfaceFeedback { render, scanout })
}

/// Starts the frame `queue_redraw` planned (C4).
pub fn schedule_frame(
    handle: &LoopHandle<'static, State>,
    output: &Output,
    deadline: Instant,
) -> Option<RegistrationToken> {
    let output = output.clone();
    let res = handle.insert_source(Timer::from_deadline(deadline), move |_, _, state| {
        render(state, &output);
        TimeoutAction::Drop
    });
    res.inspect_err(|e| tracing::warn!("frame timer: {e}")).ok()
}

fn render(state: &mut State, output: &Output) {
    if state.begin_frame(output).is_none() {
        return;
    }
    if gamma_frame(state, output) {
        // The LUT takes this vblank; the content follows in its own slot
        // after the flip (`again`), reading input as late as it can.
        state.queue_redraw(output);
        state.end_frame(output, Duration::ZERO, FrameEnd::AwaitFlip);
        return;
    }
    let started = Instant::now();
    let clear = clear_color(&state.config);
    let want_vrr = wants_vrr(state, output);
    let mut mirrors = state.capture_composed_take(output);
    let composed = compose(state, output, clear, want_vrr, &mut mirrors);
    state.capture_composed_return(mirrors);
    let failure = composed.as_ref().err().copied();
    let (states, damaged, again) = match composed {
        Ok(Some((states, damaged))) => (Some(states), damaged, false),
        Ok(None) => (None, false, false),
        Err(failure) => (None, false, failure == Failure::Retry),
    };
    let mut again = again;
    let mut end = FrameEnd::Nothing;
    if let Some(states) = &states {
        post_render(state, output, states);
        state.protocols_frame_rendered(output, states);
        send_dmabuf_feedback(state, output, states);
        if damaged {
            let feedback = state.frame_feedback(output, states);
            if let Imp::Udev(u) = &mut state.backend.imp
                && let Some(s) = u.surfaces.iter_mut().find(|s| &s.output == output)
            {
                #[cfg(debug_assertions)]
                let refused = crate::watchdog::fault::refused(
                    s.drm.with_compositor(|c| c.surface().commit_pending()),
                );
                #[cfg(not(debug_assertions))]
                let refused = false;
                let queued = if refused {
                    Err("refused (test fault)".to_owned())
                } else {
                    s.drm.queue_frame(feedback).map_err(|e| e.to_string())
                };
                match queued {
                    Ok(()) => {
                        s.fence = s.drawn.export();
                        end = FrameEnd::AwaitFlip;
                    }
                    Err(e) => {
                        tracing::warn!(output = output.name(), "queueing frame: {e}");
                        // Its damage counts as shown: draw it all again.
                        s.repaint_all();
                        again = u.session.is_active();
                    }
                }
            }
        }
    }
    if again
        && let Imp::Udev(u) = &mut state.backend.imp
        && let Some(s) = u.surfaces.iter_mut().find(|s| &s.output == output)
    {
        s.failed += 1;
        if s.failed == MAX_FAILED {
            tracing::error!(
                output = output.name(),
                "{MAX_FAILED} frames failed; setting the mode again"
            );
            s.set_mode_again();
        } else if s.failed % MAX_FAILED == 0 {
            again = false;
            end = FrameEnd::AwaitFlip;
        }
    }
    state.end_frame(output, started.elapsed(), end);
    match failure {
        Some(Failure::Retire) => retire_output(state, output),
        Some(Failure::RetireCard) => retire_card(state, output),
        _ if again => state.queue_redraw(output),
        _ => {}
    }
}

/// The frame in flight on `output` got no page flip event for `ms` ms
/// ([`crate::backend::flip_lost`]). The first is forgotten and everything
/// painted again. Should that not flip either, or the driver refuse it, the
/// mode is set again ([`Surface::set_mode_again`]).
pub fn flip_lost(state: &mut State, output: &Output, ms: u64, looks: u32) -> bool {
    /// Checks a frame the GPU still draws is given (about 10 s).
    const DRAWING: u32 = 10;
    /// Lost frames after which only a new compositor may help.
    const RESTART: u32 = 10;
    let used = state.idle_seconds() < 10;
    let Imp::Udev(u) = &mut state.backend.imp else {
        return true;
    };
    let Some(s) = u.surfaces.iter_mut().find(|s| &s.output == output) else {
        return true;
    };
    let drawn = s.drawn.is_reached();
    if !drawn && looks < DRAWING {
        if looks == 1 {
            tracing::warn!(
                output = output.name(),
                ms,
                "the GPU is still drawing a frame"
            );
        }
        return false;
    }
    s.lost += 1;
    let (lost, failed) = (s.lost, s.failed);
    let modeset = lost > 1 || failed > 0;
    let waiting = s
        .drm
        .with_compositor(|c| c.pending_frame_is_async().is_some());
    tracing::error!(
        output = output.name(),
        ms,
        lost,
        failed,
        drawn,
        waiting,
        vrr = s.drm.with_compositor(|c| c.vrr_enabled()),
        "frozen: no page flip for the last frame; {}",
        if modeset {
            "setting the mode again"
        } else {
            "drawing another"
        }
    );
    // Nobody at the screen: go on trying, the apps are worth more.
    if lost >= RESTART && used {
        panic!("{} shows nothing after {lost} lost frames", output.name());
    }
    // Frees the frame's buffer. An event that still comes finds no frame.
    if let Err(e) = s.drm.frame_submitted() {
        tracing::warn!(output = output.name(), "giving up the frame: {e}");
    }
    if modeset {
        s.set_mode_again();
    } else {
        s.repaint_all();
    }
    true
}

/// Drops `output`, whose secondary card failed for good, as if its monitor
/// were unplugged: its windows move to the outputs that work. The next
/// rescan of the card (a connector change, or the session coming back)
/// lights it again.
fn retire_output(state: &mut State, output: &Output) {
    if let Imp::Udev(u) = &mut state.backend.imp {
        u.surfaces.retain(|s| &s.output != output);
    }
    tracing::error!(
        output = output.name(),
        "multi-GPU: the output's card failed; turned off until it is rescanned"
    );
    state.remove_output(output);
}

/// Drops the secondary card of `output`, whose copy engine is lost, with
/// all its outputs; the next change of the card or the session coming back
/// opens it again with a new copy engine.
fn retire_card(state: &mut State, output: &Output) {
    let Imp::Udev(u) = &state.backend.imp else {
        return;
    };
    let Some(node) = u
        .surfaces
        .iter()
        .find(|s| &s.output == output)
        .map(|s| s.card)
    else {
        return;
    };
    if u.cards.first().is_some_and(|c| c.node == node) {
        return;
    }
    let name = u
        .cards
        .iter()
        .find(|c| c.node == node)
        .map(|c| c.name.clone());
    tracing::error!(
        output = output.name(),
        "multi-GPU: the card's copy engine is lost; dropping the card until it is tried again"
    );
    remove_card(state, node);
    if let Some(name) = name {
        retry_card(state, name);
    }
}

/// Copy-engine losses after which a card is retried only on its next
/// udev event or session activation: each loss leaks a device.
const AUTO_RETRIES: u32 = 6;

/// How long after its `losses`-th copy-engine loss a card is opened again:
/// 1 s, doubling, none after [`AUTO_RETRIES`].
fn retry_delay(losses: u32) -> Option<std::time::Duration> {
    (1..=AUTO_RETRIES)
        .contains(&losses)
        .then(|| std::time::Duration::from_secs(1 << (losses - 1)))
}

/// Counts a copy-engine loss (or a failed reopen) of the card `name` and
/// opens it again after [`retry_delay`], while it has a monitor and is not
/// driven; a reopen that fails counts as another loss.
fn retry_card(state: &mut State, name: String) {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    let losses = match u.copy_losses.iter_mut().find(|(n, _)| *n == name) {
        Some((_, k)) => {
            *k += 1;
            *k
        }
        None => {
            u.copy_losses.push((name.clone(), 1));
            1
        }
    };
    let Some(delay) = retry_delay(losses) else {
        tracing::warn!(
            card = name,
            "multi-GPU: copy engine lost {losses} times; retrying on the next hotplug"
        );
        return;
    };
    let timer = Timer::from_duration(delay);
    let inserted = state.loop_handle.insert_source(timer, move |_, _, state| {
        add_card(state, &name);
        let driven =
            matches!(&state.backend.imp, Imp::Udev(u) if u.cards.iter().any(|c| c.name == name));
        let monitor = gpu::secondaries(gpu::cards(), "")
            .iter()
            .any(|c| c.name == name);
        if !driven && monitor {
            retry_card(state, name.clone());
        }
        TimeoutAction::Drop
    });
    if let Err(e) = inserted {
        tracing::warn!("multi-GPU: card retry timer: {e}");
    }
}

/// Commits `output`'s due gamma table at the frame start, where no flip of
/// ours is pending. Returns whether it went
/// out with a page flip: then it takes this frame's vblank, and the flip
/// event ends the frame through `frame_finish` like any other.
fn gamma_frame(state: &mut State, output: &Output) -> bool {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return false;
    };
    if !u.session.is_active() {
        return false;
    }
    let Some((card, g)) = u
        .surfaces
        .iter_mut()
        .find(|s| &s.output == output)
        .and_then(|s| Some((s.card, s.gamma.as_mut()?)))
    else {
        return false;
    };
    let Some(card) = u.cards.iter().find(|c| c.node == card) else {
        return false;
    };
    let Some(table) = g.state.due() else {
        return false;
    };
    let started = Instant::now();
    let (flip, tell) = match g.kms.commit(&card.fd, table.as_deref()) {
        Ok(sent) => {
            g.state.committed();
            tracing::debug!(
                output = output.name(),
                client_table = table.is_some(),
                ?sent,
                took = ?started.elapsed(),
                "gamma committed"
            );
            (sent == Sent::Flip, false)
        }
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            // Still due; the frame this one forces tries again.
            tracing::debug!(output = output.name(), "gamma commit: CRTC busy");
            (false, false)
        }
        Err(e) => {
            tracing::warn!(output = output.name(), "gamma commit: {e}");
            (false, g.state.failed())
        }
    };
    let again = g.state.is_dirty();
    if tell {
        state.gamma_fail(output);
    }
    if again {
        state.queue_redraw(output);
    }
    flip
}

/// Renders `output`: its element states and whether anything changed, or
/// what the failure means ([`frame_error`]). Then fills `mirrors` from the
/// frame.
fn compose(
    state: &mut State,
    output: &Output,
    clear: Color32F,
    want_vrr: Option<bool>,
    mirrors: &mut [Mirror],
) -> Result<Option<(RenderElementStates, bool)>, Failure> {
    let parts = state.scene_parts();
    let Imp::Udev(u) = &mut parts.backend.imp else {
        return Ok(None);
    };
    if !u.session.is_active() {
        return Ok(None);
    }
    let Some(s) = u.surfaces.iter_mut().find(|s| &s.output == output) else {
        return Ok(None);
    };
    if let Some(want) = want_vrr {
        let changed = s
            .drm
            .with_compositor(|c| c.vrr_enabled() != want && c.use_vrr(want).is_ok());
        if changed {
            tracing::info!(output = output.name(), on = want, "VRR (auto)");
        }
        if changed && let Some(o) = parts.outputs.iter_mut().find(|o| &o.output == output) {
            o.frame_clock.set_vrr(want);
        }
    }
    let tearing = parts
        .outputs
        .iter()
        .any(|o| &o.output == output && o.tearing);
    // An async flip may change nothing but the primary plane's buffer: the
    // cursor is drawn into the frame, and a client buffer can be scanned
    // out in any format the plane takes.
    let flags = if tearing {
        FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
            | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
            | FrameFlags::ALLOW_ASYNC_PAGE_FLIP
    } else {
        FrameFlags::DEFAULT
    };
    let (elements, extras) =
        output_elements_counted(&mut u.renderer, &parts.scene, parts.cursor, output, true);
    let color = &parts.scene.protocols.color;
    let elements = crate::protocols::blur::manage(
        &mut u.renderer,
        &parts.scene,
        output,
        Some(output),
        elements,
        clear,
    );
    let elements = crate::wm::turn::manage(
        &mut u.renderer,
        &parts.scene,
        output,
        elements,
        extras,
        clear,
    );
    let clear = color.clear_color(Some(output), clear);
    let Some(card) = u.cards.iter_mut().find(|c| c.node == s.card) else {
        return Ok(None);
    };
    let flags = match card.path {
        multigpu::Path::Native => flags,
        multigpu::Path::Push | multigpu::Path::Pull => {
            let frame = CopyFrame {
                renderer: &mut u.renderer,
                gbm: &u.primary_gbm,
                card,
                s,
                output,
            };
            return frame.run(&elements, extras, clear, mirrors);
        }
        // The primary renders straight into the card's buffers; none of
        // its planes takes a client buffer.
        _ => FrameFlags::empty(),
    };
    let result = s.drm.render_frame(&mut u.renderer, &elements, clear, flags);
    match result {
        Ok(frame) => {
            if frame.needs_sync()
                && let PrimaryPlaneElement::Swapchain(element) = &frame.primary_element
            {
                let _ = element.sync.wait();
            }
            s.drawn = match &frame.primary_element {
                PrimaryPlaneElement::Swapchain(element) => element.sync.clone(),
                _ => SyncPoint::signaled(),
            };
            let scale = output.current_scale().fractional_scale();
            fill_from_frame(&mut u.renderer, &frame, &elements, extras, scale, mirrors);
            Ok(Some((frame.states, !frame.is_empty)))
        }
        Err(e) => {
            let err = match e {
                smithay::backend::drm::compositor::RenderFrameError::PrepareFrame(e) => {
                    SwapBuffersError::from(e)
                }
                smithay::backend::drm::compositor::RenderFrameError::RenderFrame(e) => {
                    tracing::warn!(output = output.name(), "rendering: {e}");
                    return Err(Failure::Wait);
                }
            };
            let primary = u.cards.first().is_some_and(|c| c.node == s.card);
            match u.cards.iter_mut().find(|c| c.node == s.card) {
                Some(c) => Err(frame_error(&mut c.manager, output, err, primary)),
                None => Err(Failure::Wait),
            }
        }
    }
}

/// A frame of an output on a copy path:
/// the primary renders the scene into the output's offscreen buffer
/// (damage at age 1), then the card's copy engine moves that damage into
/// the swapchain buffer its `DrmCompositor` picks (MG1, MG2).
struct CopyFrame<'a> {
    renderer: &'a mut GlesRenderer,
    gbm: &'a GbmDevice<DrmDeviceFd>,
    card: &'a mut Kms,
    s: &'a mut Surface,
    output: &'a Output,
}

impl CopyFrame<'_> {
    fn run<E: RenderElement<GlesRenderer>>(
        self,
        elements: &[E],
        extras: usize,
        clear: Color32F,
        mirrors: &mut [Mirror],
    ) -> Result<Option<(RenderElementStates, bool)>, Failure> {
        let CopyFrame {
            renderer,
            gbm,
            card,
            s,
            output,
        } = self;
        let name = output.name();
        let Some(copy) = card.copy.as_mut() else {
            return Ok(None);
        };
        if copy.is_lost() {
            return Err(Failure::RetireCard);
        }
        let Some(mode) = output.current_mode() else {
            return Ok(None);
        };
        let code = s.drm.format();
        let size = Size::<i32, BufferCoords>::from((mode.size.w, mode.size.h));
        let stale = s
            .offscreen
            .as_ref()
            .is_none_or(|o| o.buffer.size() != size || o.buffer.format().code != code);
        if stale {
            s.offscreen = None;
            match Offscreen::new(renderer, gbm, copy, output, code) {
                Ok(o) => s.offscreen = Some(o),
                Err(e) => {
                    tracing::warn!(output = name, "multi-GPU: {e}");
                    return Err(Failure::Wait);
                }
            }
        }
        let Some(off) = s.offscreen.as_mut() else {
            return Ok(None);
        };
        let element_size = output.current_transform().transform_size(mode.size);
        if off.ring.size() != element_size {
            off.ring.reset(element_size);
            off.age = 0;
        }
        // The last copy reads the buffer this render overwrites.
        if let Err(e) = renderer.wait(&copy.last_copy()) {
            tracing::warn!(output = name, "multi-GPU: waiting for the copy: {e}");
        }
        let rendered = match renderer.bind(&mut off.buffer) {
            Ok(mut fb) => off
                .tracker
                .render_output(renderer, &mut fb, off.age, elements, clear)
                .map_err(|e| format!("{e:?}")),
            Err(e) => Err(e.to_string()),
        };
        let res = match rendered {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(output = name, "multi-GPU: offscreen render: {e}");
                off.age = 0;
                return Err(Failure::Wait);
            }
        };
        off.age = 1;
        if let Some(d) = res.damage.filter(|d| !d.is_empty()) {
            off.ring.push(d.clone());
            off.rendered = res.sync.clone();
        }
        let states = res.states;
        // The element names this output's offscreen buffer: a frame never
        // copies another output's.
        let frame_elements = [FrameElement::new(
            &off.id,
            &off.ring,
            &off.buffer,
            &off.rendered,
        )];
        let result = s
            .drm
            .render_frame(copy, &frame_elements, clear, FrameFlags::empty());
        match result {
            Ok(frame) => {
                if frame.needs_sync()
                    && let PrimaryPlaneElement::Swapchain(element) = &frame.primary_element
                {
                    let _ = element.sync.wait();
                }
                let flip = !frame.is_empty;
                drop(frame);
                tracing::trace!(output = name, stats = ?copy.stats(), "multi-GPU: copied");
                fill_from_buffer(renderer, &mut off.buffer, elements, extras, mirrors);
                Ok(Some((states, flip)))
            }
            Err(e) => {
                let err = match e {
                    smithay::backend::drm::compositor::RenderFrameError::PrepareFrame(e) => {
                        SwapBuffersError::from(e)
                    }
                    smithay::backend::drm::compositor::RenderFrameError::RenderFrame(e) => {
                        tracing::warn!(output = name, "multi-GPU: copying: {e}");
                        return Err(copy_failure(copy));
                    }
                };
                Err(frame_error(&mut card.manager, output, err, false))
            }
        }
    }
}

impl Offscreen {
    /// A buffer on the primary GPU the size of `output`'s mode, in `code`
    /// with a modifier the primary renders and the copy engine reads.
    fn new(
        renderer: &GlesRenderer,
        gbm: &GbmDevice<DrmDeviceFd>,
        copy: &VkCopy,
        output: &Output,
        code: Fourcc,
    ) -> Result<Offscreen, String> {
        let mode = output.current_mode().ok_or("no mode")?;
        let modifiers = copy.source_modifiers(code, renderer.egl_context().dmabuf_render_formats());
        if modifiers.is_empty() {
            return Err(format!("no {code:?} modifier both GPUs take"));
        }
        let mut allocator = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING);
        let bo = allocator
            .create_buffer(mode.size.w as u32, mode.size.h as u32, code, &modifiers)
            .map_err(|e| format!("offscreen buffer: {e}"))?;
        let buffer = bo
            .export()
            .map_err(|e| format!("offscreen buffer export: {e:?}"))?;
        tracing::info!(
            output = output.name(),
            ?code,
            modifier = ?buffer.format().modifier,
            "multi-GPU: offscreen buffer"
        );
        Ok(Offscreen {
            buffer,
            tracker: OutputDamageTracker::from_output(output),
            age: 0,
            ring: DamageRing::new(output.current_transform().transform_size(mode.size)),
            id: Id::new(),
            rendered: SyncPoint::signaled(),
        })
    }
}

/// What a failed frame means for its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// Nothing to do before the next frame is due.
    Wait,
    /// Try again at once.
    Retry,
    /// Another DRM master changed the routing: reset the card's KMS
    /// state, then retry.
    Reset,
    /// A secondary card is lost: drop the output ([`retire_output`]); the
    /// primary's outputs still show the session.
    Retire,
    /// A secondary card's copy engine is lost: drop the card
    /// ([`retire_card`]).
    RetireCard,
    /// The primary is lost: a frozen screen would trap the user, so crash,
    /// and the session restarts the compositor or returns to the login
    /// screen.
    Crash,
}

/// A copy that failed: the card goes when its copy engine is lost (a hung
/// or reset device); a copy still waiting for the primary's render is
/// tried again; else the next frame tries again.
fn copy_failure(copy: &VkCopy) -> Failure {
    if copy.is_lost() {
        Failure::RetireCard
    } else if copy.is_busy() {
        Failure::Retry
    } else {
        Failure::Wait
    }
}

/// The rule behind [`frame_error`]: what `err` on an output of the primary
/// card (`primary`) or of a secondary one means.
fn classify(err: &SwapBuffersError, primary: bool) -> Failure {
    match err {
        SwapBuffersError::AlreadySwapped => Failure::Wait,
        SwapBuffersError::TemporaryFailure(e) => {
            if matches!(e.downcast_ref::<DrmError>(), Some(DrmError::DeviceInactive)) {
                Failure::Wait
            } else {
                Failure::Retry
            }
        }
        SwapBuffersError::ContextLost(e) => {
            if let Some(DrmError::TestFailed(_)) = e.downcast_ref::<DrmError>() {
                Failure::Reset
            } else if primary {
                Failure::Crash
            } else {
                Failure::Retire
            }
        }
    }
}

/// Acts on a failed frame of `output` (resets KMS, or crashes for the
/// primary) and returns what is left for the caller: wait, retry, retire.
fn frame_error(
    manager: &mut Manager,
    output: &Output,
    err: SwapBuffersError,
    primary: bool,
) -> Failure {
    match classify(&err, primary) {
        Failure::Reset => {
            // Most likely another DRM master changed CRTC/connector routing
            // while we were switched away: start from a clean state.
            tracing::warn!(
                output = output.name(),
                "atomic test failed; resetting KMS state"
            );
            if let Err(e) = manager.device_mut().reset_state() {
                tracing::error!("resetting KMS state: {e}");
            }
            Failure::Retry
        }
        Failure::Crash => panic!("rendering on {} lost: {err}", output.name()),
        Failure::Retire => {
            tracing::error!(output = output.name(), "multi-GPU: frame lost: {err}");
            Failure::Retire
        }
        Failure::Retry => {
            tracing::warn!(output = output.name(), "drawing the frame again: {err}");
            Failure::Retry
        }
        other => other,
    }
}

/// `Some(on)` when the VRR policy is `auto` and the connector can switch
/// without a modeset: on while the active window is fullscreen on
/// `output`, Wayland or X11 ([`State::adaptive_sync_wanted`], decided at
/// the frame's start).
fn wants_vrr(state: &State, output: &Output) -> Option<bool> {
    let Imp::Udev(u) = &state.backend.imp else {
        return None;
    };
    let s = u.surfaces.iter().find(|s| &s.output == output)?;
    if s.vrr != Vrr::Auto || s.vrr_support != VrrSupport::Supported {
        return None;
    }
    state
        .outputs
        .iter()
        .find(|o| &o.output == output)
        .map(|o| o.adaptive_sync)
}

fn send_dmabuf_feedback(state: &State, output: &Output, states: &RenderElementStates) {
    let Imp::Udev(u) = &state.backend.imp else {
        return;
    };
    let Some(fb) = u
        .surfaces
        .iter()
        .find(|s| &s.output == output)
        .and_then(|s| s.feedback.clone())
    else {
        return;
    };
    let select =
        |surface: &_, _: &_| select_dmabuf_feedback(surface, states, &fb.render, &fb.scanout);
    for w in state.space.elements() {
        if state.space.outputs_for_element(w).contains(output) {
            w.send_dmabuf_feedback(output, surface_primary_scanout_output, select);
        }
    }
    for l in layer_map_for_output(output).layers() {
        l.send_dmabuf_feedback(output, surface_primary_scanout_output, select);
    }
}

/// Which surface (by its `(card, CRTC)`) a page flip on `crtc` of the
/// card at `node` ends. CRTC handles are per card, and every card numbers
/// its objects from the same small integers: matching the CRTC alone would
/// end another card's frame (MG5).
fn flip_owner(
    surfaces: impl IntoIterator<Item = (DrmNode, crtc::Handle)>,
    node: DrmNode,
    crtc: crtc::Handle,
) -> Option<usize> {
    surfaces.into_iter().position(|k| k == (node, crtc))
}

/// A page flip completed on `crtc` of the card at `node`.
fn frame_finish(
    state: &mut State,
    node: DrmNode,
    crtc: crtc::Handle,
    metadata: &mut Option<DrmEventMetadata>,
) {
    #[cfg(debug_assertions)]
    if crate::watchdog::fault::frame_end() {
        return;
    }
    crate::stats::part("a page flip");
    let now = state.monotonic_now();
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    let Some(i) = flip_owner(u.surfaces.iter().map(|s| (s.card, s.crtc)), node, crtc) else {
        return;
    };
    let s = &mut u.surfaces[i];
    let output = s.output.clone();
    (s.failed, s.lost) = (0, 0);
    let drawn = s.fence.take().and_then(super::fence::signalled_at);
    let hw_time = metadata.as_ref().and_then(|m| match m.time {
        DrmEventTime::Monotonic(t) if !t.is_zero() => Some(t),
        _ => None,
    });
    let seq = metadata.as_ref().map_or(0, |m| m.sequence as u64);
    // Never ahead of now: the next frame would wait until then.
    let at = hw_time.map_or(now, |t| t.min(now));
    let vrr = s.drm.with_compositor(|c| c.vrr_enabled());
    // An async flip's event carries the last vblank's time, not the flip's.
    let async_flip = s.drm.with_compositor(|c| c.pending_frame_is_async()) == Some(true);
    let at = if async_flip { now } else { at };
    match s.drm.frame_submitted() {
        Ok(Some(Some(mut feedback))) => {
            let period = output.current_mode().map_or(Duration::ZERO, |m| {
                Duration::from_nanos(1_000_000_000_000 / m.refresh.max(1) as u64)
            });
            let refresh = if vrr {
                Refresh::Variable(period)
            } else {
                Refresh::Fixed(period)
            };
            let flags = if async_flip {
                wp_presentation_feedback::Kind::HwCompletion
            } else if hw_time.is_some() {
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion
            } else {
                wp_presentation_feedback::Kind::Vsync
            };
            feedback.presented::<_, smithay::utils::Monotonic>(at, refresh, seq, flags);
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(output = output.name(), "page flip: {e}"),
    }
    if async_flip {
        state.frame_presented_async(&output, drawn);
    } else {
        state.frame_presented(&output, at, drawn);
    }
}

/// Switched away (another VT, or the session lost the seat).
fn pause(state: &mut State) {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    tracing::info!("session paused");
    u.libinput.suspend();
    // Another DRM master may change what was refused before.
    for s in &mut u.surfaces {
        s.modeset_tried.clear();
    }
    for card in &mut u.cards {
        card.manager.pause();
        card.leases.suspend();
    }
}

/// Switched back: input resumes, KMS is re-activated and every output
/// redrawn in full.
fn activate(state: &mut State) {
    let Imp::Udev(u) = &mut state.backend.imp else {
        return;
    };
    tracing::info!("session active");
    if let Err(e) = u.libinput.resume() {
        tracing::warn!("resuming libinput: {e:?}");
    }
    for card in &mut u.cards {
        if let Err(e) = card.manager.activate(false) {
            tracing::warn!(card = card.name, "re-activating KMS: {e}; resetting");
            let _ = card.manager.device_mut().reset_state();
        }
    }
    for s in &mut u.surfaces {
        s.repaint_all();
        // Another DRM master may have changed the LUT meanwhile (G1).
        if let Some(g) = &mut s.gamma {
            g.state.forget();
        }
    }
    for card in &mut u.cards {
        card.leases.resume();
    }
    let nodes: Vec<DrmNode> = u.cards.iter().map(|c| c.node).collect();
    // Frames in flight when we were paused never flip.
    for o in &mut state.outputs {
        o.redraw = crate::output::Redraw::Idle;
    }
    for node in nodes {
        rescan_card(state, node);
    }
    // Cards that failed, or appeared while the session was away.
    for card in gpu::secondaries(gpu::cards(), "") {
        add_card(state, &card.name);
    }
    state.queue_redraw_all();
}

fn device_added(state: &mut State, device: &mut libinput::Device) {
    configure_device(device, &state.config);
    let leds = state.seat.get_keyboard().map(|k| k.led_state());
    if let Some(leds) = leds
        && device.has_capability(DeviceCapability::Keyboard)
    {
        device.led_update(leds.into());
    }
    if let Imp::Udev(u) = &mut state.backend.imp {
        u.devices.push(device.clone());
    }
    state.input_devices_changed();
}

/// The config's pointer and touchpad settings; settings a device lacks
/// are skipped.
fn configure_device(device: &mut libinput::Device, config: &Config) {
    let profile = |p: AccelProfile| match p {
        AccelProfile::Adaptive => libinput::AccelProfile::Adaptive,
        AccelProfile::Flat => libinput::AccelProfile::Flat,
    };
    if device.config_tap_finger_count() > 0 {
        let t = &config.input.touchpad;
        let _ = device.config_tap_set_enabled(t.tap_to_click);
        let _ = device.config_scroll_set_natural_scroll_enabled(t.natural_scroll);
        let _ = device.config_dwt_set_enabled(t.disable_while_typing);
        let _ = device.config_accel_set_speed(t.accel_speed);
        // Unset ones keep libinput's default (System Settings sets them).
        if let Some(p) = t.accel_profile {
            let _ = device.config_accel_set_profile(profile(p));
        }
        if let Some(v) = t.left_handed {
            let _ = device.config_left_handed_set(v);
        }
        if let Some(v) = t.middle_button_emulation {
            let _ = device.config_middle_emulation_set_enabled(v);
        }
        if let Some(v) = t.tap_and_drag {
            let _ = device.config_tap_set_drag_enabled(v);
        }
        if let Some(v) = t.tap_drag_lock {
            let _ = device.config_tap_set_drag_lock_enabled(v);
        }
        if let Some(v) = t.lmr_tap_button_map {
            let _ = device.config_tap_set_button_map(if v {
                libinput::TapButtonMap::LeftMiddleRight
            } else {
                libinput::TapButtonMap::LeftRightMiddle
            });
        }
        if let Some(m) = t.scroll_method {
            let _ = device.config_scroll_set_method(match m {
                caelum_config::ScrollMethod::NoScroll => libinput::ScrollMethod::NoScroll,
                caelum_config::ScrollMethod::TwoFinger => libinput::ScrollMethod::TwoFinger,
                caelum_config::ScrollMethod::Edge => libinput::ScrollMethod::Edge,
                caelum_config::ScrollMethod::OnButtonDown => libinput::ScrollMethod::OnButtonDown,
            });
        }
        if let Some(m) = t.click_method {
            let _ = device.config_click_set_method(match m {
                caelum_config::ClickMethod::ButtonAreas => libinput::ClickMethod::ButtonAreas,
                caelum_config::ClickMethod::Clickfinger => libinput::ClickMethod::Clickfinger,
            });
        }
        if let Some(v) = t.disable_on_external_mouse {
            let _ = device.config_send_events_set_mode(if v {
                libinput::SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE
            } else {
                libinput::SendEventsMode::ENABLED
            });
        }
    } else if device.has_capability(DeviceCapability::Pointer) {
        let p = &config.input.pointer;
        let _ = device.config_accel_set_speed(p.accel_speed);
        let _ = device.config_accel_set_profile(profile(p.accel_profile));
        let _ = device.config_scroll_set_natural_scroll_enabled(p.natural_scroll);
        let _ = device.config_left_handed_set(p.left_handed);
        let _ = device.config_middle_emulation_set_enabled(p.middle_button_emulation);
        if let Some(v) = p.scroll_on_button_down {
            let _ = device.config_scroll_set_method(if v {
                libinput::ScrollMethod::OnButtonDown
            } else {
                libinput::ScrollMethod::NoScroll
            });
        }
        if let Some(v) = p.scroll_button_lock {
            let _ = device.config_scroll_set_button_lock(if v {
                libinput::ScrollButtonLockState::Enabled
            } else {
                libinput::ScrollButtonLockState::Disabled
            });
        }
    }
}

impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        match &mut self.backend.imp {
            Imp::Udev(u) => u.syncobj.as_mut(),
            Imp::Headless(h) => h.syncobj.as_mut(),
            Imp::Winit(_) => None,
        }
    }
}
smithay::delegate_drm_syncobj!(State);

/// libinput's messages (`client bug: event processing lagging behind by
/// 73ms`, kernel and device bugs) into the compositor's log, timestamped
/// and levelled like its own lines (errors as warnings), instead of
/// libinput's default: untimed `libinput error:` lines on standard error.
/// x86-64 only: there a `va_list` argument is a pointer, passed through
/// to `vsnprintf` as is; elsewhere libinput keeps its own output.
#[cfg(target_arch = "x86_64")]
fn log_libinput(li: &Libinput) {
    use smithay::reexports::input::AsRaw;
    use std::ffi::{CStr, c_char, c_int, c_void};
    type Handler = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void);
    unsafe extern "C" {
        fn libinput_log_set_handler(li: *mut c_void, handler: Option<Handler>);
        fn vsnprintf(buf: *mut c_char, n: usize, fmt: *const c_char, ap: *mut c_void) -> c_int;
    }
    unsafe extern "C" fn handler(
        _: *mut c_void,
        priority: c_int,
        fmt: *const c_char,
        ap: *mut c_void,
    ) {
        let mut buf = [0 as c_char; 512];
        // SAFETY: libinput's format and arguments, into a buffer of the
        // given size that vsnprintf terminates.
        if unsafe { vsnprintf(buf.as_mut_ptr(), buf.len(), fmt, ap) } < 0 {
            return;
        }
        // SAFETY: terminated by vsnprintf above.
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
        let msg = msg.trim_end();
        // LIBINPUT_LOG_PRIORITY_ERROR, _INFO; _DEBUG is never enabled.
        match priority {
            30.. => tracing::warn!(target: "libinput", "{msg}"),
            20.. => tracing::info!(target: "libinput", "{msg}"),
            _ => tracing::debug!(target: "libinput", "{msg}"),
        }
    }
    // SAFETY: the context is valid for the call; the handler outlives it.
    unsafe { libinput_log_set_handler(li.as_raw() as *mut c_void, Some(handler)) }
}

#[cfg(not(target_arch = "x86_64"))]
fn log_libinput(_: &Libinput) {}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::drm::control::from_u32;

    /// MG5: the same CRTC number on two cards; each flip ends its own
    /// card's surface.
    #[test]
    fn flips_route_by_card_and_crtc() {
        let nodes: Vec<DrmNode> = std::fs::read_dir("/dev/dri")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
            .filter_map(|e| DrmNode::from_path(e.path()).ok())
            .collect();
        let [a, b, ..] = nodes[..] else {
            eprintln!("skipped: needs two GPUs");
            return;
        };
        let crtc = |id| from_u32::<crtc::Handle>(id).expect("non-zero id");
        let surfaces = [(a, crtc(51)), (b, crtc(51)), (b, crtc(52))];
        assert_eq!(flip_owner(surfaces, a, crtc(51)), Some(0));
        assert_eq!(flip_owner(surfaces, b, crtc(51)), Some(1));
        assert_eq!(flip_owner(surfaces, b, crtc(52)), Some(2));
        assert_eq!(flip_owner(surfaces, a, crtc(52)), None);
    }

    /// A lost frame crashes only for the primary: a secondary's output is
    /// retired and the primary goes on. KMS routing changes reset either.
    #[test]
    fn only_the_primary_crashes_on_a_lost_frame() {
        let lost = || SwapBuffersError::ContextLost(Box::new(std::io::Error::other("lost")));
        let routing = || {
            let crtc = from_u32::<crtc::Handle>(51).expect("non-zero id");
            SwapBuffersError::ContextLost(Box::new(DrmError::TestFailed(crtc)))
        };
        let inactive = || SwapBuffersError::TemporaryFailure(Box::new(DrmError::DeviceInactive));
        let busy = || SwapBuffersError::TemporaryFailure(Box::new(std::io::Error::other("busy")));
        assert_eq!(classify(&lost(), true), Failure::Crash);
        assert_eq!(classify(&lost(), false), Failure::Retire);
        assert_eq!(classify(&routing(), true), Failure::Reset);
        assert_eq!(classify(&routing(), false), Failure::Reset);
        for primary in [true, false] {
            assert_eq!(classify(&inactive(), primary), Failure::Wait);
            assert_eq!(classify(&busy(), primary), Failure::Retry);
            assert_eq!(
                classify(&SwapBuffersError::AlreadySwapped, primary),
                Failure::Wait
            );
        }
    }

    /// The user's first login: a secondary with free ports only (today's
    /// Intel card) costs no Vulkan call at startup; with a monitor on one
    /// of its ports the same startup drives it on the push path, through
    /// Vulkan. Real cards, real sysfs and Vulkan; no card node is opened.
    #[test]
    fn startup_without_secondary_monitors_makes_no_vulkan_calls() {
        let _vulkan = vkcopy::vulkan_test_lock();
        // SAFETY: plain prctl on this process; a driver abort leaves no core.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        let cards = gpu::cards();
        let nvidia = |c: &gpu::Card| gpu::driver(&c.name).is_some_and(|d| d.contains("nvidia"));
        let primary = cards.iter().find(|c| nvidia(c) && c.render_node.is_some());
        let free = cards
            .iter()
            .find(|c| !nvidia(c) && !c.connectors.is_empty());
        let (Some(primary), Some(free)) = (primary, free) else {
            eprintln!("skipped: needs an NVIDIA card and another card with ports");
            return;
        };
        let render_node = primary
            .render_node
            .as_ref()
            .and_then(|p| DrmNode::from_path(p).ok())
            .expect("the NVIDIA render node");
        let start = |cards: Vec<gpu::Card>| {
            startup_secondaries(cards, &primary.name, |c| {
                plan_secondary(c, true, render_node)
                    .map(|(path, copy)| Some((c.name.clone(), path, copy.is_some())))
            })
        };
        // Every port of the other cards free, as at the login here.
        let unplugged: Vec<gpu::Card> = cards
            .iter()
            .cloned()
            .map(|mut c| {
                if c.name != primary.name {
                    c.connectors.iter_mut().for_each(|(_, up)| *up = false);
                }
                c
            })
            .collect();
        let before = vkcopy::instances_made();
        assert!(start(unplugged.clone()).is_empty());
        assert_eq!(
            vkcopy::instances_made(),
            before,
            "a Vulkan call with no secondary monitor"
        );
        // A monitor on the free card's first port.
        let plugged = unplugged
            .into_iter()
            .map(|mut c| {
                if c.name == free.name {
                    c.connectors[0].1 = true;
                }
                c
            })
            .collect();
        let driven = start(plugged);
        assert_eq!(driven, [(free.name.clone(), multigpu::Path::Push, true)]);
        assert!(
            vkcopy::instances_made() > before,
            "the hook saw the copy engine's instance"
        );
    }

    /// A card whose copy engine is lost is opened again after 1, 2, 4 ...
    /// 32 s, then only on its next event: each loss leaks a device.
    #[test]
    fn lost_copy_engines_back_off() {
        let secs: Vec<Option<u64>> = (0..=7)
            .map(|k| retry_delay(k).map(|d| d.as_secs()))
            .collect();
        assert_eq!(
            secs,
            [
                None,
                Some(1),
                Some(2),
                Some(4),
                Some(8),
                Some(16),
                Some(32),
                None
            ]
        );
    }

    /// Secondaries are lazy: one goes with its last monitor (its master,
    /// swapchains and copy engine with it); the primary stays, and so does
    /// a card whose connectors could not be read.
    #[test]
    fn secondaries_go_with_their_last_monitor() {
        assert!(keep_card(true, Some(0)));
        assert!(!keep_card(false, Some(0)));
        assert!(keep_card(false, Some(1)));
        assert!(keep_card(false, None));
    }

    /// Connector hotplug on the primary rescans it; a card that is not
    /// driven (it failed, or came while the session was away) is tried
    /// again when it changes; only the primary's removal quits.
    #[test]
    fn card_events_route_to_the_right_card() {
        const PRIMARY: libc::dev_t = 0xe203;
        const INTEL: libc::dev_t = 0xe201;
        const AMD: libc::dev_t = 0xe200;
        // The primary and the Intel card are driven; the AMD card is not.
        let driven = |id| match id {
            PRIMARY => Some("card3"),
            INTEL => Some("card1"),
            _ => None,
        };
        let act = |e: UdevEvent| card_action(&e, PRIMARY, driven);
        let changed = |device_id| UdevEvent::Changed { device_id };
        let removed = |device_id| UdevEvent::Removed { device_id };
        let added = |device_id, path: &str| UdevEvent::Added {
            device_id,
            path: path.into(),
        };
        assert_eq!(act(changed(PRIMARY)), CardAction::Rescan("card3"));
        assert_eq!(act(changed(INTEL)), CardAction::Rescan("card1"));
        assert_eq!(act(changed(AMD)), CardAction::Retry(AMD));
        assert_eq!(act(removed(PRIMARY)), CardAction::Quit);
        assert_eq!(act(removed(INTEL)), CardAction::Remove("card1"));
        assert_eq!(act(removed(AMD)), CardAction::Ignore);
        assert_eq!(
            act(added(AMD, "/dev/dri/card0")),
            CardAction::Adopt("card0".into())
        );
        assert_eq!(act(added(INTEL, "/dev/dri/card1")), CardAction::Ignore);
        assert_eq!(act(added(AMD, "/dev/dri/renderD129")), CardAction::Ignore);
    }
}
