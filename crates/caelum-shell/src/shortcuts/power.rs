//! The power profile key (Meta+B, XF86Battery) and the keyboard backlight
//! keys, as powerdevil runs them.
//!
//! - `cycle_power_profile`: the next of power-profiles-daemon's `Profiles`
//!   after `ActiveProfile`, wrapping, set through `org.freedesktop.UPower.PowerProfiles` on the system
//!   bus; on success the OSD shows the profile as Plasma's `Osd::
//!   powerProfileChanged` does.
//! - `keyboard_brightness_up/down`, `keyboard_backlight_toggle`: UPower's
//!   `KbdBacklight` with powerdevil's step rule (G4: each press moves) and
//!   the "input-keyboard-brightness" OSD. A backlight whose maximum is 0 is
//!   not supported and the keys do nothing, as in powerdevil.
//!
//! Each press is one bus task: nothing runs between presses. The system
//! bus is whatever `DBUS_SYSTEM_BUS_ADDRESS` names (tests use a private
//! one with mock services).

use crate::bus::{self, Bus};
use crate::osd::Osd;
use std::sync::{Arc, Mutex};
use zbus::Connection;
use zbus::zvariant::{OwnedValue, Value};

const PPD: &str = "org.freedesktop.UPower.PowerProfiles";
const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const UPOWER: &str = "org.freedesktop.UPower";
const KBD_PATH: &str = "/org/freedesktop/UPower/KbdBacklight";
const KBD: &str = "org.freedesktop.UPower.KbdBacklight";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// The OSD for a profile (plasma-workspace `Osd::powerProfileChanged`).
pub fn profile_osd(profile: &str) -> Osd {
    let (icon, text) = match profile {
        "power-saver" => ("battery-profile-powersave", "Power Save Mode"),
        "balanced" => ("speedometer", "Balanced Power Mode"),
        "performance" => ("battery-profile-performance", "Performance Mode"),
        _ => ("", ""),
    };
    Osd::text(icon, text)
}

/// The profile after `current` (powerdevil's `(index + 1) % count`); none
/// when `current` is not among the choices.
pub fn next_profile(choices: &[String], current: &str) -> Option<String> {
    let i = choices.iter().position(|c| c == current)?;
    Some(choices[(i + 1) % choices.len()].clone())
}

/// Steps for a keyboard backlight with `max` levels (powerdevil
/// `KeyboardBrightnessLogic::calculateSteps`).
pub fn kbd_steps(max: i32) -> i32 {
    if max <= 7 {
        max
    } else if max % 5 == 0 || max >= 80 {
        5
    } else if max % 4 == 0 {
        4
    } else if max % 6 == 0 {
        6
    } else if max % 3 == 0 {
        3
    } else {
        5
    }
}

pub(crate) fn round_div(a: i64, b: i64) -> i64 {
    // Qt's qRound of a non-negative ratio: half away from zero.
    (2 * a + b).div_euclid(2 * b)
}

fn step_to_value(step: i32, max: i32, steps: i32) -> i32 {
    (round_div(step as i64 * max as i64, steps as i64) as i32).clamp(0, max)
}

pub(crate) fn percent(v: i32, max: i32) -> i64 {
    round_div(v as i64 * 100, max as i64)
}

/// The level after an up (`up`) or down press from `v` (powerdevil
/// `BrightnessLogic::increased`/`decreased`).
pub fn kbd_step(v: i32, max: i32, up: bool) -> i32 {
    if max <= 0 {
        return v;
    }
    logic_step(v, max, kbd_steps(max), up)
}

/// powerdevil's `BrightnessLogic::increased`/`decreased` over `0..=max`
/// with `steps` steps; also the screen's rule (`super::brightness`).
pub fn logic_step(v: i32, max: i32, s: i32, up: bool) -> i32 {
    let v = v.clamp(0, max);
    if up {
        if v == max {
            return max;
        }
        let mut step = s - (max - v - 1) * s / max;
        if max > 100 && percent(step_to_value(step, max, s), max) <= percent(v, max) {
            step += 1;
        }
        step_to_value(step, max, s)
    } else {
        if v == 0 {
            return 0;
        }
        let mut step = (v - 1) * s / max;
        if max > 100 && percent(step_to_value(step, max, s), max) >= percent(v, max) {
            step -= 1;
        }
        step_to_value(step, max, s)
    }
}

/// What a keyboard key asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kbd {
    Up,
    Down,
    Toggle,
}

/// The keyboard backlight level to restore when toggled back on.
#[derive(Clone, Default)]
pub struct Power {
    before_off: Arc<Mutex<i32>>,
}

async fn ppd_property(c: &Connection, name: &str) -> zbus::Result<Value<'static>> {
    let m = c
        .call_method(Some(PPD), PPD_PATH, Some(PROPERTIES), "Get", &(PPD, name))
        .await?;
    Ok(m.body().deserialize::<OwnedValue>()?.into())
}

fn inner<'a>(mut v: &'a Value<'a>) -> &'a Value<'a> {
    while let Value::Value(i) = v {
        v = i;
    }
    v
}

