//! Monitor brightness for the Display page, as KWin 6.8.4's: a process that can set a monitor's brightness
//! (the shell's DDC/CI, or powerdevil) registers it through
//! `kde_external_brightness_v1` (`externalbrightness_v1.cpp`); the device
//! goes to the output whose EDID begins with the device's
//! (`Workspace::assignBrightnessDevices`), an internal one to the internal
//! panel, a DDC/CI one only while the output allows DDC/CI. An output
//! without a device dims in the colour pipeline instead: the reference
//! luminance goes to `5 + (200 − 5)·b` (`DrmOutput::createColorDescription`
//! with `allowSdrSoftwareBrightness`).
//!
//! The level of each output (0 to 1) starts from `[[output]] brightness`;
//! the Display page sets and saves it; a device's observed value (its
//! keys, its monitor's buttons) moves it without saving, as the protocol
//! allows ("the compositor is free to use or ignore this value").

use smithay::output::Output;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use self::protocol::kde_external_brightness_device_v1::{self, KdeExternalBrightnessDeviceV1};
use self::protocol::kde_external_brightness_v1::{self, KdeExternalBrightnessV1};
use crate::state::State;

/// Generated from `protocols/kde-external-brightness-v1.xml`
/// (plasma-wayland-protocols 1.23.0, MIT-CMU; version 3, which adds
/// `set_uses_ddc_ci`).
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
pub mod protocol {
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/kde-external-brightness-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/kde-external-brightness-v1.xml");
}

/// An output's raw EDID, kept in its user data by the backend.
#[derive(Debug)]
pub struct RawEdid(pub Vec<u8>);

/// A registered brightness device.
#[derive(Debug)]
struct Device {
    resource: KdeExternalBrightnessDeviceV1,
    internal: bool,
    edid: Vec<u8>,
    max: u32,
    observed: Option<u32>,
    uses_ddc_ci: bool,
    /// Committed at least once: only then is it a candidate.
    live: bool,
    /// The output it controls.
    output: Option<String>,
}

impl Device {
    fn value(&self, b: f64) -> u32 {
        value(self.internal, self.max, b)
    }

    fn level(&self, v: u32) -> Option<f64> {
        level(self.internal, self.max, v)
    }
}

/// KWin's `setBrightness`: level `b` in a device's units, from 1 for an
/// internal panel (some turn off at 0), else from 0, to `max`.
fn value(internal: bool, max: u32, b: f64) -> u32 {
    let lo = u32::from(internal);
    let (lo, hi) = (f64::from(lo), f64::from(max.max(lo)));
    (lo + (hi - lo) * b.clamp(0.0, 1.0)).round() as u32
}

/// KWin's `observedBrightness`: a device value as a level.
fn level(internal: bool, max: u32, v: u32) -> Option<f64> {
    let lo = u32::from(internal);
    let span = max.checked_sub(lo).filter(|s| *s > 0)?;
    Some((f64::from(v.saturating_sub(lo)) / f64::from(span)).clamp(0.0, 1.0))
}

#[derive(Debug, Default)]
pub struct Brightness {
    devices: Vec<Device>,
    /// Each output's level, by name.
    levels: Vec<(String, f64)>,
    /// The config's value of each output when last read, so that a
    /// reload applies only what changed in the file.
    loaded: Vec<(String, f64)>,
    /// Each lit output's temporary dimming (KWin's `set_dimming`), 1 when
    /// not dimmed; never saved.
    dimming: Vec<(String, f64)>,
}

fn get(list: &[(String, f64)], name: &str) -> Option<f64> {
    list.iter().find(|(n, _)| n == name).map(|(_, v)| *v)
}

fn put(list: &mut Vec<(String, f64)>, name: &str, v: f64) {
    match list.iter_mut().find(|(n, _)| n == name) {
        Some(e) => e.1 = v,
        None => list.push((name.to_owned(), v)),
    }
}

/// Whether `name` is an internal panel's connector (KWin's `isInternal`).
pub fn internal(name: &str) -> bool {
    ["eDP", "LVDS", "DSI"].iter().any(|p| name.starts_with(p))
}

/// Whether a device with `edid` (its beginning) and `is_internal`
/// controls an output with `output_edid` and `output_internal`.
fn matches(is_internal: bool, edid: &[u8], output_internal: bool, output_edid: &[u8]) -> bool {
    if output_internal {
        return is_internal;
    }
    !is_internal && !edid.is_empty() && output_edid.len() >= 128 && output_edid.starts_with(edid)
}

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, KdeExternalBrightnessV1, _>(3, ());
}

