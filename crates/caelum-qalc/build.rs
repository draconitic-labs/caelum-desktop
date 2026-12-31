//! Compiles `src/shim.cpp` and links the installed `libqalculate.so.23`.
//! Without that library or a C++ compiler the helper builds without it and
//! exits at once, and the launcher keeps its own evaluator.
//!
//! `include/libqalculate/` holds the nine headers of libqalculate v5.9.0
//! (commit c161135eacc1, GPL-2.0-or-later,
//! https://github.com/Qalculate/libqalculate) that the shim includes,
//! matching the installed library. `include/gmp.h` and `include/mpfr.h` are
//! not GMP's or MPFR's headers (their -devel packages are not installed):
//! they declare only the type layouts libqalculate's headers name (GMP 6,
//! MPFR 4, LP64). Checked against the library's code: its constructors
//! write exactly `sizeof` of `Calculator` (7888), `EvaluationOptions` (160),
//! `PrintOptions` (216) and `MathStructure` (304) as compiled here, and 304
//! is the size of its 605 `new MathStructure` allocations.

use std::path::Path;

const LIBRARY: &str = "libqalculate.so.23";
const DIRS: [&str; 4] = [
    "/usr/lib64",
    "/usr/lib",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/local/lib",
];

fn main() {
    println!("cargo::rustc-check-cfg=cfg(qalculate)");
    println!("cargo::rerun-if-changed=src/shim.cpp");
    println!("cargo::rerun-if-changed=include");
    let Some(library) = DIRS
        .iter()
        .map(|d| Path::new(d).join(LIBRARY))
        .find(|p| p.exists())
    else {
        println!(
            "cargo::warning=caelum-qalc: {LIBRARY} not found; the launcher will use its own evaluator"
        );
        return;
    };
    let built = cc::Build::new()
        .cpp(true)
        .std("c++17")
        .include("include")
        .file("src/shim.cpp")
        .warnings(false)
        .try_compile("caelum_qalc_shim");
    if let Err(e) = built {
        println!(
            "cargo::warning=caelum-qalc: the C++ shim did not compile ({e}); the launcher will use its own evaluator"
        );
        return;
    }
    println!("cargo::rustc-link-arg={}", library.display());
    println!("cargo::rustc-link-lib=stdc++");
    println!("cargo::rustc-cfg=qalculate");
}
