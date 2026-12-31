//! KWin's input-device objects over Caelum's input settings, for the Mouse
//! and Touchpad pages: `org.kde.KWin.InputDeviceManager` on
//! `/org/kde/KWin/InputDevice` and one `org.kde.KWin.InputDevice` per
//! libinput device below it (kwin `backends/libinput/connection.cpp:44`,
//! `device.h`; the pages: plasma-desktop `kcms/libkwindevices`,
//! `kcms/mouse/backends/kwin_wl`, `kcms/touchpad/kwinwaylandtouchpad.cpp`).
//!
//! KWin keeps settings per device; Caelum's `input.pointer` applies to every
//! mouse and `input.touchpad` to every touchpad. A property
//! Caelum has a setting for reads the setting and writes it; the rest read
//! what libinput reports and refuse writes, naming the property.

use std::collections::HashMap;

use caelum_config::{AccelProfile, ClickMethod, Input, ScrollMethod};
use serde_json::Value as Json;
use toml::Value as Toml;
use zbus::zvariant::{OwnedValue, Value};

use super::sync::Change;

/// One libinput device: its `sys_name` (`event5`) and KWin's property
/// values as libinput reports them (`backend/input_devices.rs`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputDevice {
    pub sys_name: String,
    pub properties: serde_json::Map<String, Json>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pointer,
    Touchpad,
    Other,
}

pub fn kind(d: &InputDevice) -> Kind {
    let flag = |k: &str| d.properties.get(k).and_then(Json::as_bool) == Some(true);
    if flag("touchpad") {
        Kind::Touchpad
    } else if flag("pointer") {
        Kind::Pointer
    } else {
        Kind::Other
    }
}

/// Which listing a device is in (`ListPointers`, `ListKeyboards`, `ListTouch`).
pub fn listed(devices: &[InputDevice], flag: &str) -> Vec<String> {
    devices
        .iter()
        .filter(|d| d.properties.get(flag).and_then(Json::as_bool) == Some(true))
        .map(|d| d.sys_name.clone())
        .collect()
}

/// A property in KWin's D-Bus type (`device.h`); unknown ones by their
/// JSON type.
fn typed(name: &str, v: &Json) -> Value<'static> {
    let int = || v.as_i64().unwrap_or(0);
    match name {
        "vendor" | "product" | "defaultScrollButton" | "scrollButton" => Value::U32(int() as u32),
        "supportedButtons" | "tapFingerCount" => Value::I32(int() as i32),
        "defaultPointerAcceleration" | "pointerAcceleration" | "scrollFactor" => {
            Value::F64(v.as_f64().unwrap_or(0.0))
        }
        _ => match v {
            Json::Bool(b) => Value::Bool(*b),
            Json::String(s) => Value::from(s.clone()),
            Json::Number(n) if n.is_f64() => Value::F64(n.as_f64().unwrap_or(0.0)),
            Json::Number(_) => Value::I32(int() as i32),
            _ => Value::Bool(false),
        },
    }
}

fn owned(v: Value<'static>) -> OwnedValue {
    v.try_to_owned()
        .expect("no file descriptors in plain values")
}

