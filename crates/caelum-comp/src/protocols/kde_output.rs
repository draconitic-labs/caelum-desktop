//! KDE's output protocols, which the Display page of System Settings, the
//! kscreen OSD and `kscreen-doctor` use through libkscreen's Wayland backend: `kde_output_device_registry_v2`
//! lists the outputs as `kde_output_device_v2` objects with their
//! `kde_output_device_mode_v2` modes; `kde_output_management_v2` makes
//! `kde_output_configuration_v2` objects that apply a whole change at once.
//!
//! Changes go through [`State::output_change_apply`], like
//! wlr-output-management's, and are then written into the config file
//! (`[[output]]`), as KWin keeps them in `kwinoutputconfig.json`. Outputs
//! turn off and on through `output_toggle.rs`: a device lists every
//! connected output, lit or not, and is keyed by its connector name, so it
//! outlives the `Output` of each time it is lit. Custom modes are kept as
//! modelines (`custom_modes.rs`), a replication source by connector name
//! (`mirror.rs`). Overscan is drawn (`overscan.rs`), a limited RGB range
//! is the gamma LUT's (`protocols/gamma.rs`). The HDR and other colour
//! requests are accepted and ignored (no capability is advertised for
//! them, so libkscreen does not send them). Devices report changes after the dispatch, and
//! before `applied` for the configuration that caused them.

use std::sync::Mutex;

use caelum_config::Vrr;
use caelum_config::cvt::Timings;
use smithay::output::{Mode, Output};
use smithay::reexports::wayland_server::protocol::wl_output::Transform;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use smithay::utils::{Logical, Point};

use self::device::kde_output_device_mode_v2::{self, KdeOutputDeviceModeV2};
use self::device::kde_output_device_registry_v2::{self, KdeOutputDeviceRegistryV2};
use self::device::kde_output_device_v2::{self, KdeOutputDeviceV2};
use self::management::kde_mode_list_v2::{self, KdeModeListV2};
use self::management::kde_output_configuration_v2::{self, KdeOutputConfigurationV2};
use self::management::kde_output_management_v2::{self, KdeOutputManagementV2};
use wayland_protocols_plasma::output_order::v1::server::kde_output_order_v1::{
    self, KdeOutputOrderV1,
};

use super::output_management::OutputChange;
use crate::state::State;

/// Generated from `protocols/kde-output-device-v2.xml` (plasma-wayland-protocols
/// 1.23.0, MIT-CMU).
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
pub mod device {
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/kde-output-device-v2.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/kde-output-device-v2.xml");
}

/// Generated from `protocols/kde-output-management-v2.xml`
/// (plasma-wayland-protocols 1.23.0, MIT-CMU).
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
pub mod management {
    use super::device::*;
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use super::super::device::__interfaces::*;
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/kde-output-management-v2.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/kde-output-management-v2.xml");
}

/// Events and requests added in later versions.
const NAME_SINCE: u32 = 2;
const COLOR_PROFILE_SOURCE_SINCE: u32 = 7;
const ICC_PROFILE_PATH_SINCE: u32 = 5;
const FAILURE_REASON_SINCE: u32 = 12;
const PRIORITY_SINCE: u32 = 18;
const BRIGHTNESS_SINCE: u32 = 8;
const DDC_CI_ALLOWED_SINCE: u32 = 14;
const REPLICATION_SOURCE_SINCE: u32 = 13;
const REMOVED_SINCE: u32 = 21;

/// What a device last reported to its client.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    modes: Vec<Mode>,
    preferred: Option<Mode>,
    current: Option<Mode>,
    position: Point<i32, Logical>,
    transform: Transform,
    scale: f64,
    vrr_capable: bool,
    vrr: Vrr,
    priority: u32,
    color_source: caelum_config::ColorProfile,
    icc_path: String,
    enabled: bool,
    caps: kde_output_device_v2::Capability,
    /// 0 to 10000.
    brightness: u32,
    ddc_ci_allowed: bool,
    /// The custom modes among `modes`.
    custom: Vec<(Mode, Timings)>,
    /// The uuid of the output this one mirrors, or empty.
    replication_source: String,
    overscan: u32,
    rgb_range: caelum_config::RgbRange,
}

struct Device {
    /// The connector's name: the device's user data too.
    name: String,
    resource: KdeOutputDeviceV2,
    modes: Vec<(KdeOutputDeviceModeV2, Mode)>,
    shown: Option<Shown>,
}

struct Registry {
    resource: KdeOutputDeviceRegistryV2,
    devices: Vec<Device>,
}

