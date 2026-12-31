//! When the file indexer reads contents.
//!
//! For every file whose text changed, Baloo rewrites the full list of every
//! word in it, in commits of at most 40 files. One edited note costs nearly
//! as much as forty, and while agents and builds change files all day the
//! index is rewritten all day.
//!
//! Baloo has a state for this. While the desktop's power service reports
//! power saving, it keeps names, new and deleted files current and leaves
//! contents for later (`FileIndexScheduler`: `LowPowerIdle`). Caelum is that
//! service, so it tells Baloo to save power, and only Baloo: the signal goes
//! to its bus name, and everyone who asks or listens still gets the real
//! state. Baloo reads contents until it has caught up after it starts, and
//! again every `[session] index_contents_minutes`.
//!
//! A pass reads gigabytes of the index and holds up to 1.3 GB. While memory
//! is short that throws out pages everyone else needs, so a pass then waits
//! until it no longer is, for two hours at most. One that is running stops
//! after the files it has in hand.

use std::convert::Infallible;
use std::time::{Duration, Instant};

use futures_lite::StreamExt;
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;

use super::dbus::PM_PATH;

const BALOO: &str = "org.kde.baloo";
/// How often a pass is asked whether it is done.
pub const ASK: Duration = Duration::from_secs(10);

/// How far short memory may put off a pass.
pub const LATEST: Duration = Duration::from_secs(2 * 60 * 60);
/// Memory is short: in the last minute something waited for it for longer
/// than this many percent of the time. A quiet desktop stays near 0.
const SHORT: f32 = 2.0;

/// `Baloo::IndexerState`: idle, suspended by the user, or idle to save power.
/// Every other state is work, or a start that is not over.
const DONE: [i32; 3] = [0, 1, 9];

const PM: &str = "org.freedesktop.PowerManagement";

/// When contents are read.
#[derive(Clone, Copy)]
pub struct Pacing {
    /// The pause between two passes; zero leaves Baloo to itself.
    pub every: Duration,
    pub ask: Duration,
    pub latest: Duration,
    pub short: fn() -> bool,
}

/// Whether memory is short, by the kernel's account of time lost to it.
pub fn memory_short() -> bool {
    std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|s| avg60(&s))
        .is_some_and(|p| p > SHORT)
}

fn avg60(pressure: &str) -> Option<f32> {
    let some = pressure.lines().find(|l| l.starts_with("some "))?;
    let field = some.split(' ').find_map(|f| f.strip_prefix("avg60="))?;
    field.parse().ok()
}

/// Paces whichever Baloo owns [`BALOO`], for as long as `conn` lives. With
/// `every` zero it only lets go of contents an earlier compositor held.
pub async fn pace(conn: Connection, pacing: Pacing) {
    let Ok(dbus) = DBusProxy::new(&conn).await else {
        return;
    };
    let Ok(mut changes) = dbus
        .receive_name_owner_changed_with_args(&[(0, BALOO)])
        .await
    else {
        return;
    };
    let mut owner = match BusName::try_from(BALOO) {
        Ok(n) => dbus.get_name_owner(n).await.ok().map(|o| o.to_string()),
        Err(_) => None,
    };
    loop {
        let changed = async {
            let sig = changes.next().await?;
            Some(sig.args().ok()?.new_owner().as_ref().map(|o| o.to_string()))
        };
        let next = match &owner {
            Some(o) => {
                let passes = async { match passes(&conn, o, pacing).await {} };
                futures_lite::future::or(changed, passes).await
            }
            None => changed.await,
        };
        let Some(o) = next else { return };
        owner = o;
    }
}

async fn passes(conn: &Connection, baloo: &str, p: Pacing) -> Infallible {
    loop {
        let start = Instant::now();
        let wait = || !p.every.is_zero() && (p.short)() && start.elapsed() < p.latest;
        loop {
            if wait() {
                save(conn, baloo, true).await;
                while wait() {
                    async_io::Timer::after(p.ask).await;
                }
            }
            // Also the first thing a restarted compositor does: Baloo keeps
            // what it was told last, whoever told it.
            if !on_battery(conn).await {
                save(conn, baloo, false).await;
            }
            if p.every.is_zero() {
                return std::future::pending().await;
            }
            // Idle twice in a row: between two kinds of work it is idle for
            // a moment too.
            let mut idle = 0;
            while idle < 2 && !wait() {
                async_io::Timer::after(p.ask).await;
                let done = state(conn, baloo).await.is_some_and(|s| DONE.contains(&s));
                idle = if done { idle + 1 } else { 0 };
            }
            if idle == 2 {
                break;
            }
        }
        save(conn, baloo, true).await;
        async_io::Timer::after(p.every).await;
    }
}

async fn state(conn: &Connection, baloo: &str) -> Option<i32> {
    zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .destination(baloo)
        .ok()?
        .path("/scheduler")
        .ok()?
        .interface("org.kde.baloo.scheduler")
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()?
        .get_property::<i32>("state")
        .await
        .ok()
}

/// What the power service answers everyone, Baloo at its start included.
async fn on_battery(conn: &Connection) -> bool {
    conn.call_method(Some(PM), PM_PATH, Some(PM), "GetPowerSaveStatus", &())
        .await
        .and_then(|m| m.body().deserialize())
        .unwrap_or(false)
}