/// The settings value for property `p` of a device of `kind`, where
/// Caelum's config has one that is set.
fn from_config(input: &Input, kind: Kind, p: &str) -> Option<Json> {
    let pt = &input.pointer;
    let tp = &input.touchpad;
    let b = |v: bool| Some(Json::Bool(v));
    let f = |v: f64| Some(serde_json::json!(v));
    let ob = |v: Option<bool>| v.map(Json::Bool);
    match (kind, p) {
        (Kind::Pointer, "pointerAcceleration") => f(pt.accel_speed),
        (Kind::Pointer, "pointerAccelerationProfileFlat") => {
            b(pt.accel_profile == AccelProfile::Flat)
        }
        (Kind::Pointer, "pointerAccelerationProfileAdaptive") => {
            b(pt.accel_profile == AccelProfile::Adaptive)
        }
        (Kind::Pointer, "naturalScroll") => b(pt.natural_scroll),
        (Kind::Pointer, "leftHanded") => b(pt.left_handed),
        (Kind::Pointer, "middleEmulation") => b(pt.middle_button_emulation),
        (Kind::Pointer, "scrollFactor") => f(pt.scroll_factor.unwrap_or(1.0)),
        (Kind::Pointer, "scrollOnButtonDown") => ob(pt.scroll_on_button_down),
        (Kind::Pointer, "scrollButtonLock") => ob(pt.scroll_button_lock),
        (Kind::Touchpad, "tapToClick") => b(tp.tap_to_click),
        (Kind::Touchpad, "naturalScroll") => b(tp.natural_scroll),
        (Kind::Touchpad, "disableWhileTyping") => b(tp.disable_while_typing),
        (Kind::Touchpad, "pointerAcceleration") => f(tp.accel_speed),
        (Kind::Touchpad, "pointerAccelerationProfileFlat") => tp
            .accel_profile
            .map(|x| Json::Bool(x == AccelProfile::Flat)),
        (Kind::Touchpad, "pointerAccelerationProfileAdaptive") => tp
            .accel_profile
            .map(|x| Json::Bool(x == AccelProfile::Adaptive)),
        (Kind::Touchpad, "leftHanded") => ob(tp.left_handed),
        (Kind::Touchpad, "middleEmulation") => ob(tp.middle_button_emulation),
        (Kind::Touchpad, "tapAndDrag") => ob(tp.tap_and_drag),
        (Kind::Touchpad, "tapDragLock") => ob(tp.tap_drag_lock),
        (Kind::Touchpad, "lmrTapButtonMap") => ob(tp.lmr_tap_button_map),
        (Kind::Touchpad, "scrollTwoFinger") => tp
            .scroll_method
            .map(|m| Json::Bool(m == ScrollMethod::TwoFinger)),
        (Kind::Touchpad, "scrollEdge") => tp
            .scroll_method
            .map(|m| Json::Bool(m == ScrollMethod::Edge)),
        (Kind::Touchpad, "scrollOnButtonDown") => tp
            .scroll_method
            .map(|m| Json::Bool(m == ScrollMethod::OnButtonDown)),
        (Kind::Touchpad, "clickMethodAreas") => tp
            .click_method
            .map(|m| Json::Bool(m == ClickMethod::ButtonAreas)),
        (Kind::Touchpad, "clickMethodClickfinger") => tp
            .click_method
            .map(|m| Json::Bool(m == ClickMethod::Clickfinger)),
        (Kind::Touchpad, "disableEventsOnExternalMouse") => ob(tp.disable_on_external_mouse),
        (Kind::Touchpad, "scrollFactor") => f(tp.scroll_factor.unwrap_or(1.0)),
        _ => None,
    }
}

/// All of `d`'s properties as KWin's `GetAll` gives them.
pub fn properties(d: &InputDevice, input: &Input) -> HashMap<String, OwnedValue> {
    let k = kind(d);
    d.properties
        .iter()
        .map(|(name, v)| {
            let v = from_config(input, k, name).unwrap_or_else(|| v.clone());
            (name.clone(), owned(typed(name, &v)))
        })
        .collect()
}

/// The D-Bus signature of each property, for introspection.
pub fn signatures(d: &InputDevice) -> Vec<(String, String)> {
    d.properties
        .iter()
        .map(|(name, v)| (name.clone(), typed(name, v).value_signature().to_string()))
        .collect()
}

fn leaf(section: &str, key: &str, v: Toml) -> Change {
    Change {
        path: vec!["input".into(), section.into(), key.into()],
        value: Some(v),
    }
}

fn name<T: zbus::export::serde::Serialize>(v: T) -> Toml {
    Toml::try_from(v).unwrap_or(Toml::String(String::new()))
}