#[derive(Default)]
pub struct KdeOutput {
    registries: Vec<Registry>,
    dirty: bool,
    /// `kde_output_order_v1` objects, and the order they were last sent.
    orders: Vec<KdeOutputOrderV1>,
    order: Vec<String>,
    /// Brightness devices and levels (`external_brightness.rs`).
    pub brightness: super::external_brightness::Brightness,
}

impl std::fmt::Debug for KdeOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KdeOutput")
            .field("registries", &self.registries.len())
            .finish()
    }
}

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, KdeOutputDeviceRegistryV2, _>(26, ());
    dh.create_global::<State, KdeOutputManagementV2, _>(22, ());
    dh.create_global::<State, KdeOutputOrderV1, _>(1, ());
    super::external_brightness::global(dh);
}

/// A stable id for an output, from what identifies the monitor (KWin's
/// uuid is persistent across restarts too): FNV-1a, twice.
fn uuid(o: &Output) -> String {
    let p = o.physical_properties();
    let key = format!("{}\0{}\0{}", o.name(), p.make, p.model);
    let fnv = |seed: u64| {
        key.bytes().fold(seed, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    let (a, b) = (fnv(0xcbf2_9ce4_8422_2325), fnv(0x6c62_272e_07bb_0142));
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xffff,
        b >> 48,
        b & 0xffff_ffff_ffff
    )
}

fn subpixel(o: &Output) -> i32 {
    use smithay::output::Subpixel;
    match o.physical_properties().subpixel {
        Subpixel::Unknown => 0,
        Subpixel::None => 1,
        Subpixel::HorizontalRgb => 2,
        Subpixel::HorizontalBgr => 3,
        Subpixel::VerticalRgb => 4,
        Subpixel::VerticalBgr => 5,
    }
}

fn vrr_policy(v: Vrr) -> kde_output_device_v2::VrrPolicy {
    use kde_output_device_v2::VrrPolicy;
    match v {
        Vrr::Off => VrrPolicy::Never,
        Vrr::On => VrrPolicy::Always,
        Vrr::Auto => VrrPolicy::Automatic,
    }
}

/// Sends what changed in a device since it last reported, then `done`.
fn send_device(dh: &DisplayHandle, d: &mut Device, o: &Output, now: &Shown) {
    let old = d.shown.as_ref();
    let r = &d.resource;
    if old == Some(now) {
        return;
    }
    let first = old.is_none();
    if old.is_none_or(|s| s.position != now.position || s.transform != now.transform) {
        let p = o.physical_properties();
        r.geometry(
            now.position.x,
            now.position.y,
            p.size.w,
            p.size.h,
            subpixel(o),
            p.make,
            p.model,
            u32::from(now.transform) as i32,
        );
    }
    let modes_changed = old.is_none_or(|s| {
        s.modes != now.modes || s.preferred != now.preferred || s.custom != now.custom
    });
    // KWin's `updateModes`: the new modes and the current one first, the
    // old modes removed after them. A client never holds a device with no
    // modes: libkscreen aborts if its current mode goes with none left.
    let old_modes = if modes_changed {
        std::mem::take(&mut d.modes)
    } else {
        Vec::new()
    };
    if modes_changed {
        let Some(client) = r.client() else { return };
        for &m in &now.modes {
            let Ok(mode) =
                client.create_resource::<KdeOutputDeviceModeV2, Mode, State>(dh, r.version(), m)
            else {
                continue;
            };
            r.mode(&mode);
            mode.size(m.size.w, m.size.h);
            mode.refresh(m.refresh);
            if now.preferred == Some(m) {
                mode.preferred();
            }
            if let Some((_, t)) = now.custom.iter().find(|(c, _)| *c == m) {
                if mode.version() >= kde_output_device_mode_v2::EVT_FLAGS_SINCE {
                    mode.flags(kde_output_device_mode_v2::Flags::Custom);
                }
                if mode.version() >= kde_output_device_mode_v2::EVT_CVT_SINCE {
                    let h = u32::from;
                    mode.cvt(
                        t.clock,
                        h(t.hdisplay),
                        h(t.hsync_start),
                        h(t.hsync_end),
                        h(t.htotal),
                        0,
                        h(t.vdisplay),
                        h(t.vsync_start),
                        h(t.vsync_end),
                        h(t.vtotal),
                        0,
                        t.flags,
                    );
                }
            }
            d.modes.push((mode, m));
        }
    }
    if (modes_changed || old.is_none_or(|s| s.current != now.current))
        && let Some((mode, _)) = d.modes.iter().find(|(_, m)| Some(*m) == now.current)
    {
        r.current_mode(mode);
    }
    for (mode, _) in old_modes {
        mode.removed();
    }
    if old.is_none_or(|s| s.scale != now.scale) {
        r.scale(now.scale);
    }
    if old.is_none_or(|s| s.enabled != now.enabled) {
        r.enabled(i32::from(now.enabled));
    }
    if first {
        r.uuid(uuid(o));
        r.overscan(0);
        r.rgb_range(kde_output_device_v2::RgbRange::Automatic);
        if r.version() >= NAME_SINCE {
            r.name(o.name());
        }
    }
    if old.is_none_or(|s| s.caps != now.caps) {
        r.capabilities(now.caps);
    }
    if old.is_none_or(|s| s.vrr != now.vrr) {
        r.vrr_policy(vrr_policy(now.vrr));
    }
    if r.version() >= COLOR_PROFILE_SOURCE_SINCE && old.is_none_or(|s| s.color_source != now.color_source)
    {
        // `color_profile_source`: sRGB 0, ICC 1, EDID 2.
        let n = match now.color_source {
            caelum_config::ColorProfile::Srgb => 0,
            caelum_config::ColorProfile::Icc => 1,
            caelum_config::ColorProfile::Edid => 2,
        };
        if let Ok(source) = kde_output_device_v2::ColorProfileSource::try_from(n) {
            r.color_profile_source(source);
        }
    }
    if r.version() >= ICC_PROFILE_PATH_SINCE && old.is_none_or(|s| s.icc_path != now.icc_path) {
        r.icc_profile_path(now.icc_path.clone());
    }
    if r.version() >= PRIORITY_SINCE && old.is_none_or(|s| s.priority != now.priority) {
        r.priority(now.priority);
    }
    if r.version() >= BRIGHTNESS_SINCE && old.is_none_or(|s| s.brightness != now.brightness) {
        r.brightness(now.brightness);
    }
    if r.version() >= DDC_CI_ALLOWED_SINCE
        && old.is_none_or(|s| s.ddc_ci_allowed != now.ddc_ci_allowed)
    {
        r.ddc_ci_allowed(u32::from(now.ddc_ci_allowed));
    }
    if r.version() >= REPLICATION_SOURCE_SINCE
        && old.is_none_or(|s| s.replication_source != now.replication_source)
    {
        r.replication_source(now.replication_source.clone());
    }
    if old.is_none_or(|s| s.overscan != now.overscan) {
        r.overscan(now.overscan);
    }
    if old.is_none_or(|s| s.rgb_range != now.rgb_range) {
        use kde_output_device_v2::RgbRange;
        r.rgb_range(match now.rgb_range {
            caelum_config::RgbRange::Automatic => RgbRange::Automatic,
            caelum_config::RgbRange::Full => RgbRange::Full,
            caelum_config::RgbRange::Limited => RgbRange::Limited,
        });
    }
    r.done();
    d.shown = Some(now.clone());
}

impl State {
    /// Hook: the outputs or their state changed (`output_management.rs`).
    pub fn kde_output_changed(&mut self) {
        self.protocols.kde_output.dirty = true;
    }

    /// Hook: after every dispatch (`protocols/mod.rs`).
    pub fn kde_output_after_dispatch(&mut self) {
        if std::mem::take(&mut self.protocols.kde_output.dirty) {
            self.kde_output_update();
        }
    }

    /// What a device shows for `o`, with its place in the screen order
    /// (`priority`, from 1; 0 for an output that is off).
    fn kde_shown(&self, o: &Output, priority: u32, enabled: bool) -> Shown {
        use kde_output_device_v2::Capability;
        let config = self.config.output(&o.name());
        let vrr_capable = self
            .outputs
            .iter()
            .any(|s| &s.output == o && s.vrr_capable);
        // Brightness always: a device's, or dimming in the colour pipeline.
        let mut caps = Capability::Disable | Capability::Brightness;
        if vrr_capable {
            caps |= Capability::Vrr;
        }
        let name = o.name();
        if self.brightness_device(&name) == Some(true) {
            caps |= Capability::DdcCi;
        }
        // Outputs that draw their own frames take custom modes and draw
        // overscan; a gamma LUT gives the limited RGB range.
        if self.backend.custom_modes() {
            caps |= Capability::CustomModes | Capability::Overscan;
        }
        // The LUT also gives an ICC profile its curves.
        if self.backend.gamma_size(o) > 0 {
            caps |= Capability::RgbRange | Capability::IccProfile;
        }
        Shown {
            modes: o.modes(),
            preferred: o.preferred_mode(),
            current: o.current_mode(),
            position: self
                .space
                .output_geometry(o)
                .map_or_else(|| o.current_location(), |g| g.loc),
            transform: o.current_transform().into(),
            scale: o.current_scale().fractional_scale(),
            vrr_capable,
            vrr: config.map(|c| c.vrr).unwrap_or_default(),
            priority,
            color_source: config.map(|c| c.color_profile).unwrap_or_default(),
            icc_path: config.and_then(|c| c.icc_profile.clone()).unwrap_or_default(),
            enabled,
            caps,
            brightness: (self.brightness_level(&name) * 10000.0).round() as u32,
            ddc_ci_allowed: config.is_none_or(|c| c.allow_ddc_ci),
            custom: crate::custom_modes::added(o),
            replication_source: config
                .and_then(|c| c.mirror.as_deref())
                .and_then(|n| self.outputs_known().into_iter().find(|(x, _)| x.name() == n))
                .map(|(x, _)| uuid(&x))
                .unwrap_or_default(),
            overscan: config.map_or(0, |c| c.overscan),
            rgb_range: config.map(|c| c.rgb_range).unwrap_or_default(),
        }
    }

    /// Every connected output and what its device shows.
    fn kde_known(&self) -> Vec<(Output, Shown)> {
        let order = self.output_order();
        self.outputs_known()
            .into_iter()
            .map(|(o, on)| {
                let place = order.iter().position(|x| *x == o);
                let priority = place.map_or(0, |i| i as u32 + 1);
                let shown = self.kde_shown(&o, priority, on);
                (o, shown)
            })
            .collect()
    }

    /// The lit outputs in screen order (KWin's output order; the first is
    /// the primary screen): by their configured priority, then those
    /// without one in the order they came.
    pub fn output_order(&self) -> Vec<Output> {
        let mut lit: Vec<(u32, usize, &Output)> = self
            .outputs
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let name = o.output.name();
                let p = self.config.output(&name).and_then(|c| c.priority);
                (p.unwrap_or(u32::MAX), i, &o.output)
            })
            .collect();
        lit.sort_by_key(|&(p, i, _)| (p, i));
        lit.into_iter().map(|(_, _, o)| o.clone()).collect()
    }

    /// Brings every registry's devices up to date: new outputs announced,
    /// removed ones withdrawn, changes sent.
    fn kde_output_update(&mut self) {
        let dh = self.display_handle.clone();
        let known = self.kde_known();
        let order: Vec<String> = self.output_order().iter().map(Output::name).collect();
        let k = &mut self.protocols.kde_output;
        k.registries.retain(|r| r.resource.is_alive());
        for r in &mut k.registries {
            kde_registry_update(&dh, r, &known);
        }
        if k.order != order {
            k.orders.retain(Resource::is_alive);
            for r in &k.orders {
                send_order(r, &order);
            }
            k.order = order;
        }
    }

    /// A device's output, lit or dormant.
    fn kde_output_named(&self, name: &str) -> Option<(Output, bool)> {
        self.outputs_known().into_iter().find(|(o, _)| o.name() == name)
    }
}

