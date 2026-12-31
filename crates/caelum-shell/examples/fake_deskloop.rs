//! A stand-in for Deskloop's renderer and controller status, for testing the
//! wallpaper on a nested or headless compositor without Deskloop.
//!
//! `fake_deskloop --dir DIR --output NAME [--size WxH] [--fps N] [--seconds S]`
//!
//! Creates `DIR/fake-NAME.rgba` with Deskloop's mailbox layout, writes
//! `DIR/status.json` the way the controller does (temporary file, rename),
//! and publishes frames at `fps`, bottom-up as Deskloop's renderer does: a
//! red band at the top of the picture, blue at the bottom, and a white bar
//! moving left to right. At exit it prints how many frames were published
//! and how many found no free slot.

use caelum_shell::wallpaper::mailbox::fake::Producer;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() {
    let mut dir = None;
    let mut output = String::from("HEADLESS-1");
    let (mut w, mut h, mut fps, mut seconds) = (1920u32, 1080u32, 60u32, 30u64);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut v = || args.next().expect("a value");
        match a.as_str() {
            "--dir" => dir = Some(PathBuf::from(v())),
            "--output" => output = v(),
            "--size" => {
                let s = v();
                let (a, b) = s.split_once('x').expect("WxH");
                (w, h) = (a.parse().expect("width"), b.parse().expect("height"));
            }
            "--fps" => fps = v().parse().expect("fps"),
            "--seconds" => seconds = v().parse().expect("seconds"),
            other => panic!("unknown argument {other}"),
        }
    }
    let dir = dir.expect("--dir");
    std::fs::create_dir_all(&dir).expect("dir");
    // Never stand in for a real Deskloop: refuse a directory that has one.
    assert!(
        !dir.join("status.json").exists(),
        "{} already has a status.json",
        dir.display()
    );
    let path = dir.join(format!("fake-{output}.rgba"));
    let mut producer = Producer::create(&path, w, h).expect("mailbox");
    let status = format!(
        r#"{{"phase":"playing","message":"","settings":{{"fps":{fps},"mute":true,"volume":0,"fillMode":2}},"paused":false,"auto_paused":false,"outputs":{{"{output}":{{"frame_path":"{}","fps":{fps},"frames":0,"pid":{}}}}}}}"#,
        path.display(),
        std::process::id()
    );
    let tmp = dir.join("status.json.tmp");
    std::fs::write(&tmp, status).expect("status");
    std::fs::rename(&tmp, dir.join("status.json")).expect("rename");

    let period = Duration::from_millis(u64::from((1000 / fps.max(1)).max(5)));
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut published, mut dropped) = (0u64, 0u64);
    let mut next = Instant::now();
    while Instant::now() < end {
        let bar = (published * 8) % u64::from(w);
        let done = producer.publish_with(|px, _| {
            for y in 0..h {
                // Bottom-up: memory row y is picture row h-1-y.
                let pic_y = h - 1 - y;
                let color: u32 = if pic_y < h / 8 {
                    0x00ff_0000
                } else if pic_y >= h - h / 8 {
                    0x0000_00ff
                } else {
                    0x0020_2830
                };
                let row = &mut px[(y * w * 4) as usize..][..(w * 4) as usize];
                for (x, p) in row.chunks_exact_mut(4).enumerate() {
                    let c = if (x as u64).abs_diff(bar) < 16 {
                        0x00ff_ffff
                    } else {
                        color
                    };
                    p.copy_from_slice(&c.to_le_bytes());
                }
            }
        });
        match done {
            Some(_) => published += 1,
            None => dropped += 1,
        }
        next += period;
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    println!("published {published} dropped {dropped}");
    drop(producer);
    std::fs::remove_file(&path).expect("remove mailbox");
    std::fs::remove_file(dir.join("status.json")).expect("remove status");
}
