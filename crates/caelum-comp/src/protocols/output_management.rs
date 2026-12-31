//! Output configuration: wlr-output-management (wlr-randr, kanshi,
//! wdisplays) and `Request::ConfigureOutput` (the shell's display
//! settings), both through [`State::output_change_apply`].
//!
//! Mode, position, transform, scale and the VRR policy change at runtime;
//! the in-memory config follows, so a monitor that is re-plugged comes
//! back the same way and `outputs` reports agree. Turning outputs on or off
//! goes through `output_toggle.rs` for `Request::ConfigureOutput` and the
//! Display page; here a configuration that disables a head still fails.
//! Heads report changes after the dispatch, once per batch.

use std::sync::Mutex;

use caelum_config::{OutputConfig, Transform as CfgTransform, Vrr};
use smithay::desktop::layer_map_for_output;
use smithay::output::{Mode, Output, Scale};
use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_output::Transform;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use smithay::utils::{Logical, Point};
use smithay::wayland::compositor::send_surface_state;
use smithay::wayland::fractional_scale::with_fractional_scale;

use crate::state::State;

/// One requested change of an output; `None` keeps the property.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutputChange {
    pub mode: Option<Mode>,
    pub position: Option<Point<i32, Logical>>,
    pub transform: Option<Transform>,
    pub scale: Option<f64>,
    pub vrr: Option<Vrr>,
}

/// What a head last reported to its client.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    modes: Vec<Mode>,
    preferred: Option<Mode>,
    current: Option<Mode>,
    position: Point<i32, Logical>,
    transform: Transform,
    scale: f64,
    vrr: Option<bool>,
}

struct Head {
    output: Output,
    resource: ZwlrOutputHeadV1,
    modes: Vec<(ZwlrOutputModeV1, Mode)>,
    shown: Option<Shown>,
}

struct Manager {
    resource: ZwlrOutputManagerV1,
    heads: Vec<Head>,
    /// Bound but not told the heads yet.
    fresh: bool,
}

#[derive(Default)]
pub struct OutputManagement {
    managers: Vec<Manager>,
    serial: u32,
    dirty: bool,
}

impl std::fmt::Debug for OutputManagement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputManagement")
            .field("managers", &self.managers.len())
            .field("serial", &self.serial)
            .finish()
    }
}

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, ZwlrOutputManagerV1, _>(4, ());
}

fn cfg_transform(t: Transform) -> CfgTransform {
    match t {
        Transform::_90 => CfgTransform::Rotate90,
        Transform::_180 => CfgTransform::Rotate180,
        Transform::_270 => CfgTransform::Rotate270,
        Transform::Flipped => CfgTransform::Flipped,
        Transform::Flipped90 => CfgTransform::Flipped90,
        Transform::Flipped180 => CfgTransform::Flipped180,
        Transform::Flipped270 => CfgTransform::Flipped270,
        _ => CfgTransform::Normal,
    }
}

impl State {
    fn output_by_name(&self, name: &str) -> Option<Output> {
        self.outputs
            .iter()
            .map(|o| o.output.clone())
            .find(|o| o.name() == name)
    }

    /// Checks a change without applying it (`test`, and before `apply`).
    pub fn output_change_check(&self, output: &Output, ch: &OutputChange) -> Result<(), String> {
        if let Some(m) = ch.mode
            && !output.modes().contains(&m)
            && output.current_mode() != Some(m)
        {
            return Err(format!(
                "{} has no mode {}x{}@{}",
                output.name(),
                m.size.w,
                m.size.h,
                m.refresh
            ));
        }
        if let Some(s) = ch.scale
            && !(0.25..=8.0).contains(&s)
        {
            return Err(format!("scale {s} is out of range"));
        }
        if ch.vrr == Some(Vrr::On)
            && !self
                .outputs
                .iter()
                .any(|o| &o.output == output && o.vrr_capable)
        {
            return Err(format!("{} has no variable refresh", output.name()));
        }
        Ok(())
    }