fn kde_registry_update(dh: &DisplayHandle, r: &mut Registry, known: &[(Output, Shown)]) {
    r.devices.retain(|d| {
        if !d.resource.is_alive() {
            return false;
        }
        if known.iter().any(|(o, _)| o.name() == d.name) {
            return true;
        }
        // KWin's order: the device goes first, then its modes, so it
        // never shows with none.
        if d.resource.version() >= REMOVED_SINCE {
            d.resource.removed();
        }
        for (mode, _) in &d.modes {
            mode.removed();
        }
        false
    });
    if r.resource.version() < REMOVED_SINCE {
        return;
    }
    for (o, now) in known {
        let name = o.name();
        if !r.devices.iter().any(|d| d.name == name) {
            let Some(client) = r.resource.client() else {
                return;
            };
            let Ok(resource) = client.create_resource::<KdeOutputDeviceV2, String, State>(
                dh,
                r.resource.version(),
                name.clone(),
            ) else {
                continue;
            };
            r.resource.output(&resource);
            r.devices.push(Device {
                name: name.clone(),
                resource,
                modes: Vec::new(),
                shown: None,
            });
        }
        let d = r.devices.iter_mut().find(|d| d.name == name).expect("added");
        send_device(dh, d, o, now);
    }
}

impl GlobalDispatch<KdeOutputDeviceRegistryV2, ()> for State {
    fn bind(
        state: &mut State,
        dh: &DisplayHandle,
        _: &Client,
        resource: New<KdeOutputDeviceRegistryV2>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let resource = data_init.init(resource, ());
        // The devices go out with the bind, as KWin's: libkscreen reads
        // them after two roundtrips.
        let mut r = Registry {
            resource,
            devices: Vec::new(),
        };
        kde_registry_update(dh, &mut r, &state.kde_known());
        state.protocols.kde_output.registries.push(r);
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

/// The screen order: each lit output's name, first to last, then `done`.
fn send_order(r: &KdeOutputOrderV1, order: &[String]) {
    for name in order {
        r.output(name.clone());
    }
    r.done();
}

impl GlobalDispatch<KdeOutputOrderV1, ()> for State {
    fn bind(
        state: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<KdeOutputOrderV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let r = data_init.init(resource, ());
        let order: Vec<String> = state.output_order().iter().map(Output::name).collect();
        send_order(&r, &order);
        let k = &mut state.protocols.kde_output;
        k.order = order;
        k.orders.push(r);
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<KdeOutputOrderV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &KdeOutputOrderV1,
        request: kde_output_order_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        if let kde_output_order_v1::Request::Destroy = request {
            state.protocols.kde_output.orders.retain(|r| r != resource);
        }
    }
}

impl Dispatch<KdeOutputDeviceRegistryV2, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &KdeOutputDeviceRegistryV2,
        request: kde_output_device_registry_v2::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        let kde_output_device_registry_v2::Request::Stop = request;
        state
            .protocols
            .kde_output
            .registries
            .retain(|r| &r.resource != resource);
        resource.finished();
    }
}

