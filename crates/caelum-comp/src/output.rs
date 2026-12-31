//! Outputs: creation from the config, wl_output/xdg-output, per-output
//! render state, redraw queueing and what the IPC reports about them.

use std::time::{Duration, Instant};

use crate::frame_clock::{FrameClock, Plan};

use caelum_config::{OutputConfig, Transform as CfgTransform};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{
    RenderElementStates, default_primary_scanout_output_compare,
};
use smithay::delegate_output;
use smithay::desktop::layer_map_for_output;
use smithay::desktop::utils::update_surface_primary_scanout_output;
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_server::backend::GlobalId;
use smithay::utils::{Logical, Point, Rectangle, Transform};
use smithay::wayland::output::OutputHandler;

use crate::state::State;

/// How long a withdrawn global stays bindable (`State::retire_global`).
const RETIRED: Duration = Duration::from_secs(5);

/// CPU time this thread has used, for the frame trace.
fn thread_cpu() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Whether an output needs drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redraw {
    /// Nothing changed since the last frame (K3: no repaint, no wakeup).
    Idle,
    /// A frame starts at `plan.start` (C4: `vblank − r̂`; at once or paced
    /// under tearing).
    Queued(Plan),
    /// A frame is being composed or waits for its page flip; `again` when
    /// something changed meanwhile, so another follows.
    InFlight { plan: Plan, again: bool },
}

/// How a backend's frame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameEnd {
    /// Nothing was committed (no damage, or an error).
    Nothing,
    /// Committed and on screen now: headless at its virtual `vblank`,
    /// winit at an unknown time (`None`).
    Shown { vblank: Option<Duration> },
    /// Committed; the page flip arrives as a vblank event, which the
    /// backend reports with `State::frame_presented`.
    AwaitFlip,
}

/// Everything the compositor keeps per output.
pub struct OutputState {
    pub output: Output,
    pub global: GlobalId,
    pub damage_tracker: OutputDamageTracker,
    pub redraw: Redraw,
    /// The backend timer of the queued frame (headless, udev), so a
    /// tearing frame can replace it.
    pub frame_timer: Option<RegistrationToken>,
    /// The window driving tearing committed while a frame was in flight:
    /// the next frame starts as soon as this one ends.
    pub redraw_now: bool,
    /// When to start frames (C4).
    pub frame_clock: FrameClock,
    /// The last frame's times, and those of all so far (`stats.rs`).
    pub frame: crate::stats::Frame,
    pub stats: crate::stats::Frames,
    /// Off by a DPMS request: no frames until it is turned on.
    pub powered: bool,
    /// Tearing (async page flips) allowed for the frame being drawn, decided
    /// when it began (`tearing.rs`).
    pub tearing: bool,
    /// The connector supports variable refresh.
    pub vrr_capable: bool,
    /// Variable refresh is wanted under the `auto` policy for the frame
    /// being drawn ([`State::adaptive_sync_wanted`]), decided when it began.
    pub adaptive_sync: bool,
    /// The work area last reported over IPC, to notice changes.
    pub reported_work_area: Rectangle<i32, Logical>,
    /// Whether the last frame showed any of the background layer
    /// (`background.rs`); `None` until the first frame.
    pub background_visible: Option<bool>,
}

impl OutputState {
    /// The GPU was done with the frame in flight at `drawn`.
    fn frame_drawn(&mut self, drawn: Option<Duration>) {
        self.frame.drawn = drawn.unwrap_or_default().max(self.frame.composed);
        self.frame_clock
            .drawn(self.frame.drawn.saturating_sub(self.frame.started));
    }
}

impl OutputHandler for State {
    fn output_bound(
        &mut self,
        output: Output,
        wl_output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) {
        self.toplevel_output_bound(&output, &wl_output);
    }
}
delegate_output!(State);

/// Converts the config's transform.
pub fn transform(t: CfgTransform) -> Transform {
    match t {
        CfgTransform::Normal => Transform::Normal,
        CfgTransform::Rotate90 => Transform::_90,
        CfgTransform::Rotate180 => Transform::_180,
        CfgTransform::Rotate270 => Transform::_270,
        CfgTransform::Flipped => Transform::Flipped,
        CfgTransform::Flipped90 => Transform::Flipped90,
        CfgTransform::Flipped180 => Transform::Flipped180,
        CfgTransform::Flipped270 => Transform::Flipped270,
    }
}

