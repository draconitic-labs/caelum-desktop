//! How far the keyframe crossfade strays from the exact greeter background: this machine's lock-screen
//! wallpaper at 1920x1080, every factor `f = i/32`, the exact
//! `Pyramid::frame(f)` against `n = 1` and `n = 2` keyframes.

use caelum_lock::blur::{Keyframes, Pyramid};
use caelum_lock::wallpaper;
use std::time::Instant;

fn error(a: &[u32], b: &[u32]) -> (u32, f64) {
    let mut max = 0;
    let mut sum = 0u64;
    for (&x, &y) in a.iter().zip(b) {
        for s in [0, 8, 16] {
            let d = ((x >> s) & 0xff).abs_diff((y >> s) & 0xff);
            max = max.max(d);
            sum += u64::from(d);
        }
    }
    (max, sum as f64 / (a.len() * 3) as f64)
}

#[test]
#[ignore = "reads this machine's wallpaper; run with --ignored --nocapture for the table"]
fn crossfade_error() {
    let globals = wallpaper::kdeglobals();
    let colors = caelum_lock::greeter::Colors::complementary(&globals);
    let path = wallpaper::resolve(None, true, (1920, 1080)).expect("a wallpaper");
    let t = Instant::now();
    let src = wallpaper::decode(&path).unwrap();
    println!("decode {}x{}: {:?}", src.width, src.height, t.elapsed());
    let t = Instant::now();
    let base = wallpaper::place(&src, caelum_config::Fill::Cover, 1920, 1080);
    println!("cover-scale to 1920x1080: {:?}", t.elapsed());
    let light = colors.light();
    let t = Instant::now();
    let pyramid = Pyramid::new(&base);
    println!("pyramid: {:?}", t.elapsed());
    let t = Instant::now();
    let exact_one = pyramid.frame(0.5, light);
    println!("one exact frame: {:?}", t.elapsed());
    drop(exact_one);
    let mut keys = Vec::new();
    for n in [1, 2, 4] {
        let t = Instant::now();
        keys.push((n, Keyframes::new(base.clone(), n, light)));
        println!("keyframes n={n}: {:?}", t.elapsed());
    }
    let t = Instant::now();
    let k = &keys[1].1;
    let _ = k.frame(k.key(0.37, 1.0));
    println!("one crossfaded frame: {:?}", t.elapsed());
    println!("f      n=1 max/mean   n=2 max/mean   n=4 max/mean");
    let mut worst = [(0u32, 0f64); 3];
    for i in 0..=32 {
        let f = i as f32 / 32.0;
        let exact = pyramid.frame(f, light);
        let mut row = format!("{f:.3} ");
        for (j, (_, k)) in keys.iter().enumerate() {
            let (max, mean) = error(&k.frame(k.key(f, 1.0)), &exact);
            worst[j].0 = worst[j].0.max(max);
            worst[j].1 = worst[j].1.max(mean);
            row += &format!("  {max:>4} / {mean:>5.2}  ");
        }
        println!("{row}");
    }
    println!(
        "worst: n=1 {:?}, n=2 {:?}, n=4 {:?}",
        worst[0], worst[1], worst[2]
    );
    // Exact at every keyframe (LS5); the rest is the measured error.
    for (n, k) in &keys {
        for j in 0..=*n {
            let f = j as f32 / *n as f32;
            assert_eq!(
                error(&k.frame(k.key(f, 1.0)), &pyramid.frame(f, light)).0,
                0,
                "n={n} f={f}"
            );
        }
    }
}
