//! Bounds for unit tests that wait on a bus, a socket or a child: a
//! failure fails within [`BOUND`] instead of hanging the test binary (and,
//! under the shared cargo lock, every build queued behind it).

use std::future::Future;
use std::time::Duration;

/// The longest any one wait in a test may take: far above a bus round trip
/// on a loaded machine, far below anyone noticing a hang.
pub const BOUND: Duration = Duration::from_secs(10);

/// Runs `fut` to completion on this thread, or panics after [`BOUND`].
#[track_caller]
pub fn bounded<T>(fut: impl Future<Output = T>) -> T {
    let at = std::panic::Location::caller();
    async_io::block_on(futures_lite::future::or(async { Some(fut.await) }, async {
        async_io::Timer::after(BOUND).await;
        None
    }))
    .unwrap_or_else(|| panic!("{at}: no answer within {BOUND:?}"))
}