/// The mode a config entry asks for, falling back to `fallback`.
pub fn config_mode(cfg: Option<&OutputConfig>, fallback: Mode) -> Mode {
    match cfg.and_then(OutputConfig::parsed_mode) {
        Some((w, h, hz)) => Mode {
            size: (w as i32, h as i32).into(),
            refresh: hz.map_or(fallback.refresh, |m| m as i32),
        },
        None => fallback,
    }
}

/// What a monitor reports about itself, for [`State::add_output`]: an
/// unknown size is 0×0 mm, as the protocol has it.
pub fn physical(
    make: &str,
    model: &str,
    size_mm: Option<(u32, u32)>,
    subpixel: Subpixel,
) -> PhysicalProperties {
    let mm = |v: u32| i32::try_from(v).unwrap_or(0);
    let (w, h) = size_mm.map_or((0, 0), |(w, h)| (mm(w), mm(h)));
    PhysicalProperties {
        size: (w, h).into(),
        subpixel,
        make: make.into(),
        model: model.into(),
    }
}

impl State {
    /// Adds an output: creates its global, applies the config's mode,
    /// scale, transform and position, and maps it into the space.
    /// `physical` is what wl_output, xdg-output and the output devices
    /// report: make, model, size in millimetres (Xwayland's RandR and Qt's
    /// physical DPI come from it) and subpixel layout.
    pub fn add_output(
        &mut self,
        name: &str,
        physical: PhysicalProperties,
        mode: Mode,
        cfg_transform: Option<Transform>,
    ) -> Output {
        let cfg = self.config.output(name).cloned();
        let output = Output::new(name.to_owned(), physical);
        let global = output.create_global::<State>(&self.display_handle);
        let scale = cfg.as_ref().map_or(1.0, |c| c.scale);
        let tf = cfg_transform.unwrap_or_else(|| {
            cfg.as_ref()
                .map_or(Transform::Normal, |c| transform(c.transform))
        });
        // Auto-placed outputs go to the right of the existing ones.
        let position: Point<i32, Logical> = match cfg.as_ref().and_then(|c| c.position) {
            Some([x, y]) => (x, y).into(),
            None => {
                let right = self
                    .space
                    .outputs()
                    .filter_map(|o| self.space.output_geometry(o))
                    .map(|g| g.loc.x + g.size.w)
                    .max()
                    .unwrap_or(0);
                (right, 0).into()
            }
        };
        output.change_current_state(
            Some(mode),
            Some(tf),
            Some(Scale::Fractional(scale)),
            Some(position),
        );
        output.set_preferred(mode);
        self.space.map_output(&output, position);
        let damage_tracker = OutputDamageTracker::from_output(&output);
        let work_area = self.space.output_geometry(&output).unwrap_or_default();
        // One that comes while the screens are off stays off with them
        // (KWin's `applyOutputConfiguration`): some monitors leave and come
        // back when they are put to sleep.
        let powered = !self.protocols.idle.screens_off;
        if !powered {
            let output = output.name();
            tracing::info!(output, "the screens are off: this one stays dark");
        }
        self.outputs.push(OutputState {
            output: output.clone(),
            global,
            damage_tracker,
            redraw: Redraw::Idle,
            frame_timer: None,
            redraw_now: false,
            frame_clock: FrameClock::new(mode.refresh),
            frame: Default::default(),
            stats: Default::default(),
            powered,
            tearing: false,
            vrr_capable: false,
            adaptive_sync: false,
            reported_work_area: work_area,
            background_visible: None,
        });
        self.color_output_added(&output, None);
        self.brightness_output_added(&output);
        self.ipc_outputs_changed();
        self.queue_redraw(&output);
        self.mirrors_update();
        output
    }

    /// Applies a new mode to an output (winit resize, mode change). The
    /// preferred one stays: with another, the list of modes is announced
    /// anew, and KScreen, whose modes are then all gone, cannot go back to
    /// the one before ("Revert" on the Display page).
    pub fn set_output_mode(&mut self, output: &Output, mode: Mode) {
        output.change_current_state(Some(mode), None, None, None);
        if let Some(o) = self.output_state(output) {
            o.frame_clock.set_refresh(mode.refresh);
        }
        layer_map_for_output(output).arrange();
        self.pointer_after_outputs_changed();
        self.ipc_outputs_changed();
        self.queue_redraw(output);
    }