/// The config change for `Set(p, v)` on a device of `kind`. Choices KWin
/// spreads over several booleans (profiles, scroll and click methods): true
/// picks that one; false leaves another that is already chosen, or picks
/// the alternative.
pub fn set(input: &Input, kind: Kind, p: &str, v: &Value<'_>) -> Result<Vec<Change>, String> {
    let v = match v {
        Value::Value(inner) => inner,
        v => v,
    };
    let as_bool = || match v {
        Value::Bool(b) => Ok(*b),
        other => Err(format!("{p} takes a boolean, not {}", other.value_signature())),
    };
    let as_f64 = || match v {
        Value::F64(x) if x.is_finite() => Ok(*x),
        Value::I32(x) => Ok(f64::from(*x)),
        Value::U32(x) => Ok(f64::from(*x)),
        other => Err(format!("{p} takes a number, not {}", other.value_signature())),
    };
    let one = |c: Change| Ok(vec![c]);
    let section = match kind {
        Kind::Pointer => "pointer",
        Kind::Touchpad => "touchpad",
        Kind::Other => return Err(format!("Caelum has no settings for this device ({p})")),
    };
    let profile_now = match kind {
        Kind::Pointer => Some(input.pointer.accel_profile),
        _ => input.touchpad.accel_profile,
    };
    let pick = |chosen: bool,
                this: Toml,
                now_is_this: bool,
                other: Toml,
                key: &str|
     -> Result<Vec<Change>, String> {
        match (chosen, now_is_this) {
            (true, _) => one(leaf(section, key, this)),
            (false, true) => one(leaf(section, key, other)),
            (false, false) => Ok(Vec::new()),
        }
    };
    match (kind, p) {
        (_, "pointerAcceleration") => one(leaf(section, "accel_speed", Toml::Float(as_f64()?.clamp(-1.0, 1.0)))),
        (_, "scrollFactor") => {
            let x = as_f64()?;
            if x <= 0.0 {
                return Err("scrollFactor must be above 0".into());
            }
            one(leaf(section, "scroll_factor", Toml::Float(x)))
        }
        (_, "pointerAccelerationProfileFlat") => pick(
            as_bool()?,
            name(AccelProfile::Flat),
            profile_now == Some(AccelProfile::Flat),
            name(AccelProfile::Adaptive),
            "accel_profile",
        ),
        (_, "pointerAccelerationProfileAdaptive") => pick(
            as_bool()?,
            name(AccelProfile::Adaptive),
            profile_now == Some(AccelProfile::Adaptive),
            name(AccelProfile::Flat),
            "accel_profile",
        ),
        (_, "naturalScroll") => one(leaf(section, "natural_scroll", Toml::Boolean(as_bool()?))),
        (_, "leftHanded") => one(leaf(section, "left_handed", Toml::Boolean(as_bool()?))),
        (_, "middleEmulation") => one(leaf(section, "middle_button_emulation", Toml::Boolean(as_bool()?))),
        (Kind::Pointer, "scrollOnButtonDown") => one(leaf(section, "scroll_on_button_down", Toml::Boolean(as_bool()?))),
        (Kind::Pointer, "scrollButtonLock") => one(leaf(section, "scroll_button_lock", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "tapToClick") => one(leaf(section, "tap_to_click", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "disableWhileTyping") => one(leaf(section, "disable_while_typing", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "tapAndDrag") => one(leaf(section, "tap_and_drag", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "tapDragLock") => one(leaf(section, "tap_drag_lock", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "lmrTapButtonMap") => one(leaf(section, "lmr_tap_button_map", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "disableEventsOnExternalMouse") => one(leaf(section, "disable_on_external_mouse", Toml::Boolean(as_bool()?))),
        (Kind::Touchpad, "scrollTwoFinger" | "scrollEdge" | "scrollOnButtonDown") => {
            let this = match p {
                "scrollTwoFinger" => ScrollMethod::TwoFinger,
                "scrollEdge" => ScrollMethod::Edge,
                _ => ScrollMethod::OnButtonDown,
            };
            let now = input.touchpad.scroll_method == Some(this);
            pick(as_bool()?, name(this), now, name(ScrollMethod::NoScroll), "scroll_method")
        }
        (Kind::Touchpad, "clickMethodAreas" | "clickMethodClickfinger") => {
            let (this, other) = if p == "clickMethodAreas" {
                (ClickMethod::ButtonAreas, ClickMethod::Clickfinger)
            } else {
                (ClickMethod::Clickfinger, ClickMethod::ButtonAreas)
            };
            let now = input.touchpad.click_method == Some(this);
            pick(as_bool()?, name(this), now, name(other), "click_method")
        }
        (_, "enabled") => Err("Caelum applies one setting to every device of a kind, so it cannot turn one device off".into()),
        _ => Err(format!("Caelum has no setting for {p} yet")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(touchpad: bool) -> InputDevice {
        let props = serde_json::json!({
            "name": "Mouse", "sysName": "event3", "pointer": true, "touchpad": touchpad,
            "vendor": 1133, "supportedButtons": 7, "tapFingerCount": 0,
            "pointerAcceleration": 0.0, "naturalScroll": false, "scrollFactor": 1.0,
            "scrollTwoFinger": true, "tapAndDrag": true,
        });
        InputDevice {
            sys_name: "event3".into(),
            properties: props.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn reads_config_over_libinput() {
        let mut input = Input::default();
        input.pointer.accel_speed = -0.4;
        input.pointer.natural_scroll = true;
        let props = properties(&dev(false), &input);
        let p = |k: &str| Value::from(props[k].clone());
        assert_eq!(p("pointerAcceleration"), Value::F64(-0.4));
        assert_eq!(p("naturalScroll"), Value::Bool(true));
        assert_eq!(p("vendor"), Value::U32(1133));
        assert_eq!(p("supportedButtons"), Value::I32(7));
        assert_eq!(p("name"), Value::from("Mouse"));
        // Touchpad settings unset in the config: libinput's value.
        let props = properties(&dev(true), &input);
        let p = |k: &str| Value::from(props[k].clone());
        assert_eq!(p("tapAndDrag"), Value::Bool(true));
        assert_eq!(p("scrollTwoFinger"), Value::Bool(true));
    }

    #[test]
    fn writes_settings() {
        let input = Input::default();
        let c = set(
            &input,
            Kind::Pointer,
            "pointerAcceleration",
            &Value::F64(0.75),
        )
        .unwrap();
        assert_eq!(c, vec![leaf("pointer", "accel_speed", Toml::Float(0.75))]);
        let c = set(
            &input,
            Kind::Pointer,
            "pointerAccelerationProfileFlat",
            &Value::Bool(true),
        )
        .unwrap();
        assert_eq!(
            c,
            vec![leaf(
                "pointer",
                "accel_profile",
                Toml::String("flat".into())
            )]
        );
        // Adaptive is the default: turning it off picks flat; turning flat
        // off while adaptive is chosen changes nothing.
        let c = set(
            &input,
            Kind::Pointer,
            "pointerAccelerationProfileAdaptive",
            &Value::Bool(false),
        )
        .unwrap();
        assert_eq!(
            c,
            vec![leaf(
                "pointer",
                "accel_profile",
                Toml::String("flat".into())
            )]
        );
        assert!(
            set(
                &input,
                Kind::Pointer,
                "pointerAccelerationProfileFlat",
                &Value::Bool(false)
            )
            .unwrap()
            .is_empty()
        );
        let c = set(&input, Kind::Touchpad, "scrollEdge", &Value::Bool(true)).unwrap();
        assert_eq!(
            c,
            vec![leaf(
                "touchpad",
                "scroll_method",
                Toml::String("edge".into())
            )]
        );
        assert!(set(&input, Kind::Pointer, "enabled", &Value::Bool(false)).is_err());
        assert!(set(&input, Kind::Pointer, "calibrationMatrix", &Value::from("1")).is_err());
        assert!(set(&input, Kind::Pointer, "naturalScroll", &Value::I32(1)).is_err());
        assert!(set(&input, Kind::Pointer, "scrollFactor", &Value::F64(0.0)).is_err());
    }
}