    /// Applies a change to `output`: backend first (mode, VRR), then the
    /// layout, the surfaces' preferred scale, and the in-memory config.
    pub fn output_change_apply(
        &mut self,
        output: &Output,
        ch: &OutputChange,
    ) -> Result<(), String> {
        self.output_change_check(output, ch)?;
        // `screentransform` keeps the frame before the turn.
        if let Some(t) = ch.transform {
            self.turn_start(output, t.into());
        }
        if let Some(m) = ch.mode
            && output.current_mode() != Some(m)
        {
            self.backend.set_output_mode(output, m)?;
            self.set_output_mode(output, m);
        }
        if let Some(v) = ch.vrr {
            let on = self.backend.set_output_vrr(output, v)?;
            if let Some(o) = self.output_state(output) {
                o.frame_clock.set_vrr(on);
            }
        }
        let scale_changed = ch
            .scale
            .is_some_and(|s| s != output.current_scale().fractional_scale());
        if ch.transform.is_some() || ch.scale.is_some() || ch.position.is_some() {
            output.change_current_state(
                None,
                ch.transform.map(Into::into),
                ch.scale.map(Scale::Fractional),
                ch.position,
            );
            // A replica keeps the position for when it stops mirroring.
            if let Some(p) = ch.position
                && self.space.output_geometry(output).is_some()
            {
                self.space.map_output(output, p);
            }
            layer_map_for_output(output).arrange();
        }
        if scale_changed || ch.transform.is_some() {
            self.send_output_scale(output);
        }
        self.remember_output_change(output, ch);
        self.pointer_after_outputs_changed();
        self.check_work_areas();
        self.ipc_outputs_changed();
        self.queue_redraw_all();
        // Replicas of a source with a new size, or with a new mode, refit.
        self.mirrors_update();
        Ok(())
    }

    /// Tells the surfaces on `output` its new scale and transform.
    fn send_output_scale(&self, output: &Output) {
        let scale = output.current_scale();
        let transform = output.current_transform();
        let mut each = |surface: &_, states: &_| {
            send_surface_state(surface, states, scale.integer_scale(), transform);
            with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(scale.fractional_scale())
            });
        };
        for w in self.space.elements_for_output(output) {
            w.with_surfaces(&mut each);
        }
        for l in layer_map_for_output(output).layers() {
            l.with_surfaces(&mut each);
        }
    }

    /// Keeps the in-memory config in step with a runtime change.
    fn remember_output_change(&mut self, output: &Output, ch: &OutputChange) {
        let name = output.name();
        let i = match self.config.outputs.iter().position(|o| o.name == name) {
            Some(i) => i,
            None => {
                self.config.outputs.push(OutputConfig {
                    name,
                    scale: output.current_scale().fractional_scale(),
                    ..OutputConfig::default()
                });
                self.config.outputs.len() - 1
            }
        };
        let c = &mut self.config.outputs[i];
        if let Some(m) = ch.mode {
            c.mode = Some(format!(
                "{}x{}@{:.3}",
                m.size.w,
                m.size.h,
                f64::from(m.refresh) / 1000.0
            ));
        }
        if let Some(p) = ch.position {
            c.position = Some([p.x, p.y]);
        }
        if let Some(t) = ch.transform {
            c.transform = cfg_transform(t);
        }
        if let Some(s) = ch.scale {
            c.scale = s;
        }
        if let Some(v) = ch.vrr {
            c.vrr = v;
        }
    }

    /// `Request::ConfigureOutput`: applied, and saved as the Display page's
    /// changes are, or the next login or config reload would undo it.
    pub fn configure_output_request(
        &mut self,
        name: &str,
        enabled: Option<bool>,
        mode: Option<caelum_ipc::Mode>,
        scale: Option<f64>,
        position: Option<[i32; 2]>,
        vrr: Option<Vrr>,
    ) -> Result<(), String> {
        self.output_request_apply(name, enabled, mode, scale, position, vrr)?;
        self.kde_output_save(&[name.to_owned()]);
        Ok(())
    }

    fn output_request_apply(
        &mut self,
        name: &str,
        enabled: Option<bool>,
        mode: Option<caelum_ipc::Mode>,
        scale: Option<f64>,
        position: Option<[i32; 2]>,
        vrr: Option<Vrr>,
    ) -> Result<(), String> {
        if enabled == Some(true) {
            self.output_turn_on(name)?;
        }
        let output = self
            .output_by_name(name)
            .ok_or_else(|| format!("no output {name}"))?;
        if enabled == Some(false) {
            return self.output_turn_off(&output);
        }
        let mode = mode.map(|m| Mode {
            size: (m.width as i32, m.height as i32).into(),
            refresh: m.refresh_mhz as i32,
        });
        let ch = OutputChange {
            mode,
            position: position.map(|[x, y]| (x, y).into()),
            transform: None,
            scale,
            vrr,
        };
        self.output_change_apply(&output, &ch)
    }

    /// Hook (`ipc_outputs_changed`): heads report after the dispatch.
    pub fn output_management_changed(&mut self) {
        self.protocols.output_management.dirty = true;
        self.kde_output_changed();
    }

    /// Hook (after dispatch): sends what changed to every manager, one
    /// `done` per manager.
    pub fn output_management_after_dispatch(&mut self) {
        let om = &mut self.protocols.output_management;
        let dirty = std::mem::take(&mut om.dirty);
        if !dirty && !om.managers.iter().any(|m| m.fresh) {
            return;
        }
        // A change gets a new serial; a client that just bound gets the
        // current one, so others' pending configurations stay valid.
        if dirty {
            om.serial = om.serial.wrapping_add(1);
        }
        let serial = om.serial;
        let outputs: Vec<Output> = self.outputs.iter().map(|o| o.output.clone()).collect();
        let states: Vec<Shown> = outputs.iter().map(|o| self.head_shown(o)).collect();
        let dh = self.display_handle.clone();
        for m in &mut self.protocols.output_management.managers {
            if !dirty && !std::mem::take(&mut m.fresh) {
                continue;
            }
            m.fresh = false;
            m.heads.retain(|h| {
                let keep = outputs.contains(&h.output);
                if !keep {
                    for (mode, _) in &h.modes {
                        mode.finished();
                    }
                    h.resource.finished();
                }
                keep
            });
            for (o, now) in outputs.iter().zip(&states) {
                if !m.heads.iter().any(|h| &h.output == o) {
                    let Some(client) = m.resource.client() else {
                        continue;
                    };
                    let Some(head) = new_head(&dh, &client, &m.resource, o) else {
                        continue;
                    };
                    m.heads.push(head);
                }
                let h = m.heads.iter_mut().find(|h| &h.output == o).expect("added");
                send_head(&dh, h, now);
            }
            m.resource.done(serial);
        }
    }

    fn head_shown(&self, o: &Output) -> Shown {
        let vrr = self
            .outputs
            .iter()
            .find(|s| &s.output == o)
            .filter(|s| s.vrr_capable)
            .map(|_| self.config.output(&o.name()).map(|c| c.vrr) == Some(Vrr::On));
        Shown {
            modes: o.modes(),
            preferred: o.preferred_mode(),
            current: o.current_mode(),
            position: self
                .space
                .output_geometry(o)
                .map(|g| g.loc)
                .unwrap_or_default(),
            transform: o.current_transform().into(),
            scale: o.current_scale().fractional_scale(),
            vrr,
        }
    }
}