    pub fn output_state(&mut self, output: &Output) -> Option<&mut OutputState> {
        self.outputs.iter_mut().find(|o| &o.output == output)
    }

    /// The output under a point of the global layout, or the first output.
    pub fn output_at(&self, point: Point<f64, Logical>) -> Option<Output> {
        self.space
            .output_under(point)
            .next()
            .or_else(|| self.space.outputs().next())
            .cloned()
    }

    /// The output's area minus panels' exclusive zones and X11 struts, in
    /// global coordinates.
    pub fn work_area(&self, output: &Output) -> Rectangle<i32, Logical> {
        let geo = self.space.output_geometry(output).unwrap_or_default();
        let zone = layer_map_for_output(output).non_exclusive_zone();
        // And X11 docks' struts (`xwayland.rs`).
        self.wm_x11_strut_area(geo, Rectangle::new(geo.loc + zone.loc, zone.size))
    }

    /// `CLOCK_MONOTONIC` now, the clock of vblank timestamps.
    pub fn monotonic_now(&self) -> Duration {
        self.clock.now().into()
    }

    /// Schedules a frame for `output` (K3: only called when something on
    /// it changed) at the frame clock's start time (C4).
    pub fn queue_redraw(&mut self, output: &Output) {
        // Replicas show what their source shows.
        for r in self.mirror_replicas(output) {
            self.queue_redraw_one(&r);
        }
        self.queue_redraw_one(output);
    }

    fn queue_redraw_one(&mut self, output: &Output) {
        self.pointer_stale = true;
        let now = self.monotonic_now();
        let Some(o) = self.outputs.iter_mut().find(|o| &o.output == output) else {
            return;
        };
        if !o.powered {
            return;
        }
        match o.redraw {
            Redraw::Idle => {
                let plan = o.frame_clock.plan(now);
                o.redraw = Redraw::Queued(plan);
                let deadline = Instant::now() + plan.start.saturating_sub(now);
                o.frame_timer = self
                    .backend
                    .schedule_frame(&self.loop_handle, output, deadline);
                self.watch_frames();
            }
            Redraw::Queued(_) | Redraw::InFlight { again: true, .. } => {}
            Redraw::InFlight { plan, again: false } => {
                o.redraw = Redraw::InFlight { plan, again: true }
            }
        }
    }

    /// Under tearing, for a commit of the window driving `output`: a frame
    /// at once (T2), replacing a later queued one; if a frame is in flight,
    /// the next starts as soon as it ends.
    pub fn queue_redraw_now(&mut self, output: &Output) {
        self.pointer_stale = true;
        let now = self.monotonic_now();
        let Some(o) = self.outputs.iter_mut().find(|o| &o.output == output) else {
            return;
        };
        if !o.powered {
            return;
        }
        match o.redraw {
            Redraw::Queued(plan) if plan.start > now => {
                if let Some(timer) = o.frame_timer.take() {
                    self.loop_handle.remove(timer);
                }
                o.redraw = Redraw::Idle;
            }
            Redraw::InFlight { plan, .. } => {
                o.redraw = Redraw::InFlight { plan, again: true };
                o.redraw_now = true;
            }
            _ => {}
        }
        if o.redraw == Redraw::Idle {
            let plan = o.frame_clock.plan_now(now);
            o.redraw = Redraw::Queued(plan);
            o.frame_timer = self
                .backend
                .schedule_frame(&self.loop_handle, output, Instant::now());
            self.watch_frames();
        }
    }

    /// A backend starts composing `output`: the queued plan, or `None` if
    /// no frame was queued (a stale timer). Decides whether this frame may
    /// tear.
    pub fn begin_frame(&mut self, output: &Output) -> Option<Plan> {
        let now = self.monotonic_now();
        if !matches!(self.output_state(output)?.redraw, Redraw::Queued(_)) {
            return None;
        }
        let input = self.protocols.idle.unshown.take();
        let input = input.map(|at| now.saturating_sub(at.elapsed()));
        self.update_tearing(output);
        self.update_adaptive_sync(output);
        let o = self.output_state(output)?;
        let Redraw::Queued(plan) = o.redraw else {
            return None;
        };
        o.redraw = Redraw::InFlight { plan, again: false };
        o.frame_timer = None;
        o.redraw_now = false;
        o.frame_clock.started(now);
        o.frame = crate::stats::Frame {
            input,
            planned: plan.start,
            started: now,
            target: plan.target,
            ..Default::default()
        };
        crate::stats::part("a frame");
        // Effects advance to this frame's vblank (KWin's AnimationClock).
        let refresh = output.current_mode().map_or(60_000, |m| m.refresh);
        self.wm_fx_tick(plan.target, refresh);
        Some(plan)
    }

