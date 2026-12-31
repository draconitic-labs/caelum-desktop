//! Headless backend: renders offscreen on a GPU render node.
//!
//! The render node (no DRM master, so it runs beside the live session) is
//! wrapped in a GBM device, an EGL display on the GBM platform and a GLES
//! renderer. Each output renders into a swapchain of GBM-allocated dmabufs,
//! the allocation and EGL-import path DRM scanout uses, so this backend also
//! tests NVIDIA's GBM/EGL path. Outputs come from the config (name, mode);
//! frames run on a virtual vblank grid at the configured refresh rate.
//! linux-drm-syncobj is offered as on DRM, so clients take the path they
//! take in a session (NVIDIA's EGL arms explicit sync when it exists).

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::time::{Duration, Instant};

use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{RenderElement, RenderElementStates};
use smithay::backend::renderer::{Color32F, ExportMem, Offscreen};

use caelum_config::Config;
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufAllocator};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Buffer, Fourcc, Modifier, Swapchain};
use smithay::backend::drm::{DrmDeviceFd, DrmNode, NodeType};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::Bind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::output::{Mode, Output, Subpixel};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::utils::{Buffer as BufferCoords, DeviceFd, Rectangle};
use smithay::wayland::drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd};
use smithay::wayland::presentation::Refresh;

use crate::BackendKind;
use crate::backend::gamma::{GammaState, Table};
use crate::backend::{Imp, gpu};
use crate::output::{FrameEnd, config_mode};
use crate::protocols::capture::{Mirror, fill_from_buffer};
use crate::render::{clear_color, output_elements_counted, post_render};
use crate::state::State;

type Chain = Swapchain<DmabufAllocator<GbmAllocator<DeviceFd>>>;

/// Entries per ramp of the virtual gamma LUT (the size of DP-3's
/// `GAMMA_LUT` on the RTX 5060 Ti), so gamma clients run in tests.
pub const GAMMA_SIZE: u32 = 1024;

pub struct Headless {
    pub renderer: GlesRenderer,
    pub node: DrmNode,
    gbm: GbmDevice<DeviceFd>,
    /// linux-drm-syncobj on the render node (`init_outputs`).
    pub syncobj: Option<DrmSyncobjState>,
    chains: Vec<(Output, Chain)>,
    /// Each output's virtual LUT: tables are "committed" at frame starts
    /// through the same `GammaState` as on DRM, and logged.
    gamma: Vec<(Output, GammaState)>,
    /// Each output's frame that waits for its virtual vblank.
    flying: Vec<(Output, Flying)>,
}

/// A frame between its commit and the vblank that shows it.
struct Flying {
    started: Duration,
    composed: Duration,
    fence: Option<OwnedFd>,
    feedback: Option<OutputPresentationFeedback>,
}