/// Creates the head of `o` for one manager and sends its fixed properties.
fn new_head(
    dh: &DisplayHandle,
    client: &Client,
    manager: &ZwlrOutputManagerV1,
    o: &Output,
) -> Option<Head> {
    let resource = client
        .create_resource::<ZwlrOutputHeadV1, _, State>(dh, manager.version(), o.name())
        .ok()?;
    manager.head(&resource);
    let props = o.physical_properties();
    resource.name(o.name());
    resource.description(format!("{} {} ({})", props.make, props.model, o.name()));
    if props.size.w > 0 && props.size.h > 0 {
        resource.physical_size(props.size.w, props.size.h);
    }
    if resource.version() >= 2 {
        resource.make(props.make);
        resource.model(props.model);
    }
    resource.enabled(1);
    Some(Head {
        output: o.clone(),
        resource,
        modes: Vec::new(),
        shown: None,
    })
}

/// Sends the properties of a head that changed since it last reported.
fn send_head(dh: &DisplayHandle, h: &mut Head, now: &Shown) {
    let old = h.shown.as_ref();
    let r = &h.resource;
    if old.is_none_or(|o| o.modes != now.modes || o.preferred != now.preferred) {
        for (mode, _) in h.modes.drain(..) {
            mode.finished();
        }
        let Some(client) = r.client() else { return };
        for &m in &now.modes {
            let Ok(mode) = client.create_resource::<ZwlrOutputModeV1, _, State>(dh, r.version(), m)
            else {
                continue;
            };
            r.mode(&mode);
            mode.size(m.size.w, m.size.h);
            mode.refresh(m.refresh);
            if now.preferred == Some(m) {
                mode.preferred();
            }
            h.modes.push((mode, m));
        }
    }
    let modes_resent = old.is_none_or(|o| o.modes != now.modes || o.preferred != now.preferred);
    if (modes_resent || old.is_none_or(|o| o.current != now.current))
        && let Some((mode, _)) = h.modes.iter().find(|(_, m)| Some(*m) == now.current)
    {
        r.current_mode(mode);
    }
    if old.is_none_or(|o| o.position != now.position) {
        r.position(now.position.x, now.position.y);
    }
    if old.is_none_or(|o| o.transform != now.transform) {
        r.transform(now.transform);
    }
    if old.is_none_or(|o| o.scale != now.scale) {
        r.scale(now.scale);
    }
    if r.version() >= 4
        && old.is_none_or(|o| o.vrr != now.vrr)
        && let Some(on) = now.vrr
    {
        r.adaptive_sync(if on {
            zwlr_output_head_v1::AdaptiveSyncState::Enabled
        } else {
            zwlr_output_head_v1::AdaptiveSyncState::Disabled
        });
    }
    h.shown = Some(now.clone());
}

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for State {
    fn bind(
        state: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let resource = data_init.init(resource, ());
        state.protocols.output_management.managers.push(Manager {
            resource,
            heads: Vec::new(),
            fresh: true,
        });
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

/// A configuration being built: its serial, and per head (by object id)
/// the output and its changes (`None`: disabled).
struct Pending {
    serial: u32,
    heads: Vec<(ObjectId, Output, Option<SharedChange>)>,
    used: bool,
}

/// A head's changes, shared by the configuration and its head object.
type SharedChange = std::sync::Arc<Mutex<HeadChange>>;

/// A head's changes, each settable once.
#[derive(Default)]
struct HeadChange {
    ch: OutputChange,
    mode_set: bool,
}

pub struct PendingConfig(Mutex<Pending>);
pub struct HeadConfig(std::sync::Arc<Mutex<HeadChange>>);

impl Dispatch<ZwlrOutputManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_output_manager_v1::Request;
        match request {
            Request::CreateConfiguration { id, serial } => {
                data_init.init(
                    id,
                    PendingConfig(Mutex::new(Pending {
                        serial,
                        heads: Vec::new(),
                        used: false,
                    })),
                );
            }
            Request::Stop => {
                manager.finished();
                state
                    .protocols
                    .output_management
                    .managers
                    .retain(|m| &m.resource != manager);
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        manager: &ZwlrOutputManagerV1,
        _: &(),
    ) {
        state
            .protocols
            .output_management
            .managers
            .retain(|m| &m.resource != manager);
    }
}

impl Dispatch<ZwlrOutputHeadV1, String> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &ZwlrOutputHeadV1,
        _: zwlr_output_head_v1::Request,
        _: &String,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
    }
}