    /// A backend finished composing `output`, which took `took`.
    pub fn end_frame(&mut self, output: &Output, took: Duration, end: FrameEnd) {
        let Some(o) = self.output_state(output) else {
            return;
        };
        let Redraw::InFlight { plan, .. } = o.redraw else {
            return;
        };
        // `RUST_LOG=frame=trace`: every frame's plan and CPU time.
        tracing::trace!(
            target: "frame",
            output = %output.name(),
            start = plan.start.as_micros() as u64,
            target = plan.target.as_micros() as u64,
            took = took.as_nanos() as u64 / 1000,
            cpu = thread_cpu().as_nanos() as u64 / 1000,
            ?end,
            "end"
        );
        if end != FrameEnd::Nothing {
            o.frame_clock.committed(took, plan.target);
            o.frame.composed = o.frame.started + took;
        }
        match end {
            FrameEnd::AwaitFlip => {}
            FrameEnd::Nothing => {
                o.stats.empty();
                self.frame_done(output);
            }
            FrameEnd::Shown { vblank } => {
                if let Some(at) = vblank {
                    o.frame_clock.presented(at);
                }
                o.frame.drawn = o.frame.composed;
                o.frame.shown = vblank.unwrap_or(o.frame.drawn);
                o.stats.shown(o.frame, None);
                self.frame_done(output);
            }
        }
    }

    /// The page flip of `output`'s frame happened at `at` (monotonic);
    /// `drawn` says when the GPU was done with it, if known.
    pub fn frame_presented(&mut self, output: &Output, at: Duration, drawn: Option<Duration>) {
        let Some(o) = self.output_state(output) else {
            return;
        };
        o.frame_drawn(drawn);
        o.frame.shown = at;
        let grid = !o.frame_clock.vrr();
        o.stats.shown(o.frame, grid.then(|| o.frame_clock.period()));
        if o.frame_clock.presented(at) {
            tracing::debug!(output = %output.name(), r_hat = ?o.frame_clock.r_hat(), "frame missed its vblank");
        }
        self.frame_done(output);
    }

    /// The async (tearing) page flip of `output`'s frame completed: not a
    /// vblank, so the frame clock learns nothing from it.
    pub fn frame_presented_async(&mut self, output: &Output, drawn: Option<Duration>) {
        let Some(o) = self.output_state(output) else {
            return;
        };
        o.frame_drawn(drawn);
        o.frame.shown = o.frame.drawn;
        o.stats.shown(o.frame, None);
        o.frame_clock.presented_async();
        self.frame_done(output);
    }

    /// The frame in flight on `output` ended; queues the next if something
    /// changed meanwhile.
    fn frame_done(&mut self, output: &Output) {
        let Some(o) = self.output_state(output) else {
            return;
        };
        let Redraw::InFlight { again, .. } = o.redraw else {
            return;
        };
        o.redraw = Redraw::Idle;
        if std::mem::take(&mut o.redraw_now) && o.tearing {
            self.queue_redraw_now(output);
        } else if again {
            self.queue_redraw(output);
        }
    }

    /// DPMS hook: turns `output` off (no frames, display blank) or on.
    /// While off its clients get frame callbacks from the 1 Hz keepalive only.
    pub fn set_output_power(&mut self, output: &Output, on: bool) {
        let Some(o) = self.output_state(output) else {
            return;
        };
        if o.powered == on {
            return;
        }
        o.powered = on;
        if !on {
            o.redraw = Redraw::Idle;
            self.background_set(output, false);
        }
        self.backend.set_power(output, on);
        if on {
            self.queue_redraw(output);
        } else {
            self.lock_output_blank(output);
        }
    }

    pub fn output_powered(&self, output: &Output) -> bool {
        self.outputs
            .iter()
            .find(|o| &o.output == output)
            .is_some_and(|o| o.powered)
    }

