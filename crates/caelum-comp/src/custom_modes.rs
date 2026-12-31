//! Custom modes: the modelines of an output's `custom_modes` join the modes its
//! monitor offers, as KWin's `customModes` do. A DRM output makes a mode of
//! the timings when one is chosen (`backend/udev.rs`); a headless output
//! takes any of its modes. `kde_output.rs` lists them flagged custom with
//! their timings and takes new lists through `kde_mode_list_v2`.

use std::sync::Mutex;

use caelum_config::OutputConfig;
use caelum_config::cvt::Timings;
use smithay::output::{Mode, Output};
use smithay::reexports::drm::control;

/// The custom modes added to an output: those its monitor does not offer.
#[derive(Default)]
struct Added(Mutex<Vec<(Mode, Timings)>>);

/// The mode the timings `t` make.
pub fn mode(t: &Timings) -> Mode {
    Mode {
        size: (i32::from(t.hdisplay), i32::from(t.vdisplay)).into(),
        refresh: t.refresh_mhz() as i32,
    }
}

/// Makes `output`'s modes hold the custom modes of `cfg`: those its
/// monitor does not offer are added, those no longer configured removed
/// (the current one stays until another is chosen, as in KWin). Called
/// once the monitor's own modes are in.
pub fn sync(output: &Output, cfg: Option<&OutputConfig>) {
    let want = cfg.map_or_else(Vec::new, OutputConfig::custom_timings);
    output.user_data().insert_if_missing_threadsafe(Added::default);
    let Some(added) = output.user_data().get::<Added>() else {
        return;
    };
    let mut added = added.0.lock().unwrap_or_else(|e| e.into_inner());
    let current = output.current_mode();
    added.retain(|(m, t)| {
        let keep = want.contains(t) || Some(*m) == current;
        if !keep {
            output.delete_mode(*m);
        }
        keep
    });
    for t in want {
        let m = mode(&t);
        if !output.modes().contains(&m) {
            output.add_mode(m);
            added.push((m, t));
        }
    }
}

/// `output`'s custom modes and their timings.
pub fn added(output: &Output) -> Vec<(Mode, Timings)> {
    output
        .user_data()
        .get::<Added>()
        .map(|a| a.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default()
}

/// The DRM mode of the timings `t` (a user-defined one, named `WxH`).
pub fn drm_mode(t: &Timings) -> control::Mode {
    let mut name = [0 as std::ffi::c_char; 32];
    let text = format!("{}x{}", t.hdisplay, t.vdisplay);
    for (d, s) in name.iter_mut().zip(text.bytes().take(31)) {
        *d = s as std::ffi::c_char;
    }
    control::Mode::from(drm_ffi::drm_mode_modeinfo {
        clock: t.clock,
        hdisplay: t.hdisplay,
        hsync_start: t.hsync_start,
        hsync_end: t.hsync_end,
        htotal: t.htotal,
        hskew: 0,
        vdisplay: t.vdisplay,
        vsync_start: t.vsync_start,
        vsync_end: t.vsync_end,
        vtotal: t.vtotal,
        vscan: 0,
        vrefresh: (t.refresh_mhz() + 500) / 1000,
        flags: t.flags,
        type_: drm_ffi::DRM_MODE_TYPE_USERDEF,
        name,
    })
}

/// The modes a connector offers, then the custom modes of `cfg` it does
/// not.
pub fn with_offered(offered: &[control::Mode], cfg: Option<&OutputConfig>) -> Vec<control::Mode> {
    let mut all = offered.to_vec();
    for t in cfg.map_or_else(Vec::new, OutputConfig::custom_timings) {
        let m = mode(&t);
        if !all.iter().any(|o| Mode::from(*o) == m) {
            all.push(drm_mode(&t));
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(modes: &[&str]) -> OutputConfig {
        OutputConfig {
            name: "DP-1".into(),
            custom_modes: modes.iter().map(|m| (*m).to_owned()).collect(),
            ..OutputConfig::default()
        }
    }

    const M75: &str = "106.50 1280 1360 1488 1696 800 803 809 838 -hsync +vsync";
    const M60: &str = "83.50 1280 1352 1480 1680 800 803 809 831 -hsync +vsync";

    #[test]
    fn modes_join_and_leave() {
        let output = Output::new("DP-1".into(), smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: "x".into(),
            model: "y".into(),
        });
        let native = Mode { size: (1920, 1080).into(), refresh: 60_000 };
        output.add_mode(native);
        output.change_current_state(Some(native), None, None, None);
        sync(&output, Some(&cfg(&[M75, M60])));
        let m75 = Mode { size: (1280, 800).into(), refresh: 74_934 };
        assert_eq!(output.modes(), [native, m75, Mode { size: (1280, 800).into(), refresh: 59_810 }]);
        assert_eq!(added(&output).len(), 2);
        // The current one stays when it leaves the list; the other goes.
        output.change_current_state(Some(m75), None, None, None);
        sync(&output, Some(&cfg(&[])));
        assert_eq!(output.modes(), [native, m75]);
        // A mode the monitor offers is not added twice.
        let same = Timings::parse(M75).unwrap();
        sync(&output, Some(&cfg(&[M75])));
        assert_eq!(added(&output), [(m75, same)]);
    }

    #[test]
    fn drm_modes_carry_the_timings() {
        let t = Timings::parse(M75).unwrap();
        let m = drm_mode(&t);
        assert_eq!(Mode::from(m), mode(&t));
        assert_eq!((m.clock(), m.size(), m.hsync(), m.vsync()), (106_500, (1280, 800), (1360, 1488, 1696), (803, 809, 838)));
        assert_eq!(m.vrefresh(), 75);
        assert_eq!(m.name().to_str(), Ok("1280x800"));
        let all = with_offered(&[m], Some(&cfg(&[M75, M60])));
        assert_eq!(all.len(), 2);
    }
}