impl State {
    /// An output's brightness level (0 to 1).
    pub fn brightness_level(&self, name: &str) -> f64 {
        let b = &self.protocols.kde_output.brightness;
        get(&b.levels, name)
            .or_else(|| self.config.output(name).map(|c| c.brightness))
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    /// Whether `name` has a brightness device, and whether it is DDC/CI.
    pub fn brightness_device(&self, name: &str) -> Option<bool> {
        let b = &self.protocols.kde_output.brightness;
        b.devices
            .iter()
            .find(|d| d.output.as_deref() == Some(name))
            .map(|d| d.uses_ddc_ci)
    }

    /// Sets an output's level (the Display page) and dimming, and applies
    /// them.
    pub fn brightness_set(&mut self, name: &str, level: Option<f64>, dimming: Option<f64>) {
        let b = &mut self.protocols.kde_output.brightness;
        if let Some(l) = level {
            // Saved with the output's entry, so a reload has nothing new.
            put(&mut b.levels, name, l.clamp(0.0, 1.0));
            put(&mut b.loaded, name, l);
        }
        if let Some(d) = dimming {
            put(&mut b.dimming, name, d.clamp(0.0, 1.0));
        }
        self.brightness_apply(name, level.is_some());
    }

    /// Hook: an output was lit (after the colour pipeline knows it).
    pub fn brightness_output_added(&mut self, output: &Output) {
        let name = output.name();
        let from_config = self.config.output(&name).map_or(1.0, |c| c.brightness);
        let b = &mut self.protocols.kde_output.brightness;
        put(&mut b.loaded, &name, from_config);
        if get(&b.levels, &name).is_none() {
            put(&mut b.levels, &name, from_config);
        }
        self.brightness_assign();
        self.brightness_apply(&name, true);
    }

    /// Hook: an output went dark or away: its device is free again.
    pub fn brightness_output_removed(&mut self, output: &Output) {
        let name = output.name();
        let b = &mut self.protocols.kde_output.brightness;
        for d in &mut b.devices {
            if d.output.as_deref() == Some(&name) {
                d.output = None;
            }
        }
        b.dimming.retain(|(n, _)| *n != name);
        self.brightness_assign();
    }

    /// Hook: the config was reloaded: a level the file changed applies;
    /// `allow_ddc_ci` may move devices.
    pub fn brightness_config_reloaded(&mut self) {
        let names: Vec<String> = self.outputs.iter().map(|o| o.output.name()).collect();
        for name in &names {
            let file = self.config.output(name).map_or(1.0, |c| c.brightness);
            let b = &mut self.protocols.kde_output.brightness;
            if get(&b.loaded, name) != Some(file) {
                put(&mut b.loaded, name, file);
                put(&mut b.levels, name, file);
                self.brightness_apply(name, true);
            }
        }
        self.brightness_assign();
    }

    /// Hook: an output's `allow_ddc_ci` changed (the Display page).
    pub fn brightness_rules_changed(&mut self) {
        self.brightness_assign();
    }

    /// Gives each committed device an output, as
    /// `Workspace::assignBrightnessDevices`: in registration order, the
    /// first lit output without one that it matches.
    fn brightness_assign(&mut self) {
        let outputs: Vec<(String, Vec<u8>, bool)> = self
            .outputs
            .iter()
            .map(|o| {
                let name = o.output.name();
                let edid = o
                    .output
                    .user_data()
                    .get::<RawEdid>()
                    .map(|e| e.0.clone())
                    .unwrap_or_default();
                let allow = self.config.output(&name).is_none_or(|c| c.allow_ddc_ci);
                (name, edid, allow)
            })
            .collect();
        let b = &mut self.protocols.kde_output.brightness;
        b.devices.retain(|d| d.resource.is_alive());
        let before: Vec<Option<String>> = b.devices.iter().map(|d| d.output.clone()).collect();
        let mut taken: Vec<String> = Vec::new();
        for d in &mut b.devices {
            d.output = None;
            if !d.live {
                continue;
            }
            d.output = outputs
                .iter()
                .find(|(name, edid, allow)| {
                    !taken.contains(name)
                        && (*allow || !d.uses_ddc_ci)
                        && matches(d.internal, &d.edid, internal(name), edid)
                })
                .map(|(name, _, _)| name.clone());
            if let Some(n) = &d.output {
                taken.push(n.clone());
            }
        }
        let mut changed = Vec::new();
        for (i, d) in b.devices.iter().enumerate() {
            if d.output != before[i] {
                changed.extend(d.output.clone());
                changed.extend(before[i].clone());
                // A new device brings the monitor's own level (KWin takes
                // the observed brightness when software dimming stops).
                if let (Some(n), Some(l)) = (&d.output, d.observed.and_then(|v| d.level(v))) {
                    put(&mut b.levels, n, l);
                }
            }
        }
        changed.sort();
        changed.dedup();
        for name in changed {
            tracing::info!(output = name, device = ?self.brightness_device(&name), "brightness device");
            self.brightness_apply(&name, false);
        }
    }

    /// Applies an output's level: to its device when it has one (`ask`:
    /// also when only the dimming changed), else in the colour pipeline.
    fn brightness_apply(&mut self, name: &str, ask: bool) {
        let level = self.brightness_level(name);
        let b = &self.protocols.kde_output.brightness;
        let dim = get(&b.dimming, name).unwrap_or(1.0);
        let device = b.devices.iter().find(|d| d.output.as_deref() == Some(name));
        // KWin dims in software when there is no device or it is DDC/CI
        // (slow, and wears the monitor's memory).
        let software = match device {
            Some(d) => {
                if ask {
                    d.resource.requested_brightness(d.value(level));
                }
                if d.uses_ddc_ci { dim } else { 1.0 }
            }
            None => level * dim,
        };
        let Some(output) = self.outputs.iter().find(|o| o.output.name() == name).map(|o| o.output.clone())
        else {
            return;
        };
        if self.protocols.color.set_brightness(&output, software) {
            tracing::info!(output = name, software, "brightness: the colour pipeline dims");
            self.color_output_changed(&output);
        }
        self.kde_output_changed();
    }
}

impl GlobalDispatch<KdeExternalBrightnessV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<KdeExternalBrightnessV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<KdeExternalBrightnessV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &KdeExternalBrightnessV1,
        request: kde_external_brightness_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            kde_external_brightness_v1::Request::CreateBrightnessControl { id } => {
                let resource = data_init.init(id, ());
                state.protocols.kde_output.brightness.devices.push(Device {
                    resource,
                    internal: false,
                    edid: Vec::new(),
                    max: 0,
                    observed: None,
                    uses_ddc_ci: false,
                    live: false,
                    output: None,
                });
            }
            kde_external_brightness_v1::Request::Destroy => {}
        }
    }
}