    /// Removes an unplugged output: its global, its place in the layout,
    /// and its layer surfaces (closed). Windows that were on it move to the
    /// outputs left (`wm::rearrange`, from `ipc_outputs_changed`).
    pub fn remove_output(&mut self, output: &Output) {
        self.space.unmap_output(output);
        if let Some(i) = self.outputs.iter().position(|o| &o.output == output) {
            let o = self.outputs.remove(i);
            self.retire_global(o.global);
        }
        let layers: Vec<_> = layer_map_for_output(output).layers().cloned().collect();
        for l in layers {
            l.layer_surface().send_close();
        }
        // One turned off lives on in `outputs_off`: a window it was the
        // primary output of would wait for its frames for good.
        let nothing = RenderElementStates::default();
        for w in self.all_windows() {
            w.with_surfaces(|surface, data| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    data,
                    &nothing,
                    default_primary_scanout_output_compare,
                );
            });
        }
        self.lock_output_blank(output);
        self.gamma_fail(output);
        self.color_output_removed(output);
        self.brightness_output_removed(output);
        self.pointer_after_outputs_changed();
        self.ipc_outputs_changed();
        self.queue_redraw_all();
        self.mirrors_update();
    }

    /// Withdraws a global. Clients are told at once; one that saw it
    /// announced and has not read further may still bind it for
    /// [`RETIRED`]: binding a global that is gone is a protocol error,
    /// which ends the app.
    pub fn retire_global(&self, global: GlobalId) {
        self.display_handle.disable_global::<State>(global.clone());
        let gone = global.clone();
        let removed =
            self.loop_handle
                .insert_source(Timer::from_duration(RETIRED), move |_, _, state| {
                    state.display_handle.remove_global::<State>(gone.clone());
                    TimeoutAction::Drop
                });
        if let Err(e) = removed {
            tracing::warn!("removing a global: {}", e.error);
        }
    }

    /// Tearing hook: whether frames of `output` may use async page flips
    /// from now on (`tearing.rs` decides at each frame's start).
    pub fn set_output_tearing(&mut self, output: &Output, allowed: bool) {
        if let Some(o) = self.output_state(output) {
            o.tearing = allowed;
            o.frame_clock.set_tearing(allowed);
        }
    }

    pub fn queue_redraw_all(&mut self) {
        let outputs: Vec<Output> = self.outputs.iter().map(|o| o.output.clone()).collect();
        for o in &outputs {
            self.queue_redraw(o);
        }
    }

    /// Notices work-area changes (panels' exclusive zones) and reports them.
    pub fn check_work_areas(&mut self) {
        let mut changed = false;
        for i in 0..self.outputs.len() {
            let wa = self.work_area(&self.outputs[i].output);
            if wa != self.outputs[i].reported_work_area {
                self.outputs[i].reported_work_area = wa;
                changed = true;
            }
        }
        if changed {
            self.ipc_outputs_changed();
        }
    }

    /// What the IPC reports about every output in the layout (not the
    /// replicas, `mirror.rs`).
    pub fn output_infos(&self) -> Vec<caelum_ipc::OutputInfo> {
        let order = self.output_order();
        self.outputs
            .iter()
            .filter_map(|o| {
                let out = &o.output;
                let geo = self.space.output_geometry(out)?;
                let wa = self.work_area(out);
                let props = out.physical_properties();
                let to_mode = |m: Mode, preferred: bool| caelum_ipc::Mode {
                    width: m.size.w as u32,
                    height: m.size.h as u32,
                    refresh_mhz: m.refresh as u32,
                    preferred,
                };
                let pref = out.preferred_mode();
                let modes = out
                    .modes()
                    .into_iter()
                    .map(|m| to_mode(m, Some(m) == pref))
                    .collect();
                let rect = |r: Rectangle<i32, Logical>| caelum_ipc::Rect {
                    x: r.loc.x,
                    y: r.loc.y,
                    w: r.size.w,
                    h: r.size.h,
                };
                Some(caelum_ipc::OutputInfo {
                    name: out.name(),
                    make: props.make,
                    model: props.model,
                    enabled: true,
                    logical: rect(geo),
                    work_area: rect(wa),
                    mode: out
                        .current_mode()
                        .map(|m| to_mode(m, Some(m) == pref))
                        .unwrap_or_default(),
                    modes,
                    scale: out.current_scale().fractional_scale(),
                    vrr_capable: o.vrr_capable,
                    vrr: self
                        .config
                        .output(&out.name())
                        .map(|c| c.vrr)
                        .unwrap_or_default(),
                    priority: order
                        .iter()
                        .position(|x| x == out)
                        .map_or(0, |i| i as u32 + 1),
                })
            })
            .collect()
    }
}
