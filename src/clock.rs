//! The server's notion of "now".
//!
//! Normally this is just the wall clock. Built with the `sim-clock` feature
//! (never for production), the admin API's `POST /clock` can move it, so the
//! usability-study simulation in `study/` can replay a whole year of parties
//! in a few minutes: RSVP deadlines, "past events" and comment times all
//! follow the simulated date.

use jiff::Timestamp;

#[cfg(feature = "sim-clock")]
static OFFSET_NANOS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// The current time (shifted when a simulation has moved the clock).
pub fn now() -> Timestamp {
    #[cfg(feature = "sim-clock")]
    {
        let offset = OFFSET_NANOS.load(std::sync::atomic::Ordering::Relaxed);
        let shifted = Timestamp::now().as_nanosecond() + i128::from(offset);
        if let Ok(ts) = Timestamp::from_nanosecond(shifted) {
            return ts;
        }
    }
    Timestamp::now()
}

/// Moves the clock so that `now()` returns `target` from this moment on
/// (time keeps flowing from there).
#[cfg(feature = "sim-clock")]
pub fn set(target: Timestamp) {
    let offset = target.as_nanosecond() - Timestamp::now().as_nanosecond();
    let offset = offset.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    OFFSET_NANOS.store(offset, std::sync::atomic::Ordering::Relaxed);
}
