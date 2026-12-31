//! glibc's allocator, set up for processes that run for days and are idle
//! most of the time.

/// Blocks from this size on get mappings of their own, which go back to the
/// system as soon as they are freed. This is glibc's starting value. Left
/// alone, glibc raises it (to 32 MiB) as large blocks are freed, and the
/// blocks after that stay in the arenas for good.
const OWN_MAPPING: libc::c_int = 128 * 1024;

/// How much free memory the top of an arena keeps.
const KEEP_FREE: libc::c_int = 1024 * 1024;

/// glibc gives each new thread an arena of its own (up to eight for each
/// core), and what is freed in one cannot serve another. With four, the
/// shell rests as low after a day as with one.
const ARENAS: libc::c_int = 4;

/// Call first in `main`.
pub fn tune() {
    // SAFETY: `mallopt` only sets parameters.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, OWN_MAPPING);
        libc::mallopt(libc::M_TRIM_THRESHOLD, KEEP_FREE);
        libc::mallopt(libc::M_ARENA_MAX, ARENAS);
    }
}

/// Returns free pages inside the arenas to the system. For moments after
/// much was freed (a popup's contents, a catalogue): takes about 0.1 ms.
pub fn trim() {
    // SAFETY: thread-safe; touches only free memory.
    unsafe { libc::malloc_trim(0) };
}