impl Dispatch<ZwlrOutputModeV1, Mode> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &ZwlrOutputModeV1,
        _: zwlr_output_mode_v1::Request,
        _: &Mode,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, PendingConfig> for State {
    fn request(
        state: &mut State,
        _: &Client,
        config: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &PendingConfig,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_output_configuration_v1::{Error, Request};
        let mut p = data.0.lock().unwrap_or_else(|e| e.into_inner());
        let head_output = |state: &State, head: &ZwlrOutputHeadV1| {
            state.output_by_name(head.data::<String>().map_or("", String::as_str))
        };
        match request {
            Request::EnableHead { id, head } => {
                let change = std::sync::Arc::new(Mutex::new(HeadChange::default()));
                data_init.init(id, HeadConfig(change.clone()));
                if p.heads.iter().any(|(h, _, _)| h == &head.id()) {
                    config.post_error(Error::AlreadyConfiguredHead, "head configured twice");
                } else if let Some(o) = head_output(state, &head) {
                    p.heads.push((head.id(), o, Some(change)));
                }
            }
            Request::DisableHead { head } => {
                if p.heads.iter().any(|(h, _, _)| h == &head.id()) {
                    config.post_error(Error::AlreadyConfiguredHead, "head configured twice");
                } else if let Some(o) = head_output(state, &head) {
                    p.heads.push((head.id(), o, None));
                }
            }
            Request::Apply | Request::Test => {
                if std::mem::replace(&mut p.used, true) {
                    config.post_error(Error::AlreadyUsed, "configuration already used");
                    return;
                }
                if p.serial != state.protocols.output_management.serial {
                    config.cancelled();
                    return;
                }
                if state
                    .outputs
                    .iter()
                    .any(|o| !p.heads.iter().any(|(_, out, _)| out == &o.output))
                {
                    config.post_error(Error::UnconfiguredHead, "a head was left out");
                    return;
                }
                let apply = matches!(request, Request::Apply);
                let changes: Vec<(Output, Option<OutputChange>)> = p
                    .heads
                    .iter()
                    .map(|(_, o, c)| {
                        let ch = c.as_ref().map(|c| {
                            let mut ch = c.lock().unwrap_or_else(|e| e.into_inner()).ch.clone();
                            ch.mode = ch.mode.map(|m| resolve_custom_mode(o, m));
                            ch
                        });
                        (o.clone(), ch)
                    })
                    .collect();
                drop(p);
                match state.output_configuration(&changes, apply) {
                    Ok(()) => config.succeeded(),
                    Err(e) => {
                        tracing::info!("output configuration failed: {e}");
                        config.failed();
                    }
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl State {
    /// Tests or applies a whole configuration; on a failed apply the
    /// outputs already changed go back. Also the Display page's
    /// (`kde_output.rs`).
    pub(crate) fn output_configuration(
        &mut self,
        changes: &[(Output, Option<OutputChange>)],
        apply: bool,
    ) -> Result<(), String> {
        for (o, ch) in changes {
            let ch = ch
                .as_ref()
                .ok_or("turning outputs off is not supported yet")?;
            self.output_change_check(o, ch)?;
        }
        if !apply {
            return Ok(());
        }
        let mut done: Vec<(Output, OutputChange)> = Vec::new();
        for (o, ch) in changes {
            let ch = ch.as_ref().expect("checked");
            let before = OutputChange {
                mode: o.current_mode(),
                position: self.space.output_geometry(o).map(|g| g.loc),
                transform: Some(o.current_transform().into()),
                scale: Some(o.current_scale().fractional_scale()),
                vrr: None,
            };
            if let Err(e) = self.output_change_apply(o, ch) {
                for (o, before) in done.iter().rev() {
                    let _ = self.output_change_apply(o, before);
                }
                return Err(e);
            }
            done.push((o.clone(), before));
        }
        Ok(())
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, HeadConfig> for State {
    fn request(
        _: &mut State,
        _: &Client,
        resource: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &HeadConfig,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use zwlr_output_configuration_head_v1::{Error, Request};
        let mut h = data.0.lock().unwrap_or_else(|e| e.into_inner());
        let already = |resource: &ZwlrOutputConfigurationHeadV1| {
            resource.post_error(Error::AlreadySet, "property already set");
        };
        match request {
            Request::SetMode { mode } => {
                if std::mem::replace(&mut h.mode_set, true) {
                    return already(resource);
                }
                match mode.data::<Mode>() {
                    Some(m) => h.ch.mode = Some(*m),
                    None => resource.post_error(Error::InvalidMode, "unknown mode"),
                }
            }
            Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                if std::mem::replace(&mut h.mode_set, true) {
                    return already(resource);
                }
                if width <= 0 || height <= 0 || refresh < 0 {
                    return resource.post_error(Error::InvalidCustomMode, "invalid mode");
                }
                // Only modes the monitor offers are switched to (checked
                // at test/apply); refresh 0 means any.
                h.ch.mode = Some(Mode {
                    size: (width, height).into(),
                    refresh,
                });
            }
            Request::SetPosition { x, y } => {
                if h.ch.position.replace((x, y).into()).is_some() {
                    already(resource);
                }
            }
            Request::SetTransform { transform } => match transform {
                WEnum::Value(t) => {
                    if h.ch.transform.replace(t).is_some() {
                        already(resource);
                    }
                }
                WEnum::Unknown(_) => {
                    resource.post_error(Error::InvalidTransform, "invalid transform");
                }
            },
            Request::SetScale { scale } => {
                if scale <= 0.0 {
                    return resource.post_error(Error::InvalidScale, "invalid scale");
                }
                if h.ch.scale.replace(scale).is_some() {
                    already(resource);
                }
            }
            Request::SetAdaptiveSync { state } => {
                let v = match state {
                    WEnum::Value(zwlr_output_head_v1::AdaptiveSyncState::Enabled) => Vrr::On,
                    WEnum::Value(zwlr_output_head_v1::AdaptiveSyncState::Disabled) => Vrr::Off,
                    _ => {
                        return resource.post_error(
                            Error::InvalidAdaptiveSyncState,
                            "invalid adaptive sync state",
                        );
                    }
                };
                if h.ch.vrr.replace(v).is_some() {
                    already(resource);
                }
            }
            _ => {}
        }
    }
}

/// Resolves a custom mode with refresh 0 ("any") to an offered mode of
/// that size, the highest refresh.
fn resolve_custom_mode(output: &Output, m: Mode) -> Mode {
    if m.refresh != 0 {
        return m;
    }
    output
        .modes()
        .into_iter()
        .filter(|o| o.size == m.size)
        .max_by_key(|o| o.refresh)
        .unwrap_or(m)
}
