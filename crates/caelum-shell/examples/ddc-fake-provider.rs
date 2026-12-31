//! `ddc-fake-provider`: the shell's Display page brightness devices
//! (`shortcuts::brightness::provider`) and its keys' model on a fake DDC/CI
//! monitor (`ddc::mock`), for end-to-end tests against a headless or
//! nested compositor. Not shipped; it talks to no real monitor.
//!
//! ```text
//! ddc-fake-provider OUTPUT EDID_HEX VALUE MAX
//! ```
//!
//! The monitor on OUTPUT has that EDID, VCP 0x10 = VALUE of MAX. Prints
//! `set V` for each value written to it and `osd ...` for each key's OSD;
//! reads `up`, `down` (a 5 % key press) and `quit` on stdin.

use std::io::{self, BufRead};
use std::time::Duration;

use caelum_shell::shortcuts::brightness::ddc::Bus;
use caelum_shell::shortcuts::brightness::ddc::mock::{Mock, Monitor};
use caelum_shell::shortcuts::brightness::{Brightness, Buses, Timing};

struct One(String, Mock);

impl Buses for One {
    fn find(&mut self, name: &str) -> Option<u32> {
        (name == self.0).then_some(1)
    }

    fn open(&mut self, bus: u32) -> io::Result<Box<dyn Bus>> {
        if bus == 1 {
            Ok(Box::new(self.1.clone()))
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }
}

fn hex(s: &str) -> Option<[u8; 128]> {
    let bytes: Vec<u8> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    bytes.try_into().ok()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [output, edid, value, max] = &args[..] else {
        eprintln!("usage: ddc-fake-provider OUTPUT EDID_HEX VALUE MAX");
        std::process::exit(2);
    };
    let (Some(edid), Ok(value), Ok(max)) = (hex(edid), value.parse(), max.parse()) else {
        eprintln!("EDID_HEX is 128 bytes in hex; VALUE and MAX are numbers");
        std::process::exit(2);
    };
    let monitor = Mock::new(Monitor::new(value, max, edid));
    let mut b = Brightness::with(One(output.clone(), monitor.clone()), Timing::default());
    b.serve();
    b.outputs(vec![(output.clone(), output.clone())]);
    println!("serving");
    let watched = monitor.clone();
    std::thread::spawn(move || {
        let mut seen = 0;
        loop {
            let sets = watched.get().sets.clone();
            for v in &sets[seen..] {
                println!("set {v}");
            }
            seen = sets.len();
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let up = match line.trim() {
            "up" => true,
            "down" => false,
            "quit" => break,
            _ => continue,
        };
        let outputs = vec![(output.clone(), output.clone())];
        b.press(outputs, up, 5, |osd| println!("osd {osd:?}"));
    }
}
