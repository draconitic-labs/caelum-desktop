//! The libinput devices as KWin's `org.kde.KWin.InputDevice` objects
//! describe them (kwin `backends/libinput/device.cpp`), for the Mouse and
//! Touchpad pages of System Settings (`kwin/settings_dbus.rs`).
//! Capabilities, libinput's defaults and the current values; the names are
//! KWin's property names.

use serde_json::{Map, Value};
use smithay::reexports::input::{
    self as libinput, AccelProfile, ClickMethod, DeviceCapability, ScrollMethod, SendEventsMode,
    TapButtonMap,
};

use crate::kwin::devices::InputDevice;
use crate::state::State;

/// Qt's mouse-button bit for evdev button `b` (kwin `mousebuttons.cpp`:
/// left, right and middle are Qt's first three, then `BTN_SIDE` onwards
/// are `ExtraButton1`, `ExtraButton2`, …).
fn qt_button(b: u32) -> u32 {
    match b {
        0x110 => 0x1,
        0x111 => 0x2,
        0x112 => 0x4,
        b => 0x8 << (b - 0x113),
    }
}

/// KWin's properties of `d`.
pub fn properties(d: &libinput::Device) -> Map<String, Value> {
    let pointer = d.has_capability(DeviceCapability::Pointer);
    let keyboard = d.has_capability(DeviceCapability::Keyboard);
    let tap_fingers = d.config_tap_finger_count();
    let profiles = d.config_accel_profiles();
    let default_profile = d.config_accel_default_profile();
    let profile = d.config_accel_profile();
    let scroll_methods = d.config_scroll_methods();
    let default_scroll = d.config_scroll_default_method();
    let scroll = d.config_scroll_method();
    let click_methods = d.config_click_methods();
    let default_click = d.config_click_default_method();
    let click = d.config_click_method();
    let modes = d.config_send_events_modes();
    let mode = d.config_send_events_mode();
    let buttons = if pointer {
        (0x110..0x120)
            .filter(|b| d.pointer_has_button(*b) == Ok(true))
            .fold(0, |m, b| m | qt_button(b))
    } else {
        0
    };
    let left_handed = d.config_left_handed_is_available();
    let dwt = d.config_dwt_is_available();
    let natural = d.config_scroll_has_natural_scroll();
    let middle = d.config_middle_emulation_is_available();
    let accel = d.config_accel_is_available();
    let entries = [
        ("name", Value::from(d.name())),
        ("sysName", Value::from(d.sysname())),
        ("outputName", Value::from("")),
        ("vendor", Value::from(d.id_vendor())),
        ("product", Value::from(d.id_product())),
        ("keyboard", Value::from(keyboard)),
        ("alphaNumericKeyboard", Value::from(keyboard)),
        ("pointer", Value::from(pointer)),
        ("touchpad", Value::from(tap_fingers > 0)),
        (
            "touch",
            Value::from(d.has_capability(DeviceCapability::Touch)),
        ),
        (
            "tabletTool",
            Value::from(d.has_capability(DeviceCapability::TabletTool)),
        ),
        (
            "tabletPad",
            Value::from(d.has_capability(DeviceCapability::TabletPad)),
        ),
        (
            "gestureSupport",
            Value::from(d.has_capability(DeviceCapability::Gesture)),
        ),
        (
            "switchDevice",
            Value::from(d.has_capability(DeviceCapability::Switch)),
        ),
        ("lidSwitch", Value::from(false)),
        ("tabletModeSwitch", Value::from(false)),
        (
            "supportsDisableEvents",
            Value::from(modes.contains(SendEventsMode::DISABLED)),
        ),
        (
            "enabled",
            Value::from(!mode.contains(SendEventsMode::DISABLED)),
        ),
        ("enabledByDefault", Value::from(true)),
        ("supportedButtons", Value::from(buttons)),
        ("supportsLeftHanded", Value::from(left_handed)),
        (
            "leftHandedEnabledByDefault",
            Value::from(left_handed && d.config_left_handed_default()),
        ),
        (
            "leftHanded",
            Value::from(left_handed && d.config_left_handed()),
        ),
        (
            "supportsDisableEventsOnExternalMouse",
            Value::from(modes.contains(SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE)),
        ),
        (
            "disableEventsOnExternalMouseEnabledByDefault",
            Value::from(false),
        ),
        (
            "disableEventsOnExternalMouse",
            Value::from(mode.contains(SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE)),
        ),
        ("supportsDisableWhileTyping", Value::from(dwt)),
        (
            "disableWhileTypingEnabledByDefault",
            Value::from(dwt && d.config_dwt_default_enabled()),
        ),
        (
            "disableWhileTyping",
            Value::from(dwt && d.config_dwt_enabled()),
        ),
        ("supportsPointerAcceleration", Value::from(accel)),
        (
            "defaultPointerAcceleration",
            Value::from(if accel {
                d.config_accel_default_speed()
            } else {
                0.0
            }),
        ),
        (
            "pointerAcceleration",
            Value::from(if accel { d.config_accel_speed() } else { 0.0 }),
        ),
        (
            "supportsPointerAccelerationProfileFlat",
            Value::from(profiles.contains(&AccelProfile::Flat)),
        ),
        (
            "defaultPointerAccelerationProfileFlat",
            Value::from(default_profile == Some(AccelProfile::Flat)),
        ),
        (
            "pointerAccelerationProfileFlat",
            Value::from(profile == Some(AccelProfile::Flat)),
        ),
        (
            "supportsPointerAccelerationProfileAdaptive",
            Value::from(profiles.contains(&AccelProfile::Adaptive)),
        ),
        (
            "defaultPointerAccelerationProfileAdaptive",
            Value::from(default_profile == Some(AccelProfile::Adaptive)),
        ),
        (
            "pointerAccelerationProfileAdaptive",
            Value::from(profile == Some(AccelProfile::Adaptive)),
        ),
        ("tapFingerCount", Value::from(tap_fingers)),
        (
            "tapToClickEnabledByDefault",
            Value::from(tap_fingers > 0 && d.config_tap_default_enabled()),
        ),
        (
            "tapToClick",
            Value::from(tap_fingers > 0 && d.config_tap_enabled()),
        ),
        ("supportsLmrTapButtonMap", Value::from(tap_fingers > 1)),
        (
            "lmrTapButtonMapEnabledByDefault",
            Value::from(d.config_tap_default_button_map() == Some(TapButtonMap::LeftMiddleRight)),
        ),
        (
            "lmrTapButtonMap",
            Value::from(d.config_tap_button_map() == Some(TapButtonMap::LeftMiddleRight)),
        ),
        (
            "tapAndDragEnabledByDefault",
            Value::from(tap_fingers > 0 && d.config_tap_default_drag_enabled()),
        ),
        (
            "tapAndDrag",
            Value::from(tap_fingers > 0 && d.config_tap_drag_enabled()),
        ),
        (
            "tapDragLockEnabledByDefault",
            Value::from(tap_fingers > 0 && d.config_tap_default_drag_lock_enabled()),
        ),
        (
            "tapDragLock",
            Value::from(tap_fingers > 0 && d.config_tap_drag_lock_enabled()),
        ),
        ("supportsMiddleEmulation", Value::from(middle)),
        (
            "middleEmulationEnabledByDefault",
            Value::from(middle && d.config_middle_emulation_default_enabled()),
        ),
        (
            "middleEmulation",
            Value::from(middle && d.config_middle_emulation_enabled()),
        ),
        ("supportsNaturalScroll", Value::from(natural)),
        (
            "naturalScrollEnabledByDefault",
            Value::from(natural && d.config_scroll_default_natural_scroll_enabled()),
        ),
        (
            "naturalScroll",
            Value::from(natural && d.config_scroll_natural_scroll_enabled()),
        ),
        (
            "supportsScrollTwoFinger",
            Value::from(scroll_methods.contains(&ScrollMethod::TwoFinger)),
        ),
        (
            "scrollTwoFingerEnabledByDefault",
            Value::from(default_scroll == Some(ScrollMethod::TwoFinger)),
        ),
        (
            "scrollTwoFinger",
            Value::from(scroll == Some(ScrollMethod::TwoFinger)),
        ),
        (
            "supportsScrollEdge",
            Value::from(scroll_methods.contains(&ScrollMethod::Edge)),
        ),
        (
            "scrollEdgeEnabledByDefault",
            Value::from(default_scroll == Some(ScrollMethod::Edge)),
        ),
        (
            "scrollEdge",
            Value::from(scroll == Some(ScrollMethod::Edge)),
        ),
        (
            "supportsScrollOnButtonDown",
            Value::from(scroll_methods.contains(&ScrollMethod::OnButtonDown)),
        ),
        (
            "scrollOnButtonDownEnabledByDefault",
            Value::from(default_scroll == Some(ScrollMethod::OnButtonDown)),
        ),
        (
            "scrollOnButtonDown",
            Value::from(scroll == Some(ScrollMethod::OnButtonDown)),
        ),
        (
            "defaultScrollButton",
            Value::from(d.config_scroll_default_button()),
        ),
        ("scrollButton", Value::from(d.config_scroll_button())),
        (
            "scrollButtonLockEnabledByDefault",
            Value::from(matches!(
                d.config_scroll_default_button_lock(),
                libinput::ScrollButtonLockState::Enabled
            )),
        ),
        (
            "scrollButtonLock",
            Value::from(matches!(
                d.config_scroll_button_lock(),
                libinput::ScrollButtonLockState::Enabled
            )),
        ),
        ("scrollFactor", Value::from(1.0)),
        (
            "supportsClickMethodAreas",
            Value::from(click_methods.contains(&ClickMethod::ButtonAreas)),
        ),
        (
            "defaultClickMethodAreas",
            Value::from(default_click == Some(ClickMethod::ButtonAreas)),
        ),
        (
            "clickMethodAreas",
            Value::from(click == Some(ClickMethod::ButtonAreas)),
        ),
        (
            "supportsClickMethodClickfinger",
            Value::from(click_methods.contains(&ClickMethod::Clickfinger)),
        ),
        (
            "defaultClickMethodClickfinger",
            Value::from(default_click == Some(ClickMethod::Clickfinger)),
        ),
        (
            "clickMethodClickfinger",
            Value::from(click == Some(ClickMethod::Clickfinger)),
        ),
    ];
    entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

pub fn record(d: &libinput::Device) -> InputDevice {
    InputDevice {
        sys_name: d.sysname().to_owned(),
        properties: properties(d),
    }
}

impl State {
    /// Hook (a libinput device came or went).
    pub fn input_devices_changed(&mut self) {
        self.kwin_settings_changed();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn qt_buttons() {
        use super::qt_button;
        // BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE (ExtraButton1 = 0x8),
        // BTN_EXTRA (0x10), BTN_TASK (ExtraButton5 = 0x80), 0x11f
        // (ExtraButton13 = 0x8000).
        let got: Vec<u32> = [0x110, 0x111, 0x112, 0x113, 0x114, 0x117, 0x11f]
            .map(qt_button)
            .to_vec();
        assert_eq!(got, vec![1, 2, 4, 8, 0x10, 0x80, 0x8000]);
    }
}