impl Dispatch<KdeExternalBrightnessDeviceV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        resource: &KdeExternalBrightnessDeviceV1,
        request: kde_external_brightness_device_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use kde_external_brightness_device_v1::Request;
        let b = &mut state.protocols.kde_output.brightness;
        let Some(d) = b.devices.iter_mut().find(|d| d.resource == *resource) else {
            return;
        };
        match request {
            Request::SetInternal { internal } => d.internal = internal == 1,
            Request::SetEdid { string } => d.edid = base64(&string).unwrap_or_default(),
            Request::SetMaxBrightness { value } => d.max = value,
            Request::SetObservedBrightness { value } => d.observed = Some(value),
            Request::SetUsesDdcCi { value } => d.uses_ddc_ci = value == 1,
            Request::Commit => {
                let first = !std::mem::replace(&mut d.live, true);
                // After the first commit an observed value is the
                // monitor's new level (its keys, its buttons).
                let moved = match (&d.output, d.observed.and_then(|v| d.level(v))) {
                    (Some(n), Some(l)) if !first => Some((n.clone(), l)),
                    _ => None,
                };
                if first {
                    state.brightness_assign();
                } else if let Some((name, l)) = moved {
                    put(&mut state.protocols.kde_output.brightness.levels, &name, l);
                    state.brightness_apply(&name, false);
                }
            }
            Request::Destroy => {}
        }
    }

    fn destroyed(
        state: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        resource: &KdeExternalBrightnessDeviceV1,
        _: &(),
    ) {
        let b = &mut state.protocols.kde_output.brightness;
        let gone = b
            .devices
            .iter()
            .position(|d| d.resource == *resource)
            .map(|i| b.devices.remove(i));
        if let Some(Device { output: Some(name), .. }) = gone {
            state.brightness_assign();
            state.brightness_apply(&name, false);
        }
    }
}

/// Standard base64 (with or without padding); `None` if malformed.
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_values_are_kwins() {
        assert_eq!((value(false, 100, 0.0), value(false, 100, 0.555), value(false, 100, 1.0)), (0, 56, 100));
        assert_eq!(level(false, 100, 40), Some(0.4));
        // Internal panels never go to 0.
        assert_eq!((value(true, 100, 0.0), value(true, 100, 1.0)), (1, 100));
        assert_eq!(level(true, 100, 1), Some(0.0));
        // A device that has not said its maximum has no levels.
        assert_eq!(level(false, 0, 0), None);
    }

    #[test]
    fn devices_match_by_edid_beginning() {
        let edid: Vec<u8> = (0..=255).collect();
        assert!(matches(false, &edid[..128], false, &edid));
        assert!(!matches(false, &edid[1..129], false, &edid));
        // No EDID on either side: no match; internal goes with internal.
        assert!(!matches(false, &[], false, &edid));
        assert!(!matches(false, &edid[..128], false, &[]));
        assert!(matches(true, &[], true, &[]));
        assert!(!matches(true, &edid[..128], false, &edid));
        assert!(!matches(false, &edid[..128], true, &edid));
        assert!(internal("eDP-1") && !internal("DP-3"));
    }

    #[test]
    fn base64_as_qt_writes_it() {
        assert_eq!(base64("AP///////wA=").unwrap(), [0, 255, 255, 255, 255, 255, 255, 0]);
        assert_eq!(base64("AP///////wA").unwrap(), [0, 255, 255, 255, 255, 255, 255, 0]);
        assert!(base64("A*").is_none());
    }
}
