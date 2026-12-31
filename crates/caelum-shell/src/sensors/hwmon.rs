//! CPU temperatures from `/sys/class/hwmon`. The inputs are found once and
//! kept open; each tick re-reads them.
//!
//! Only CPU chips are scanned. Other chips' inputs can be expensive to read
//! and wake their device: an NVMe `temp*_input` read is an admin command to
//! the drive (638 µs here, and it pulls the drive out of its APST power
//! state), a `spd5118` DIMM sensor is an SMBus transaction (614 µs). A
//! `coretemp` core input costs about 4 µs.

use super::proc::ProcFile;
use std::path::Path;
use std::rc::Rc;

/// One temperature input.
#[derive(Clone, Debug, PartialEq)]
pub struct Temp {
    /// The hwmon chip, such as `coretemp`, `k10temp` or `nvme`.
    pub chip: Rc<str>,
    /// The input's label (`Core 0`, `Package id 0`, `Tctl`), or `tempN`.
    pub label: Rc<str>,
    pub celsius: f32,
}

impl Temp {
    /// A CPU chip's per-core reading (Intel `Core N`, AMD `TccdN`).
    pub fn is_cpu_core(&self) -> bool {
        is_core(&self.chip, &self.label)
    }
    /// A CPU chip's whole-package reading (`Package id N`, `Tctl`, `Tdie`).
    pub fn is_cpu_package(&self) -> bool {
        is_package(&self.chip, &self.label)
    }
}

fn is_core(chip: &str, label: &str) -> bool {
    is_cpu_chip(chip) && (label.starts_with("Core ") || label.starts_with("Tccd"))
}

fn is_package(chip: &str, label: &str) -> bool {
    is_cpu_chip(chip) && (label.starts_with("Package") || label == "Tctl" || label == "Tdie")
}

fn is_cpu_chip(chip: &str) -> bool {
    matches!(chip, "coretemp" | "k10temp" | "zenpower" | "cpu_thermal")
}

/// Average, lowest and highest CPU temperature as KDE reports them: over
/// the per-core readings, or the package reading when there are none.
pub fn cpu_summary(temps: &[Temp]) -> Option<(f32, f32, f32)> {
    let mut cores = temps
        .iter()
        .filter(|t| t.is_cpu_core())
        .map(|t| t.celsius)
        .peekable();
    let values: Vec<f32> = if cores.peek().is_some() {
        cores.collect()
    } else {
        temps
            .iter()
            .filter(|t| t.is_cpu_package())
            .map(|t| t.celsius)
            .collect()
    };
    if values.is_empty() {
        return None;
    }
    let avg = values.iter().sum::<f32>() / values.len() as f32;
    let min = values.iter().copied().fold(f32::INFINITY, f32::min);
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    Some((avg, min, max))
}

struct Input {
    chip: Rc<str>,
    label: Rc<str>,
    file: ProcFile,
}

/// Every temperature input under a hwmon root.
pub struct Hwmon {
    inputs: Vec<Input>,
}