async fn save(conn: &Connection, baloo: &str, on: bool) {
    let sent = conn
        .emit_signal(Some(baloo), PM_PATH, PM, "PowerSaveStatusChanged", &on)
        .await;
    tracing::debug!(on, ?sent, "file contents held back");
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    use caelum_sysui::testbus::PrivateBus;
    use zbus::connection::Builder;

    use super::*;

    const EVERY: Duration = Duration::from_millis(400);
    const ASK: Duration = Duration::from_millis(40);

    static SHORT_NOW: AtomicBool = AtomicBool::new(false);

    fn pacing(every: Duration) -> Pacing {
        Pacing {
            every,
            ask: ASK,
            latest: 4 * EVERY,
            short: || SHORT_NOW.load(Ordering::Relaxed),
        }
    }

    struct Scheduler(Arc<AtomicI32>);

    #[zbus::interface(name = "org.kde.baloo.scheduler")]
    impl Scheduler {
        #[zbus(property, name = "state")]
        fn state(&self) -> i32 {
            self.0.load(Ordering::Relaxed)
        }
    }

    struct Mains;

    #[zbus::interface(name = "org.freedesktop.PowerManagement")]
    impl Mains {
        fn get_power_save_status(&self) -> bool {
            false
        }
    }

    /// The next `PowerSaveStatusChanged` within `d`.
    async fn told(st: &mut zbus::MessageStream, d: Duration) -> Option<bool> {
        let next = async {
            loop {
                let m = st.next().await?.ok()?;
                let h = m.header();
                if h.member().is_some_and(|x| x == "PowerSaveStatusChanged") {
                    return m.body().deserialize().ok();
                }
            }
        };
        let end = async {
            async_io::Timer::after(d).await;
            None
        };
        futures_lite::future::or(next, end).await
    }

    #[test]
    fn pressure_is_read_from_the_kernel() {
        let s = "some avg10=32.61 avg60=14.43 avg300=5.00 total=1\n\
                 full avg10=1.97 avg60=2.04 avg300=3.57 total=1\n";
        assert_eq!(avg60(s), Some(14.43));
        assert_eq!(avg60(""), None);
    }

    /// Contents run after Baloo starts until it is idle, are held back for
    /// `every`, run again until idle, and so on. Nobody else hears of it or
    /// is told anything but the real state. A restarted Baloo starts over,
    /// and a restarted compositor first lets go.
    #[test]
    fn contents_run_in_passes() {
        let dir = caelum_config::paths::cache_home().join("caelum-test/indexer");
        std::fs::create_dir_all(&dir).unwrap();
        let bus = PrivateBus::start(&dir).unwrap();
        async_io::block_on(async {
            let connect = || Builder::address(bus.address.as_str()).unwrap();
            let compositor = async |every| {
                let c = connect()
                    .serve_at(PM_PATH, Mains)
                    .unwrap()
                    .name(PM)
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                c.executor()
                    .spawn(pace(c.clone(), pacing(every)), "pace")
                    .detach();
                c
            };
            let mut power = compositor(EVERY).await;
            let other = connect().build().await.unwrap();
            let rule = zbus::MatchRule::builder().interface(PM).unwrap().build();
            let mut others = zbus::MessageStream::for_match_rule(rule, &other, None)
                .await
                .unwrap();

            for every in [EVERY, EVERY, Duration::ZERO] {
                let state = Arc::new(AtomicI32::new(6));
                let baloo = connect()
                    .serve_at("/scheduler", Scheduler(state.clone()))
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                let mut st = zbus::MessageStream::from(&baloo);
                baloo.request_name(BALOO).await.unwrap();
                assert_eq!(told(&mut st, 5 * EVERY).await, Some(false));
                assert_eq!(told(&mut st, EVERY).await, None, "still reading contents");
                state.store(0, Ordering::Relaxed);
                assert_eq!(told(&mut st, 5 * EVERY).await, Some(true));
                state.store(6, Ordering::Relaxed);
                assert_eq!(told(&mut st, 5 * EVERY).await, Some(false));
                assert_eq!(told(&mut st, EVERY).await, None, "until it has caught up");
                state.store(0, Ordering::Relaxed);
                assert_eq!(told(&mut st, 5 * EVERY).await, Some(true));
                assert!(!on_battery(&other).await, "what everyone else is told");

                state.store(6, Ordering::Relaxed);
                power.close().await.unwrap();
                power = compositor(every).await;
                assert_eq!(told(&mut st, 5 * EVERY).await, Some(false), "let go");
                if every.is_zero() {
                    SHORT_NOW.store(true, Ordering::Relaxed);
                    assert_eq!(told(&mut st, 5 * EVERY).await, None, "off");
                } else {
                    // Memory runs short in a pass, and is short for longer
                    // than a pass may wait.
                    SHORT_NOW.store(true, Ordering::Relaxed);
                    assert_eq!(told(&mut st, EVERY).await, Some(true), "stop");
                    assert_eq!(told(&mut st, EVERY).await, None, "still short");
                    SHORT_NOW.store(false, Ordering::Relaxed);
                    assert_eq!(told(&mut st, EVERY).await, Some(false), "go on");
                    SHORT_NOW.store(true, Ordering::Relaxed);
                    assert_eq!(told(&mut st, EVERY).await, Some(true), "stop");
                    assert_eq!(told(&mut st, 5 * EVERY).await, Some(false), "late");
                    assert_eq!(told(&mut st, EVERY).await, None, "to the end");
                    SHORT_NOW.store(false, Ordering::Relaxed);
                }
                baloo.close().await.unwrap();
            }
            assert_eq!(told(&mut others, ASK).await, None);
        });
    }
}
