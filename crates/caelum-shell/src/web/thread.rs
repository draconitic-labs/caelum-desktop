//! `std::thread` for a page, which has none: what would run beside the
//! interface runs on a turn of the event loop of its own.

use std::io;
use std::time::Duration;

#[derive(Default)]
pub struct Builder;

pub struct JoinHandle;

impl Builder {
    pub fn new() -> Builder {
        Builder
    }
    pub fn name(self, _: String) -> Builder {
        self
    }
    pub fn spawn<T>(self, f: impl FnOnce() -> T + 'static) -> io::Result<JoinHandle> {
        wisp::platform::web::later(move || drop(f()));
        Ok(JoinHandle)
    }
}

pub fn available_parallelism() -> io::Result<std::num::NonZeroUsize> {
    std::thread::available_parallelism()
}

pub fn sleep(_: Duration) {}