impl Headless {
    pub fn new(render_node: Option<&Path>, config: &Config) -> Result<Headless, String> {
        let path = match render_node {
            Some(p) => p.to_path_buf(),
            None => {
                let card = gpu::pick(config).ok_or("no GPU with a render node found")?;
                tracing::info!(card = card.name, connectors = ?card.connectors, "headless GPU");
                card.render_node
                    .ok_or_else(|| format!("{} has no render node", card.name))?
            }
        };
        // `stat` only: a primary node (card*) is refused before it is opened.
        let node = DrmNode::from_path(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if node.ty() != NodeType::Render {
            return Err(format!(
                "{} is not a render node (renderD*); headless never opens a card's primary node",
                path.display()
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // A plain fd: Smithay's `DrmDeviceFd` would try `SET_MASTER`.
        let fd = DeviceFd::from(OwnedFd::from(file));
        let gbm = GbmDevice::new(fd).map_err(|e| format!("GBM on {}: {e}", path.display()))?;
        // SAFETY: the GBM device outlives the display (both live in `Headless`, the display inside the renderer).
        let display = unsafe { EGLDisplay::new(gbm.clone()) }
            .map_err(|e| format!("EGL on {}: {e}", path.display()))?;
        let context = EGLContext::new(&display).map_err(|e| format!("EGL context: {e}"))?;
        super::shaders::prepare(BackendKind::Headless, &path);
        // SAFETY: the context is fresh, unshared and not current on any other thread.
        let renderer =
            unsafe { super::gles_renderer(context) }.map_err(|e| format!("GLES renderer: {e}"))?;
        tracing::info!(node = %path.display(), "headless renderer ready");
        Ok(Headless {
            renderer,
            node,
            gbm,
            syncobj: None,
            chains: Vec::new(),
            gamma: Vec::new(),
            flying: Vec::new(),
        })
    }

    pub fn gamma_size(&self, output: &Output) -> u32 {
        if self.gamma.iter().any(|(o, _)| o == output) {
            GAMMA_SIZE
        } else {
            0
        }
    }

    pub fn set_gamma(&mut self, output: &Output, table: Option<Table>) -> bool {
        self.gamma
            .iter_mut()
            .find(|(o, _)| o == output)
            .is_some_and(|(_, g)| g.set(table))
    }

    /// Turns `output` off: its swapchain and LUT go.
    pub fn output_off(&mut self, output: &Output) {
        self.chains.retain(|(o, _)| o != output);
        self.gamma.retain(|(o, _)| o != output);
        self.flying.retain(|(o, _)| o != output);
    }

    /// Switches `output` to one of its modes (a custom mode, say): a new
    /// swapchain of that size; its LUT stays.
    pub fn set_mode(&mut self, output: &Output, mode: Mode) -> Result<(), String> {
        if !output.modes().contains(&mode) {
            return Err(format!("{} has no such mode", output.name()));
        }
        let chain = self.chain(mode);
        match self.chains.iter_mut().find(|(o, _)| o == output) {
            Some((_, c)) => *c = chain,
            None => return Err("output not lit".into()),
        }
        Ok(())
    }

    fn add_chain(&mut self, output: &Output, mode: Mode) {
        let chain = self.chain(mode);
        self.chains.push((output.clone(), chain));
        self.gamma.push((output.clone(), GammaState::bypassed()));
    }

    /// A dmabuf swapchain for an output: XRGB8888 (ARGB8888 as fallback)
    /// with the modifiers the renderer can render to.
    fn chain(&self, mode: Mode) -> Chain {
        let render = self.renderer.egl_context().dmabuf_render_formats().clone();
        let (fourcc, modifiers) = [Fourcc::Xrgb8888, Fourcc::Argb8888]
            .into_iter()
            .map(|f| {
                (
                    f,
                    render
                        .iter()
                        .filter(|fmt| fmt.code == f)
                        .map(|fmt| fmt.modifier)
                        .collect::<Vec<_>>(),
                )
            })
            .find(|(_, m)| !m.is_empty())
            .unwrap_or((Fourcc::Xrgb8888, vec![Modifier::Invalid]));
        let alloc = DmabufAllocator(GbmAllocator::new(
            self.gbm.clone(),
            GbmBufferFlags::RENDERING,
        ));
        Swapchain::new(
            alloc,
            mode.size.w as u32,
            mode.size.h as u32,
            fourcc,
            modifiers,
        )
    }
}

/// The mode of an output the config gives none: 1920x1080@60.
fn fallback() -> Mode {
    Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    }
}

/// One output per enabled `[[output]]` in the config (name and mode kept),
/// or `HEADLESS-1` at 1920x1080@60 without any. A disabled one is known
/// but kept off, as a connected monitor the config turns off.
pub fn init_outputs(state: &mut State) -> Result<(), String> {
    // Timelines are imported on the render node, as udev.rs imports them on
    // the primary card. `DrmDeviceFd` asks for DRM master, which the kernel
    // refuses on a render node before the ioctl runs (render clients may
    // only use `DRM_RENDER_ALLOW` ioctls); Smithay logs the refusal.
    if let Imp::Headless(h) = &mut state.backend.imp {
        let fd = DrmDeviceFd::new((*h.gbm).clone());
        if supports_syncobj_eventfd(&fd) {
            h.syncobj = Some(DrmSyncobjState::new::<State>(&state.display_handle, fd));
        }
    }
    let mut wanted: Vec<String> = Vec::new();
    for o in state.config.outputs.clone() {
        if o.name.is_empty() {
            continue;
        }
        if o.enabled {
            wanted.push(o.name);
        } else {
            let size = super::edid::parse(&edid(&o.name)).and_then(|e| e.size_mm);
            let output = Output::new(
                o.name.clone(),
                crate::output::physical("Caelum", "Headless", size, Subpixel::Unknown),
            );
            let mode = config_mode(Some(&o), fallback());
            output.add_mode(mode);
            output.set_preferred(mode);
            let position = o.position.map(|[x, y]| (x, y).into());
            output.change_current_state(Some(mode), None, None, position);
            crate::custom_modes::sync(&output, Some(&o));
            state.output_off_add(output);
        }
    }
    if wanted.is_empty() && state.outputs_off.is_empty() {
        wanted.push("HEADLESS-1".into());
    }
    for name in wanted {
        light_named(state, &name)?;
    }
    Ok(())
}

/// The EDID a headless output reports: version 1.4, manufacturer `CAE`,
/// a serial from its name (FNV-1a), its name as the monitor name, a size
/// of 53×30 cm, and no colour data; so a brightness device (a DDC/CI
/// stand-in, the tests') can find it.
pub fn edid(name: &str) -> Vec<u8> {
    let mut e = vec![0u8; 128];
    e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    e[8..10].copy_from_slice(&((3u16 << 10) | (1 << 5) | 5).to_be_bytes());
    let serial = name
        .bytes()
        .fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    e[12..16].copy_from_slice(&serial.to_le_bytes());
    e[17] = 36;
    e[18..21].copy_from_slice(&[1, 4, 0x80]);
    // 53×30 cm, a 24-inch 16:9 monitor.
    e[21..23].copy_from_slice(&[53, 30]);
    e[23] = 120;
    e[38..54].fill(1);
    e[54..59].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
    let mut text = [0x20u8; 13];
    let n = name.len().min(13);
    text[..n].copy_from_slice(&name.as_bytes()[..n]);
    if n < 13 {
        text[n] = 0x0a;
    }
    e[59..72].copy_from_slice(&text);
    for d in [72, 90, 108] {
        e[d + 3] = 0x10;
    }
    let sum = e[..127].iter().fold(0u8, |s, &b| s.wrapping_add(b));
    e[127] = sum.wrapping_neg();
    e
}

/// Lights output `name` at its configured mode.
pub fn light_named(state: &mut State, name: &str) -> Result<Output, String> {
    let mode = config_mode(state.config.output(name), fallback());
    let size = super::edid::parse(&edid(name)).and_then(|e| e.size_mm);
    let physical = crate::output::physical("Caelum", "Headless", size, Subpixel::Unknown);
    let output = state.add_output(name, physical, mode, None);
    crate::custom_modes::sync(&output, state.config.output(name));
    if let Imp::Headless(h) = &mut state.backend.imp {
        h.add_chain(&output, mode);
    }
    // Brightness devices find their monitor by its EDID.
    output
        .user_data()
        .insert_if_missing(|| crate::protocols::external_brightness::RawEdid(edid(name)));
    state.brightness_output_added(&output);
    state.gamma_reapply(&output);
    tracing::info!(
        output = name,
        w = mode.size.w,
        h = mode.size.h,
        mhz = mode.refresh,
        "headless output"
    );
    Ok(output)
}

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

/// Renders one frame of `output` into its next swapchain buffer.
fn render(state: &mut State, output: &Output) {
    let Some(plan) = state.begin_frame(output) else {
        return;
    };
    commit_gamma(state, output);
    let began = state.monotonic_now();
    let started = Instant::now();
    let clear = clear_color(&state.config);
    let mut mirrors = state.capture_composed_take(output);
    let result = compose(state, output, clear, &mut mirrors);
    state.capture_composed_return(mirrors);
    let took = started.elapsed();
    // On screen at the virtual vblank it aimed at; a tearing frame as soon
    // as it is composed, like an async flip.
    let tearing = state
        .outputs
        .iter()
        .any(|o| &o.output == output && o.tearing);
    let end = match result {
        Some((states, sync)) => {
            post_render(state, output, &states);
            state.protocols_frame_rendered(output, &states);
            match sync {
                Some(_) if tearing => {
                    let at = state.monotonic_now();
                    state.protocols_frame_presented(output, &states, Some(at));
                    FrameEnd::Shown { vblank: None }
                }
                Some(sync) => {
                    let feedback = state.frame_feedback(output, &states);
                    let flying = Flying {
                        started: began,
                        composed: began + took,
                        fence: sync.export(),
                        feedback,
                    };
                    fly(state, output, flying, plan.target);
                    FrameEnd::AwaitFlip
                }
                None => FrameEnd::Nothing,
            }
        }
        None => FrameEnd::Nothing,
    };
    state.end_frame(output, took, end);
}

/// Waits with a committed frame for the vblank at `vblank`.
fn fly(state: &mut State, output: &Output, flying: Flying, vblank: Duration) {
    if let Imp::Headless(h) = &mut state.backend.imp {
        h.flying.retain(|(o, _)| o != output);
        h.flying.push((output.clone(), flying));
    }
    vblank_timer(state, output, vblank);
}

fn vblank_timer(state: &mut State, output: &Output, vblank: Duration) {
    let wait = vblank.saturating_sub(state.monotonic_now());
    let output = output.clone();
    let res = state
        .loop_handle
        .insert_source(Timer::from_duration(wait), move |_, _, state| {
            flip(state, &output, vblank);
            TimeoutAction::Drop
        });
    if let Err(e) = res {
        tracing::warn!("vblank timer: {e}");
    }
}

/// The virtual vblank at `vblank`: shows the frame that waits, if the GPU
/// was done with it by then, as a display does; else it waits for the next.
fn flip(state: &mut State, output: &Output, vblank: Duration) {
    let Imp::Headless(h) = &mut state.backend.imp else {
        return;
    };
    let Some(i) = h.flying.iter().position(|(o, _)| o == output) else {
        return;
    };
    let f = &h.flying[i].1;
    let done = match &f.fence {
        Some(fence) => super::fence::signalled_at(fence),
        None => Some(f.composed),
    };
    let period = output.current_mode().map_or(Duration::ZERO, |m| {
        Duration::from_nanos(1_000_000_000_000 / m.refresh.max(1) as u64)
    });
    let ready = done.map(|d| d.max(f.composed)).filter(|&d| d <= vblank);
    if ready.is_none() {
        return vblank_timer(state, output, vblank + period);
    }
    let (_, f) = h.flying.swap_remove(i);
    #[cfg(debug_assertions)]
    if crate::watchdog::fault::frame_end() {
        return;
    }
    tracing::trace!(
        target: "frame",
        start = f.started.as_micros() as u64,
        composed = f.composed.as_micros() as u64,
        done = done.map_or(0, |d| d.as_micros() as u64),
        at = vblank.as_micros() as u64,
        "flip"
    );
    if let Some(mut feedback) = f.feedback {
        let seq = state.protocols.frame_seq;
        feedback.presented::<_, smithay::utils::Monotonic>(
            vblank,
            Refresh::fixed(period),
            seq,
            wp_presentation_feedback::Kind::Vsync,
        );
    }
    state.frame_presented(output, vblank, done);
}

/// The virtual LUT's frame start: a due table is committed, as on DRM,
/// and logged so tests can see what the display would show.
fn commit_gamma(state: &mut State, output: &Output) {
    let Imp::Headless(h) = &mut state.backend.imp else {
        return;
    };
    let Some((_, g)) = h.gamma.iter_mut().find(|(o, _)| o == output) else {
        return;
    };
    let Some(table) = g.due() else {
        return;
    };
    g.committed();
    match table {
        Some(t) => {
            let n = t.len() / 3;
            tracing::info!(
                output = output.name(),
                red = t[n - 1],
                green = t[2 * n - 1],
                blue = t[3 * n - 1],
                sum = t.iter().map(|&v| u64::from(v)).sum::<u64>(),
                "gamma committed (virtual LUT)"
            );
        }
        None => tracing::info!(
            output = output.name(),
            "gamma committed: bypass (virtual LUT)"
        ),
    }
}

/// Renders `output` into its next swapchain buffer: the element states
/// and, if anything was damaged, the GPU's fence. Then fills `mirrors`
/// from it.
fn compose(
    state: &mut State,
    output: &Output,
    clear: Color32F,
    mirrors: &mut [Mirror],
) -> Option<(RenderElementStates, Option<SyncPoint>)> {
    let parts = state.scene_parts();
    let Imp::Headless(h) = &mut parts.backend.imp else {
        return None;
    };
    let o = parts.outputs.iter_mut().find(|o| &o.output == output)?;
    let (_, chain) = h.chains.iter_mut().find(|(out, _)| out == output)?;
    let (elements, extras) =
        output_elements_counted(&mut h.renderer, &parts.scene, parts.cursor, output, true);
    let color = &parts.scene.protocols.color;
    let elements = crate::protocols::blur::manage(
        &mut h.renderer,
        &parts.scene,
        output,
        Some(output),
        elements,
        clear,
    );
    let elements = crate::wm::turn::manage(
        &mut h.renderer,
        &parts.scene,
        output,
        elements,
        extras,
        clear,
    );
    let clear = color.clear_color(Some(output), clear);
    let slot = match chain.acquire() {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            tracing::warn!("headless swapchain exhausted");
            return None;
        }
        Err(e) => {
            tracing::warn!("headless buffer allocation: {e}");
            return None;
        }
    };
    let mut dmabuf = (*slot).clone();
    let mut fb = match h.renderer.bind(&mut dmabuf) {
        Ok(fb) => fb,
        Err(e) => {
            tracing::warn!("binding headless buffer: {e}");
            return None;
        }
    };
    match o.damage_tracker.render_output(
        &mut h.renderer,
        &mut fb,
        slot.age() as usize,
        &elements,
        clear,
    ) {
        Ok(res) => {
            let damaged = res.damage.is_some();
            tracing::trace!(
                target: "frame",
                elements = elements.len(),
                rects = res.damage.map_or(0, |d| d.len()),
                area = res.damage.map_or(0, |d| d.iter().map(|r| r.size.w * r.size.h).sum::<i32>()),
                "drawn"
            );
            drop(fb);
            if tracing::enabled!(target: "whole_frame", tracing::Level::TRACE) {
                match stale_pixels(&mut h.renderer, &mut dmabuf, output, &elements, clear) {
                    Ok(None) => tracing::trace!(target: "whole_frame", "same"),
                    Ok(Some((pixels, most, area))) => {
                        tracing::warn!(target: "whole_frame", pixels, most, ?area, "stale pixels")
                    }
                    Err(e) => tracing::warn!(target: "whole_frame", "not checked: {e}"),
                }
            }
            fill_from_buffer(&mut h.renderer, &mut dmabuf, &elements, extras, mirrors);
            chain.submitted(&slot);
            Some((res.states, damaged.then_some(res.sync)))
        }
        Err(e) => {
            tracing::warn!("headless render: {e:?}");
            None
        }
    }
}

/// Pixels that differ, by how much at most, and the area they lie in.
type Stale = (usize, u8, Rectangle<i32, BufferCoords>);

/// What of a composed frame differs from the same elements drawn from
/// scratch (damage tracking left it out by mistake): how many pixels, by how
/// much at most and where. `RUST_LOG=whole_frame=trace` checks every frame,
/// for tests. A difference of 1 is rounding: a scaled texture is drawn in
/// one piece per damage rectangle.
fn stale_pixels(
    renderer: &mut GlesRenderer,
    frame: &mut Dmabuf,
    output: &Output,
    elements: &[impl RenderElement<GlesRenderer>],
    clear: Color32F,
) -> Result<Option<Stale>, String> {
    let e = |e: smithay::backend::renderer::gles::GlesError| e.to_string();
    let (size, code) = (frame.size(), frame.format().code);
    let area = Rectangle::from_size(size);
    let mut texture: GlesTexture = renderer.create_buffer(code, size).map_err(e)?;
    let mut whole = renderer.bind(&mut texture).map_err(e)?;
    OutputDamageTracker::from_output(output)
        .render_output(renderer, &mut whole, 0, elements, clear)
        .map_err(|e| format!("{e:?}"))?;
    let want = renderer
        .copy_framebuffer(&whole, area, Fourcc::Abgr8888)
        .map_err(e)?;
    let fb = renderer.bind(frame).map_err(e)?;
    let have = renderer
        .copy_framebuffer(&fb, area, Fourcc::Abgr8888)
        .map_err(e)?;
    let want = renderer.map_texture(&want).map_err(e)?.to_vec();
    let have = renderer.map_texture(&have).map_err(e)?;
    let mut found: Option<Stale> = None;
    for (i, (a, b)) in want.chunks_exact(4).zip(have.chunks_exact(4)).enumerate() {
        // Alpha is not shown.
        let off = (0..3).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0);
        if off > 0 {
            let i = i as i32;
            let at = Rectangle::new((i % size.w, i / size.w).into(), (1, 1).into());
            let (n, most, area) = found.unwrap_or((0, 0, at));
            found = Some((n + 1, most.max(off), area.merge(at)));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edids_are_valid_and_tell_outputs_apart() {
        let e = edid("TEST-1");
        assert_eq!(e.len(), 128);
        assert_eq!(e.iter().fold(0u8, |s, &b| s.wrapping_add(b)), 0, "checksum");
        assert_eq!(&e[..8], &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        // "CAE" in five-bit letters.
        assert_eq!(&e[8..10], &[0x0c, 0x25]);
        assert_eq!(&e[59..66], b"TEST-1\n");
        // FNV-1a of "TEST-1".
        let fnv = b"TEST-1".iter().fold(2_166_136_261u32, |h, &b| (h ^ u32::from(b)).wrapping_mul(16_777_619));
        assert_eq!(&e[12..16], &fnv.to_le_bytes());
        assert_ne!(edid("TEST-1")[12..16], edid("TEST-2")[12..16]);
        // A long name is cut at 13 bytes, without a line feed.
        assert_eq!(&edid("A-VERY-LONG-NAME")[59..72], b"A-VERY-LONG-N");
        // No chromaticity: the colour pipeline keeps sRGB.
        assert!(e[25..35].iter().all(|&b| b == 0));
        // A physical size, so wl_output and Xwayland report one.
        assert_eq!(
            crate::backend::edid::parse(&e).and_then(|e| e.size_mm),
            Some((530, 300))
        );
    }

    /// NVIDIA's driver keeps memory for every fence made, so textures get
    /// none (`backend::gles_renderer`); a texture written between two draws
    /// must still show each time what was written before that draw.
    #[test]
    fn textures_need_no_fences() {
        use smithay::backend::renderer::gles::{Capability, GlesTexture};
        use smithay::backend::renderer::{
            Bind, Color32F, ExportMem, Frame, ImportMem, Offscreen, Renderer,
        };
        use smithay::utils::{Buffer, Physical, Rectangle, Size, Transform};

        let Ok(mut h) = Headless::new(None, &Config::default()) else {
            eprintln!("no GPU: skipped");
            return;
        };
        let r = &mut h.renderer;
        assert!(!r.capabilities().contains(&Capability::Fencing));

        const N: i32 = 256;
        let buffer = Rectangle::<i32, Buffer>::from_size((N, N).into());
        let screen = Rectangle::<i32, Physical>::from_size((N, N).into());
        let solid = |v: u8| vec![v; (N * N * 4) as usize];
        let tex = r
            .import_memory(&solid(0xff), Fourcc::Abgr8888, buffer.size, false)
            .unwrap();
        for v in [0x20u8, 0x90, 0xe0] {
            r.update_memory(&tex, &solid(v), buffer).unwrap();
            let mut target: GlesTexture = r.create_buffer(Fourcc::Abgr8888, buffer.size).unwrap();
            let mut fb = r.bind(&mut target).unwrap();
            let size: Size<i32, Physical> = screen.size;
            let mut frame = r.render(&mut fb, size, Transform::Normal).unwrap();
            frame.clear(Color32F::TRANSPARENT, &[screen]).unwrap();
            frame
                .render_texture_from_to(
                    &tex,
                    buffer.to_f64(),
                    screen,
                    &[screen],
                    &[screen],
                    Transform::Normal,
                    1.0,
                    None,
                    &[],
                )
                .unwrap();
            let _ = frame.finish().unwrap();
            drop(fb);
            // Written again right after the draw: the draw keeps `v`.
            r.update_memory(&tex, &solid(!v), buffer).unwrap();
            let fb = r.bind(&mut target).unwrap();
            let map = r.copy_framebuffer(&fb, buffer, Fourcc::Abgr8888).unwrap();
            let px = r.map_texture(&map).unwrap();
            assert!(
                px.iter().all(|&p| p == v),
                "drew something other than {v:#x}"
            );
        }
    }
}