impl Dispatch<KdeOutputDeviceV2, String> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &KdeOutputDeviceV2,
        request: kde_output_device_v2::Request,
        _: &String,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        let kde_output_device_v2::Request::Release = request;
        for r in &mut state.protocols.kde_output.registries {
            r.devices.retain(|d| &d.resource != resource);
        }
    }
}

impl Dispatch<KdeOutputDeviceModeV2, Mode> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &KdeOutputDeviceModeV2,
        request: kde_output_device_mode_v2::Request,
        _: &Mode,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        let kde_output_device_mode_v2::Request::Release = request;
        for r in &mut state.protocols.kde_output.registries {
            for d in &mut r.devices {
                d.modes.retain(|(m, _)| m != resource);
            }
        }
    }
}

impl GlobalDispatch<KdeOutputManagementV2, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<KdeOutputManagementV2>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<KdeOutputManagementV2, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &KdeOutputManagementV2,
        request: kde_output_management_v2::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            kde_output_management_v2::Request::CreateConfiguration { id } => {
                data_init.init(id, Configuration::default());
            }
            kde_output_management_v2::Request::CreateModeList { id } => {
                data_init.init(id, Mutex::new(ModeList::default()));
            }
        }
    }
}

/// A custom mode list being built: the properties of the next
/// `add_mode`, and the modes added.
#[derive(Default)]
pub struct ModeList {
    size: Option<(u32, u32)>,
    /// mHz.
    refresh: Option<u32>,
    reduced: bool,
    modes: Vec<Timings>,
}

