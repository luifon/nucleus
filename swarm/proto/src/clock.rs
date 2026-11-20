//! The clock the takeover half measures with (fact F3, assumption A2).
//!
//! `std::time::Instant` does not count time the machine sleeps or is
//! suspended (macOS: `CLOCK_UPTIME_RAW`; Linux: `CLOCK_MONOTONIC`), so a
//! permit measured with it could outlive a sleep. [`boot_now`] reads the
//! clock that counts sleep: `CLOCK_MONOTONIC` on macOS ("will continue to
//! increment while the system is asleep", `man clock_gettime`) and
//! `CLOCK_BOOTTIME` on Linux ("also includes any time that the system is
//! suspended", clock_gettime(2)). Its zero is the machine's boot, so a value
//! is meaningful only together with the [`boot_id`] it was read under.
//!
//! Code that decides uses a [`Clock`]; tests use [`FakeClock`], which moves
//! the sleep-counting clock and the wall clock separately.

use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The sleep-counting clock's value now.
pub fn boot_now() -> Duration {
    #[cfg(target_os = "macos")]
    let id = libc::CLOCK_MONOTONIC;
    #[cfg(target_os = "linux")]
    let id = libc::CLOCK_BOOTTIME;
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec; the clock id is a constant this
    // platform supports, so clock_gettime cannot fail.
    let rc = unsafe { libc::clock_gettime(id, &mut t) };
    assert_eq!(rc, 0, "clock_gettime of the sleep-counting clock failed");
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// This boot's identity: Linux `/proc/sys/kernel/random/boot_id`, macOS the
/// `kern.bootsessionuuid` sysctl (fact F15). None when it cannot be read; a
/// caller then treats every stored boot-clock value as unusable.
pub fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        let name = std::ffi::CString::new("kern.bootsessionuuid").ok()?;
        let mut buf = [0u8; 128];
        let mut len = buf.len();
        // SAFETY: `buf` and `len` describe a writable buffer of `len` bytes;
        // no new value is set.
        let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        if rc != 0 || len == 0 {
            return None;
        }
        let s = String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0').trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

/// The wall clock in milliseconds since the Unix epoch. Used only for the
/// replay window of signed requests and for display, never for a permit.
pub fn wall_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// The clocks a decision reads.
pub trait Clock: Send + Sync {
    /// The sleep-counting clock.
    fn now(&self) -> Duration;
    /// The boot identity.
    fn boot_id(&self) -> Option<String>;
    /// The wall clock, milliseconds.
    fn wall_ms(&self) -> i64;
}

/// The machine's clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        boot_now()
    }
    fn boot_id(&self) -> Option<String> {
        boot_id()
    }
    fn wall_ms(&self) -> i64 {
        wall_ms()
    }
}

/// A clock for tests: each part moves only when the test moves it.
#[derive(Clone, Debug)]
pub struct FakeClock(Arc<Mutex<Fake>>);

#[derive(Debug)]
struct Fake {
    now: Duration,
    wall_ms: i64,
    boot_id: Option<String>,
}

impl FakeClock {
    pub fn new(now: Duration, wall_ms: i64) -> Self {
        Self(Arc::new(Mutex::new(Fake { now, wall_ms, boot_id: Some("boot-1".into()) })))
    }
    /// Time passes: both clocks move by `d`.
    pub fn advance(&self, d: Duration) {
        let mut f = self.0.lock().unwrap();
        f.now += d;
        f.wall_ms += d.as_millis() as i64;
    }
    /// The wall clock is set by `delta_ms` (forward or back); the
    /// sleep-counting clock does not move.
    pub fn jump_wall(&self, delta_ms: i64) {
        self.0.lock().unwrap().wall_ms += delta_ms;
    }
    /// The machine reboots: a new boot id, the sleep-counting clock starts
    /// again at `uptime`, the wall clock moves by `elapsed`.
    pub fn reboot(&self, boot_id: &str, uptime: Duration, elapsed: Duration) {
        let mut f = self.0.lock().unwrap();
        f.boot_id = Some(boot_id.into());
        f.now = uptime;
        f.wall_ms += elapsed.as_millis() as i64;
    }
    pub fn set_boot_id(&self, id: Option<&str>) {
        self.0.lock().unwrap().boot_id = id.map(String::from);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        self.0.lock().unwrap().now
    }
    fn boot_id(&self) -> Option<String> {
        self.0.lock().unwrap().boot_id.clone()
    }
    fn wall_ms(&self) -> i64 {
        self.0.lock().unwrap().wall_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sleep-counting clock agrees with `Instant` while the machine does
    /// not sleep (fact F3): over about two seconds they differ by less than
    /// 50 ms. The real sleep test needs the machine to sleep and is an
    /// operator step (ADR-049 implementation notes, package S2).
    #[test]
    fn the_sleep_counting_clock_runs_with_instant_while_awake() {
        let (b0, i0) = (boot_now(), std::time::Instant::now());
        std::thread::sleep(Duration::from_millis(2000));
        let (db, di) = (boot_now() - b0, i0.elapsed());
        let diff = if db > di { db - di } else { di - db };
        assert!(diff < Duration::from_millis(50), "boot clock {db:?}, Instant {di:?}");
        assert!(db >= Duration::from_millis(1990));
    }

    #[test]
    fn the_boot_id_is_stable_within_a_boot() {
        let a = boot_id().expect("this platform reports a boot id");
        assert_eq!(boot_id().unwrap(), a);
        assert!(a.len() >= 16, "{a}");
    }

    #[test]
    fn the_fake_moves_its_clocks_separately() {
        let c = FakeClock::new(Duration::from_secs(100), 1_000_000);
        c.jump_wall(-50_000);
        assert_eq!((c.now(), c.wall_ms()), (Duration::from_secs(100), 950_000));
        c.advance(Duration::from_secs(1));
        assert_eq!((c.now(), c.wall_ms()), (Duration::from_secs(101), 951_000));
        c.reboot("boot-2", Duration::from_secs(5), Duration::from_secs(60));
        assert_eq!((c.now(), c.boot_id().as_deref()), (Duration::from_secs(5), Some("boot-2")));
    }
}