/// The `Profile` of each entry of the daemon's `Profiles` (`aa{sv}`).
fn profile_names(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Value::Array(a) = inner(v) {
        for item in a.iter() {
            if let Value::Dict(d) = inner(item) {
                for (k, v) in d.iter() {
                    if let (Value::Str(k), Value::Str(v)) = (inner(k), inner(v))
                        && k.as_str() == "Profile"
                    {
                        out.push(v.to_string());
                    }
                }
            }
        }
    }
    out
}

/// Switches to the next profile; its name on success.
async fn cycle_profile() -> zbus::Result<Option<String>> {
    let c = bus::connection(Bus::System).await?;
    let choices = profile_names(&ppd_property(&c, "Profiles").await?);
    let active = ppd_property(&c, "ActiveProfile").await?;
    let Value::Str(active) = inner(&active) else {
        return Ok(None);
    };
    let Some(next) = next_profile(&choices, active.as_str()) else {
        eprintln!("caelum-shell: power profile {active} is not among {choices:?}");
        return Ok(None);
    };
    c.call_method(
        Some(PPD),
        PPD_PATH,
        Some(PROPERTIES),
        "Set",
        &(PPD, "ActiveProfile", Value::from(next.as_str())),
    )
    .await?;
    Ok(Some(next))
}

/// Changes the keyboard backlight; the new percentage, or none when there
/// is no backlight to control.
async fn keyboard(key: Kbd, before_off: Arc<Mutex<i32>>) -> zbus::Result<Option<u32>> {
    let c = bus::connection(Bus::System).await?;
    let call = |m: &'static str| c.call_method(Some(UPOWER), KBD_PATH, Some(KBD), m, &());
    let max: i32 = call("GetMaxBrightness").await?.body().deserialize()?;
    if max <= 0 {
        return Ok(None);
    }
    let v: i32 = call("GetBrightness").await?.body().deserialize()?;
    let new = {
        let mut saved = before_off.lock().unwrap_or_else(|e| e.into_inner());
        let new = match key {
            Kbd::Up => kbd_step(v, max, true),
            Kbd::Down => kbd_step(v, max, false),
            // On: off. Off: the level it had, else full.
            Kbd::Toggle if v > 0 => 0,
            Kbd::Toggle if *saved > 0 => *saved,
            Kbd::Toggle => max,
        };
        // powerdevil's `setBrightness`: going to 0 remembers the level
        // before, any other level is remembered itself.
        *saved = if new == 0 { v } else { new };
        new
    };
    if new != v {
        c.call_method(Some(UPOWER), KBD_PATH, Some(KBD), "SetBrightness", &(new,))
            .await?;
    }
    Ok(Some(percent(new, max) as u32))
}

impl Power {
    /// Runs the power profile key; `show` gets the OSD.
    pub fn cycle_profile(&self, show: impl FnOnce(Osd) + Send + 'static) {
        bus::run(cycle_profile(), move |r| match r {
            Ok(Some(p)) => show(profile_osd(&p)),
            Ok(None) => {}
            Err(e) => eprintln!("caelum-shell: power profile: {e}"),
        })
        .detach();
    }

    /// Runs a keyboard backlight key; `show` gets the OSD.
    pub fn keyboard(&self, key: Kbd, show: impl FnOnce(Osd) + Send + 'static) {
        bus::run(keyboard(key, self.before_off.clone()), move |r| match r {
            Ok(Some(p)) => show(Osd::level("input-keyboard-brightness", p)),
            Ok(None) => {}
            Err(e) => eprintln!("caelum-shell: keyboard backlight: {e}"),
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_cycle_in_the_daemons_order() {
        let c: Vec<String> = ["power-saver", "balanced", "performance"]
            .map(String::from)
            .to_vec();
        assert_eq!(next_profile(&c, "balanced").as_deref(), Some("performance"));
        assert_eq!(
            next_profile(&c, "performance").as_deref(),
            Some("power-saver")
        );
        assert_eq!(next_profile(&c, "custom"), None);
        assert_eq!(
            profile_osd("balanced"),
            Osd::text("speedometer", "Balanced Power Mode")
        );
    }

    /// Every press moves the level (G4), for every maximum and level, and
    /// stays in range; the extra step above 100 levels shows in percent.
    #[test]
    fn keyboard_steps_always_move() {
        for max in 1..=300 {
            for v in 0..=max {
                let up = kbd_step(v, max, true);
                let down = kbd_step(v, max, false);
                assert!((0..=max).contains(&up) && (0..=max).contains(&down));
                if v < max {
                    assert!(up > v, "up {v}/{max}");
                }
                if v > 0 {
                    assert!(down < v, "down {v}/{max}");
                }
                // Past 100 levels each press changes the shown percentage
                // (until it shows 100 already).
                if max > 100 && percent(v, max) < 100 {
                    assert!(percent(up, max) > percent(v, max), "visible up {v}/{max}");
                }
                if max > 100 && percent(v, max) > 0 {
                    assert!(
                        percent(down, max) < percent(v, max),
                        "visible down {v}/{max}"
                    );
                }
            }
        }
        // A three-level backlight steps one level at a time.
        assert_eq!(
            (
                kbd_step(0, 3, true),
                kbd_step(1, 3, true),
                kbd_step(3, 3, false)
            ),
            (1, 2, 2)
        );
        // 255 levels in five steps: 0, 51, 102, ...
        assert_eq!(kbd_step(0, 255, true), 51);
        assert_eq!(kbd_step(60, 255, false), 51);
    }
}