impl Dispatch<KdeModeListV2, Mutex<ModeList>> for State {
    fn request(
        _: &mut State,
        _: &Client,
        resource: &KdeModeListV2,
        request: kde_mode_list_v2::Request,
        data: &Mutex<ModeList>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use kde_mode_list_v2::Request;
        let mut l = data.lock().unwrap_or_else(|e| e.into_inner());
        match request {
            Request::SetResolution { width, height } => l.size = Some((width, height)),
            Request::SetRefreshRate { rate } => l.refresh = Some(rate),
            Request::SetReducedBlanking { reduced } => l.reduced = reduced == 1,
            // CVT timings for the size and rate, as KWin makes them.
            Request::AddMode => match (l.size, l.refresh) {
                (Some((w, h)), Some(mhz)) => {
                    match caelum_config::cvt::timings(w, h, mhz as f32 / 1000.0, l.reduced) {
                        Some(t) => l.modes.push(t),
                        None => tracing::info!("custom mode {w}x{h}@{mhz} mHz has no timings"),
                    }
                }
                _ => resource.post_error(
                    kde_mode_list_v2::Error::MissingParameters,
                    "add_mode needs a resolution and a refresh rate",
                ),
            },
            Request::AddCvt {
                dot_clock,
                hdisplay,
                hsync_start,
                hsync_end,
                htotal,
                vdisplay,
                vsync_start,
                vsync_end,
                vtotal,
                flags,
                ..
            } => {
                let h = |v: u32| u16::try_from(v).unwrap_or(0);
                let t = Timings {
                    clock: dot_clock,
                    hdisplay: h(hdisplay),
                    hsync_start: h(hsync_start),
                    hsync_end: h(hsync_end),
                    htotal: h(htotal),
                    vdisplay: h(vdisplay),
                    vsync_start: h(vsync_start),
                    vsync_end: h(vsync_end),
                    vtotal: h(vtotal),
                    flags: flags & 0xf,
                };
                if t.valid() {
                    l.modes.push(t);
                } else {
                    tracing::info!(?t, "custom mode timings refused");
                }
            }
            // `destroy`: the list goes with the object.
            _ => {}
        }
    }
}

