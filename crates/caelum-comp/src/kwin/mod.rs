//! What KDE applications expect from KWin beyond Wayland protocols: window uuids as KWin prints them, shared
//! by the screen-cast protocol (`protocols/kde_screencast.rs`) and the
//! D-Bus interfaces; `org.kde.KWin.ScreenShot2` and the window queries of
//! `org.kde.KWin` (`dbus.rs`, served on the main loop by `shot.rs`); and
//! what System Settings calls and saves; the Windows runner KRunner
//! clients ask on `/WindowsRunner` (`windows_runner.rs`); and the effects
//! on `/Effects` (`effects_dbus.rs`).

pub mod activities;
pub mod dbus;
pub mod desktops;
pub mod devices;
pub mod effects_dbus;
pub mod night_light_dbus;
pub mod settings;
pub mod settings_dbus;
mod shot;
pub mod sync;
pub mod windows_runner;

use smithay::desktop::Window;

/// KWin state on the main loop.
#[derive(Default)]
pub struct Kwin {
    /// Windows the screenshot being rendered leaves out (its caller's).
    pub hidden: Vec<Window>,
    /// The interactive selection waiting for the picker.
    pick: Option<shot::Pick>,
    /// System Settings (`settings.rs`).
    pub settings: settings::Settings,
    /// Night Light (`night_light.rs`).
    pub night: crate::night_light::Glue,
}

/// Whether this compositor runs the session: `XDG_CURRENT_DESKTOP` names
/// Caelum (caelum-session sets it) or `CAELUM_OWN_NAMES=1`, as for the
/// shell's names. Only then does it serve KWin's D-Bus names and talk to
/// Plasma's activity manager.
pub fn caelum_session() -> bool {
    let caelum = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|n| n.eq_ignore_ascii_case("caelum")));
    caelum || std::env::var("CAELUM_OWN_NAMES").is_ok_and(|v| v == "1")
}

/// Window `id` as a KWin-style uuid: `{hhhhhhhh-0000-4000-8000-llllllllllll}`,
/// the id's top 16 bits and its low 48 bits.
pub fn window_uuid(id: u64) -> String {
    format!(
        "{{{:08x}-0000-4000-8000-{:012x}}}",
        id >> 48,
        id & 0xffff_ffff_ffff
    )
}

/// The window id in a uuid made by [`window_uuid`] (braces optional).
pub fn window_id(uuid: &str) -> Option<u64> {
    let s = uuid.trim();
    let s = s
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(s);
    let parts: Vec<&str> = s.split('-').collect();
    let [hi, "0000", "4000", "8000", lo] = parts.as_slice() else {
        return None;
    };
    if hi.len() != 8 || lo.len() != 12 {
        return None;
    }
    let hi = u64::from_str_radix(hi, 16).ok()?;
    let lo = u64::from_str_radix(lo, 16).ok()?;
    (hi <= 0xffff).then_some((hi << 48) | lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_round_trip() {
        for id in [0, 1, 42, 0xffff_ffff_ffff, u64::MAX] {
            let u = window_uuid(id);
            assert_eq!(u.len(), 38, "{u}");
            assert_eq!(window_id(&u), Some(id));
            assert_eq!(window_id(u.trim_matches(['{', '}'])), Some(id));
        }
        assert_eq!(window_uuid(42), "{00000000-0000-4000-8000-00000000002a}");
        assert_eq!(window_id("{6ba7b810-9dad-11d1-80b4-00c04fd430c8}"), None);
        assert_eq!(window_id("not a uuid"), None);
    }
}
