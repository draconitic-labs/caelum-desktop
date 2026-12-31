//! `libcaelum_baloo.so`, preloaded into Baloo by `caelum-baloo.service`.
//!
//! A commit rewrites the full list of every word in its files, some 500 MB
//! for any ordinary note, and Baloo commits after 40 files or 2 seconds,
//! whichever is first. Both are constants in its source (6.33). Reading 490
//! changed notes (5 MB) wrote 9.5 GB that way; with the limits here, 1.2 GB,
//! in a fifth of the processor time. The index is the same.
//!
//! Two functions Baloo calls from other libraries are answered here first.
//! If an update of Baloo no longer calls them, or asks for another number of
//! files, it runs as KDE made it.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::ffi::{CStr, c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, Ordering};

/// The files Baloo asks for at a time (`FileIndexerConfig`).
const BALOOS: c_int = 40;
/// The files it gets. Their words are held in memory until the commit.
const FILES: c_int = 500;
/// How many times longer the extractor's 2 seconds last.
const LONGER: i64 = 15;

/// How many files to hand over when Baloo asks for `asked` after getting
/// `last`. Asking for half as many as before means the extractor died on one
/// of those, and Baloo is narrowing down which.
fn batch(asked: c_int, last: i64) -> c_int {
    if asked == BALOOS && last / 2 != i64::from(BALOOS) {
        FILES
    } else {
        asked
    }
}

/// The function the library behind this one has under the same name.
fn next(name: &CStr) -> *mut c_void {
    // SAFETY: a valid C string; RTLD_NEXT needs no handle.
    let f = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    if f.is_null() {
        // Only reachable by a caller that was linked against the function.
        std::process::abort();
    }
    f
}

/// Qt 6's `QList`: header, first element, length.
#[repr(C)]
pub struct QList {
    d: *mut c_void,
    ptr: *mut u64,
    len: i64,
}

type Fetch = unsafe extern "C" fn(*mut QList, *const c_void, c_int) -> *mut QList;

/// `QVector<quint64> Baloo::Transaction::fetchPhaseOneIds(int size) const`:
/// the next files whose contents wait to be read.
///
/// # Safety
/// Called by Baloo only; `ret` is where the C++ ABI returns the list.
#[unsafe(export_name = "_ZNK5Baloo11Transaction16fetchPhaseOneIdsEi")]
pub unsafe extern "C" fn fetch_phase_one_ids(
    ret: *mut QList,
    this: *const c_void,
    asked: c_int,
) -> *mut QList {
    static NEXT: OnceLock<Fetch> = OnceLock::new();
    static LAST: AtomicI64 = AtomicI64::new(0);
    // SAFETY: the same function, one library further on.
    let f = NEXT.get_or_init(|| unsafe {
        std::mem::transmute::<*mut c_void, Fetch>(next(
            c"_ZNK5Baloo11Transaction16fetchPhaseOneIdsEi",
        ))
    });
    let size = batch(asked, LAST.load(Ordering::Relaxed));
    // SAFETY: the caller's own arguments; `f` constructs the list in `ret`.
    unsafe {
        let ret = f(ret, this, size);
        LAST.store((*ret).len, Ordering::Relaxed);
        ret
    }
}

type Elapsed = unsafe extern "C" fn(*const c_void) -> i64;

/// `std::chrono::nanoseconds QElapsedTimer::durationElapsed() const`, by
/// which the extractor, and it alone, decides that a commit is due.
///
/// # Safety
/// Called through Qt's declaration only.
#[unsafe(export_name = "_ZNK13QElapsedTimer15durationElapsedEv")]
pub unsafe extern "C" fn duration_elapsed(this: *const c_void) -> i64 {
    static NEXT: OnceLock<(Elapsed, i64)> = OnceLock::new();
    let (f, longer) = NEXT.get_or_init(|| {
        let extractor =
            std::env::current_exe().is_ok_and(|p| p.ends_with("baloo_file_extractor"));
        // SAFETY: the same function, one library further on.
        let f = unsafe {
            std::mem::transmute::<*mut c_void, Elapsed>(next(
                c"_ZNK13QElapsedTimer15durationElapsedEv",
            ))
        };
        (f, if extractor { LONGER } else { 1 })
    });
    // SAFETY: the caller's own argument.
    unsafe { f(this) / longer }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Baloo's `FileContentIndexer::run`: `waiting` files, the extractor dies
    /// on those in `bad`. Returns the batches that were committed.
    fn run(mut waiting: Vec<u32>, bad: &[u32]) -> (Vec<usize>, Vec<u32>) {
        let (mut asked, mut last) = (BALOOS, 0);
        let (mut commits, mut failed) = (Vec::new(), Vec::new());
        for _ in 0..10_000 {
            let n = waiting.len().min(batch(asked, last) as usize);
            last = n as i64;
            if n == 0 {
                return (commits, failed);
            }
            asked = n as c_int;
            if !waiting[..n].iter().any(|f| bad.contains(f)) {
                waiting.drain(..n);
                commits.push(n);
            } else if n == 1 {
                failed.push(waiting.remove(0));
                asked = BALOOS;
            } else {
                asked /= 2;
            }
        }
        panic!("never ends");
    }

    #[test]
    fn files_go_in_large_batches() {
        assert_eq!(run((0..490).collect(), &[]).0, [490]);
        assert_eq!(run((0..1200).collect(), &[]).0, [500, 500, 200]);
    }

    /// Whatever the number of files and wherever the bad ones are, only they
    /// are given up on. 80, 81 and 160 pass through 40 on the way down.
    #[test]
    fn a_file_the_extractor_dies_on_is_found() {
        for n in [1u32, 2, 39, 40, 41, 79, 80, 81, 160, 320, 500, 640, 1300] {
            for bad in [vec![0], vec![n - 1], vec![n / 2], vec![0, n / 3, n - 1]] {
                let (commits, failed) = run((0..n).collect(), &bad);
                let mut want = bad.clone();
                want.dedup();
                assert_eq!(failed, want, "{n} files");
                assert_eq!(commits.iter().sum::<usize>() + want.len(), n as usize);
            }
        }
    }
}