/// A configuration being built: per output (by connector name) whether
/// it turns on or off and its other changes, and the first request that
/// cannot be honoured.
#[derive(Default)]
pub struct Configuration(Mutex<Building>);

#[derive(Default)]
struct Building {
    changes: Vec<(String, Pending)>,
    refused: Option<String>,
    used: bool,
}

#[derive(Default)]
struct Pending {
    enable: Option<bool>,
    priority: Option<u32>,
    /// 0 to 1.
    brightness: Option<f64>,
    dimming: Option<f64>,
    allow_ddc_ci: Option<bool>,
    custom_modes: Option<Vec<Timings>>,
    /// The connector name of the source, or none.
    mirror: Option<Option<String>>,
    overscan: Option<u32>,
    rgb_range: Option<caelum_config::RgbRange>,
    color_source: Option<caelum_config::ColorProfile>,
    /// Empty: none.
    icc_path: Option<String>,
    change: OutputChange,
}

impl Building {
    fn pending(&mut self, device: &KdeOutputDeviceV2) -> Option<&mut Pending> {
        let name = device.data::<String>()?.clone();
        let i = match self.changes.iter().position(|(n, _)| *n == name) {
            Some(i) => i,
            None => {
                self.changes.push((name, Pending::default()));
                self.changes.len() - 1
            }
        };
        Some(&mut self.changes[i].1)
    }

    fn change(&mut self, device: &KdeOutputDeviceV2) -> Option<&mut OutputChange> {
        self.pending(device).map(|p| &mut p.change)
    }

    fn refuse(&mut self, why: &str) {
        self.refused.get_or_insert_with(|| why.to_owned());
    }
}