impl Hwmon {
    /// Finds the CPU chips' inputs under `root` (normally `/sys/class/hwmon`).
    pub fn scan(root: &Path) -> Hwmon {
        let mut inputs = Vec::new();
        let mut dirs: Vec<_> = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for dir in dirs {
            let chip: Rc<str> = std::fs::read_to_string(dir.join("name"))
                .map(|s| s.trim().into())
                .unwrap_or_else(|_| "hwmon".into());
            if !is_cpu_chip(&chip) {
                continue;
            }
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("temp") && n.ends_with("_input"))
                .collect();
            names.sort_by_key(|n| {
                n.trim_start_matches("temp")
                    .trim_end_matches("_input")
                    .parse::<u32>()
                    .unwrap_or(0)
            });
            for name in names {
                let stem = name.trim_end_matches("_input");
                let label: Rc<str> = std::fs::read_to_string(dir.join(format!("{stem}_label")))
                    .map(|s| s.trim().into())
                    .unwrap_or_else(|_| stem.into());
                if let Ok(file) = ProcFile::open(dir.join(&name)) {
                    inputs.push(Input {
                        chip: chip.clone(),
                        label,
                        file,
                    });
                }
            }
        }
        // A package reading counts only where there are no per-core ones
        // (`cpu_summary`), and no widget reads an input by itself, so the
        // package input is then not kept. On `coretemp` a read that
        // refreshes the driver's 1 s cache waits for that core's CPU
        // (`rdmsrq_safe_on_cpu`): measured 0.5 sleeps a second for the
        // package input alone.
        if inputs.iter().any(|i| is_core(&i.chip, &i.label)) {
            inputs.retain(|i| !is_package(&i.chip, &i.label));
        }
        Hwmon { inputs }
    }

    /// Every input's temperature now.
    pub fn read(&mut self) -> Vec<Temp> {
        self.inputs
            .iter_mut()
            .filter_map(|i| {
                let milli: f32 = i.file.read().ok()?.trim().parse().ok()?;
                Some(Temp {
                    chip: i.chip.clone(),
                    label: i.label.clone(),
                    celsius: milli / 1000.0,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(chip: &str, label: &str, c: f32) -> Temp {
        Temp {
            chip: chip.into(),
            label: label.into(),
            celsius: c,
        }
    }

    #[test]
    fn cores_are_summarized_before_the_package() {
        let temps = [
            t("coretemp", "Package id 0", 70.0),
            t("coretemp", "Core 0", 40.0),
            t("coretemp", "Core 4", 50.0),
            t("nvme", "Composite", 90.0),
        ];
        assert_eq!(cpu_summary(&temps), Some((45.0, 40.0, 50.0)));
        assert_eq!(
            cpu_summary(&[t("k10temp", "Tctl", 61.0)]),
            Some((61.0, 61.0, 61.0))
        );
        assert_eq!(cpu_summary(&[t("nvme", "Composite", 30.0)]), None);
    }

    #[test]
    fn the_live_tree_reads_sane_values() {
        let mut h = Hwmon::scan(Path::new("/sys/class/hwmon"));
        for temp in h.read() {
            assert!((-40.0..150.0).contains(&temp.celsius), "{temp:?}");
            assert!(is_cpu_chip(&temp.chip), "{temp:?} is not a CPU chip");
        }
    }

    #[test]
    fn only_cpu_chips_are_opened() {
        let root = crate::sensors::scratch_dir("hwmon");
        for (dir, chip, inputs) in [
            ("hwmon0", "nvme", &[("temp1", "Composite", "31850")][..]),
            (
                "hwmon1",
                "coretemp",
                &[
                    ("temp1", "Package id 0", "45000"),
                    ("temp2", "Core 0", "31000"),
                    ("temp3", "Core 1", "35000"),
                ][..],
            ),
            ("hwmon2", "spd5118", &[("temp1", "", "27000")][..]),
        ] {
            let d = root.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("name"), format!("{chip}\n")).unwrap();
            for (stem, label, milli) in inputs {
                std::fs::write(d.join(format!("{stem}_input")), milli).unwrap();
                if !label.is_empty() {
                    std::fs::write(d.join(format!("{stem}_label")), label).unwrap();
                }
            }
        }
        let mut h = Hwmon::scan(&root);
        let temps = h.read();
        let labels: Vec<&str> = temps.iter().map(|t| t.label.as_ref()).collect();
        assert_eq!(labels, ["Core 0", "Core 1"], "the package is not read");
        assert_eq!(cpu_summary(&temps), Some((33.0, 31.0, 35.0)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_package_without_cores_is_read() {
        let root = crate::sensors::scratch_dir("hwmon-package");
        let d = root.join("hwmon0");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("name"), "k10temp\n").unwrap();
        std::fs::write(d.join("temp1_input"), "52000").unwrap();
        std::fs::write(d.join("temp1_label"), "Tctl").unwrap();
        let temps = Hwmon::scan(&root).read();
        assert_eq!(cpu_summary(&temps), Some((52.0, 52.0, 52.0)));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