impl Dispatch<KdeOutputConfigurationV2, Configuration> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &KdeOutputConfigurationV2,
        request: kde_output_configuration_v2::Request,
        data: &Configuration,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use kde_output_configuration_v2::Request;
        let mut b = data.0.lock().unwrap_or_else(|e| e.into_inner());
        match request {
            Request::Enable {
                outputdevice,
                enable,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.enable = Some(enable != 0);
                }
            }
            Request::Mode { outputdevice, mode } => {
                if let (Some(&m), Some(ch)) = (mode.data::<Mode>(), b.change(&outputdevice)) {
                    ch.mode = Some(m);
                }
            }
            Request::Transform {
                outputdevice,
                transform,
            } => match Transform::try_from(u32::try_from(transform).unwrap_or(u32::MAX)) {
                Ok(t) => {
                    if let Some(ch) = b.change(&outputdevice) {
                        ch.transform = Some(t);
                    }
                }
                Err(_) => b.refuse("unknown transform"),
            },
            Request::Position { outputdevice, x, y } => {
                if let Some(ch) = b.change(&outputdevice) {
                    ch.position = Some((x, y).into());
                }
            }
            Request::Scale {
                outputdevice,
                scale,
            } => {
                if let Some(ch) = b.change(&outputdevice) {
                    ch.scale = Some(scale);
                }
            }
            Request::SetVrrPolicy {
                outputdevice,
                policy,
            } => {
                use kde_output_configuration_v2::VrrPolicy;
                let vrr = match policy {
                    WEnum::Value(VrrPolicy::Never) => Vrr::Off,
                    WEnum::Value(VrrPolicy::Always) => Vrr::On,
                    _ => Vrr::Auto,
                };
                if let Some(ch) = b.change(&outputdevice) {
                    ch.vrr = Some(vrr);
                }
            }
            Request::SetPriority {
                outputdevice,
                priority,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.priority = Some(priority);
                }
            }
            Request::SetBrightness {
                outputdevice,
                brightness,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.brightness = Some(f64::from(brightness.min(10000)) / 10000.0);
                }
            }
            Request::SetDimming {
                outputdevice,
                multiplier,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.dimming = Some(f64::from(multiplier.min(10000)) / 10000.0);
                }
            }
            Request::SetDdcCiAllowed {
                outputdevice,
                allowed,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.allow_ddc_ci = Some(allowed == 1);
                }
            }
            Request::SetReplicationSource {
                outputdevice,
                source,
            } => {
                let name = state
                    .outputs_known()
                    .into_iter()
                    .find(|(o, _)| uuid(o) == source)
                    .map(|(o, _)| o.name());
                let me = outputdevice.data::<String>().cloned();
                match name {
                    _ if source.is_empty() => {
                        if let Some(p) = b.pending(&outputdevice) {
                            p.mirror = Some(None);
                        }
                    }
                    Some(n) if Some(&n) != me.as_ref() => {
                        if let Some(p) = b.pending(&outputdevice) {
                            p.mirror = Some(Some(n));
                        }
                    }
                    Some(_) => b.refuse("an output cannot mirror itself"),
                    None => b.refuse("no output to mirror with that uuid"),
                }
            }
            Request::Overscan {
                outputdevice,
                overscan,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.overscan = Some(overscan.min(100));
                }
            }
            Request::SetRgbRange {
                outputdevice,
                rgb_range,
            } => {
                use kde_output_configuration_v2::RgbRange;
                let range = match rgb_range {
                    WEnum::Value(RgbRange::Full) => caelum_config::RgbRange::Full,
                    WEnum::Value(RgbRange::Limited) => caelum_config::RgbRange::Limited,
                    _ => caelum_config::RgbRange::Automatic,
                };
                if let Some(p) = b.pending(&outputdevice) {
                    p.rgb_range = Some(range);
                }
            }
            Request::SetIccProfilePath {
                outputdevice,
                profile_path,
            } => {
                if let Some(p) = b.pending(&outputdevice) {
                    p.icc_path = Some(profile_path);
                }
            }
            Request::SetColorProfileSource {
                outputdevice,
                color_profile_source,
            } => {
                let source = match color_profile_source {
                    WEnum::Value(v) => u32::from(v),
                    WEnum::Unknown(n) => n,
                };
                let source = match source {
                    1 => caelum_config::ColorProfile::Icc,
                    2 => caelum_config::ColorProfile::Edid,
                    _ => caelum_config::ColorProfile::Srgb,
                };
                if let Some(p) = b.pending(&outputdevice) {
                    p.color_source = Some(source);
                }
            }
            Request::SetCustomModes {
                outputdevice,
                modes,
            } => {
                let list = modes
                    .data::<Mutex<ModeList>>()
                    .map(|l| l.lock().unwrap_or_else(|e| e.into_inner()).modes.clone());
                if !state.backend.custom_modes() {
                    b.refuse("this backend's outputs keep their modes");
                } else if let (Some(list), Some(p)) = (list, b.pending(&outputdevice)) {
                    p.custom_modes = Some(list);
                }
            }
            Request::Apply => {
                if std::mem::replace(&mut b.used, true) {
                    drop(b);
                    fail(resource, "a configuration is applied only once");
                    return;
                }
                let refused = b.refused.take();
                let changes = std::mem::take(&mut b.changes);
                drop(b);
                let result = match refused {
                    Some(why) => Err(why),
                    None => state.kde_output_apply(&changes),
                };
                match result {
                    Ok(()) => {
                        // The devices tell the new state before `applied`,
                        // as KWin's.
                        state.kde_output_update();
                        let names: Vec<String> = changes.iter().map(|(n, _)| n.clone()).collect();
                        state.kde_output_save(&names);
                        resource.applied();
                    }
                    Err(e) => {
                        tracing::info!("display settings refused: {e}");
                        fail(resource, &e);
                    }
                }
            }
            // Primary output (version 2, replaced by priorities), HDR,
            // colour, sharpness, auto-rotation: no capability is
            // advertised for them; the values are kept as they are.
            _ => {}
        }
    }
}

fn fail(resource: &KdeOutputConfigurationV2, why: &str) {
    if resource.version() >= FAILURE_REASON_SINCE {
        resource.failure_reason(why.to_owned());
    }
    resource.failed();
}

impl State {
    /// Applies a whole configuration: outputs turned on first, then the
    /// changes of the outputs that stay on, then those turned off, so at
    /// least one stays on throughout (refused when none would).
    fn kde_output_apply(&mut self, changes: &[(String, Pending)]) -> Result<(), String> {
        let mut on = 0;
        for (name, p) in changes {
            if self.kde_output_named(name).is_none() {
                return Err(format!("no output {name}"));
            }
            if p.enable == Some(true) {
                on += usize::from(!self.outputs.iter().any(|o| o.output.name() == *name));
            }
        }
        let off = changes
            .iter()
            .filter(|(n, p)| p.enable == Some(false) && self.outputs.iter().any(|o| o.output.name() == *n))
            .count();
        if self.outputs.len() + on <= off {
            return Err("Disabling all outputs through configuration changes is not allowed".into());
        }
        for (name, p) in changes {
            if p.enable == Some(true) {
                self.output_turn_on(name)?;
            }
        }
        // Custom modes before the modes are checked (a list never fails).
        for (name, p) in changes {
            if let Some(modes) = &p.custom_modes {
                self.output_config_mut(name).custom_modes = modes.iter().map(Timings::modeline).collect();
                if let Some((o, _)) = self.kde_output_named(name) {
                    crate::custom_modes::sync(&o, self.config.output(name));
                }
            }
        }
        let lit: Vec<(Output, Option<OutputChange>)> = changes
            .iter()
            .filter(|(_, p)| p.enable != Some(false) && p.change != OutputChange::default())
            .filter_map(|(name, p)| {
                let (o, on) = self.kde_output_named(name)?;
                // A change to an output that stays off is not kept.
                on.then(|| (o, Some(p.change.clone())))
            })
            .collect();
        self.output_configuration(&lit, true)?;
        for (name, p) in changes {
            if p.enable == Some(false)
                && let Some((o, true)) = self.kde_output_named(name)
            {
                self.output_turn_off(&o)?;
            }
        }
        // Priorities only sort, and brightness never fails (a device
        // that misses a request is the provider's to retry).
        let mut rules = false;
        for (name, p) in changes {
            if let Some(priority) = p.priority {
                self.output_config_mut(name).priority = Some(priority);
            }
            if let Some(allow) = p.allow_ddc_ci {
                self.output_config_mut(name).allow_ddc_ci = allow;
                rules = true;
            }
            if let Some(level) = p.brightness {
                self.output_config_mut(name).brightness = level;
            }
        }
        for (name, p) in changes {
            if let Some(v) = p.overscan {
                self.output_config_mut(name).overscan = v;
                if let Some((o, true)) = self.kde_output_named(name) {
                    self.queue_redraw(&o);
                }
            }
            if let Some(range) = p.rgb_range {
                self.output_config_mut(name).rgb_range = range;
                if let Some((o, true)) = self.kde_output_named(name) {
                    self.gamma_reapply(&o);
                }
            }
        }
        let mut colour = false;
        for (name, p) in changes {
            if let Some(source) = p.color_source {
                self.output_config_mut(name).color_profile = source;
                colour = true;
            }
            if let Some(path) = &p.icc_path {
                self.output_config_mut(name).icc_profile = (!path.is_empty()).then(|| path.clone());
                colour = true;
            }
        }
        if colour {
            self.color_config_reloaded();
        }
        if changes.iter().any(|(_, p)| p.mirror.is_some()) {
            for (name, p) in changes {
                if let Some(m) = &p.mirror {
                    self.output_config_mut(name).mirror = m.clone();
                }
            }
            self.mirrors_update();
        }
        if rules {
            self.brightness_rules_changed();
        }
        for (name, p) in changes {
            if p.brightness.is_some() || p.dimming.is_some() {
                self.brightness_set(name, p.brightness, p.dimming);
            }
        }
        Ok(())
    }

    /// Writes the outputs a configuration changed into the config file.
    pub fn kde_output_save(&mut self, names: &[String]) {
        let outputs: Vec<caelum_config::OutputConfig> = self
            .config
            .outputs
            .iter()
            .filter(|o| names.contains(&o.name))
            .cloned()
            .collect();
        let file = self.kwin_config_file();
        match crate::kwin::sync::save_outputs(&file, &outputs) {
            Ok(true) => tracing::info!("display settings saved: {}", names.join(", ")),
            Ok(false) => {}
            Err(e) => tracing::warn!("display settings not saved: {e}"),
        }
    }
}
