//! The two clocks this crate deals in.
//!
//! The engine clock is libwebrtc's monotonic clock; on Apple platforms it is
//! the device's uptime. The public clock is what `time_micros()` returns: the
//! engine clock on every other platform, and on Apple platforms a clock that
//! counts from the first time the process reads it, starting at one hour, so
//! no capture time exposes uptime. A follow-up, REA-9553, rebases the engine
//! clock itself, which removes the difference.

use std::sync::OnceLock;

/// The first reading of the public clock in a process, in microseconds.
pub(crate) const BASE_US: i64 = 3_600_000_000;
/// How old a stamp may be and still be honoured, in microseconds.
pub(crate) const WINDOW_US: i64 = 60_000_000;

/// The conversion between the public clock and the engine clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rebase {
    /// The public clock is the engine clock.
    Identity,
    /// `engine = public + shift_us`.
    Shifted { shift_us: i64 },
}

impl Rebase {
    /// For a process whose first engine reading was `origin_us`.
    /// `Identity` unless `rebased`.
    pub(crate) fn new(origin_us: i64, rebased: bool) -> Rebase {
        if rebased {
            Rebase::Shifted {
                shift_us: origin_us.saturating_sub(BASE_US),
            }
        } else {
            Rebase::Identity
        }
    }

    /// An engine reading, on the public clock.
    pub(crate) fn public_us(self, engine_us: i64) -> i64 {
        match self {
            Rebase::Identity => engine_us,
            Rebase::Shifted { shift_us } => engine_us.saturating_sub(shift_us),
        }
    }

    /// `Some(engine microseconds)`, or `None` for "on arrival".
    ///
    /// A declared capture time is honoured when, converted to the engine
    /// clock, it is positive, not after `engine_now_us`, and at most
    /// `WINDOW_US` before it.
    pub(crate) fn capture_us(self, declared_us: i64, engine_now_us: i64) -> Option<i64> {
        let shift_us = match self {
            Rebase::Identity => return Some(declared_us),
            Rebase::Shifted { shift_us } => shift_us,
        };
        let e = declared_us.saturating_add(shift_us);
        (0 < e && e <= engine_now_us && engine_now_us - e <= WINDOW_US).then_some(e)
    }

    /// An engine time in milliseconds, on the public clock. Zero and negative
    /// values are signals, not times, and pass through.
    pub(crate) fn public_ms(self, engine_ms: i64) -> i64 {
        match self {
            Rebase::Shifted { shift_us } if engine_ms > 0 => {
                engine_ms.saturating_sub(shift_us.div_euclid(1000))
            }
            _ => engine_ms,
        }
    }
}

/// The engine clock, in microseconds.
pub(crate) fn engine_now_us() -> i64 {
    // Safe: a pure clock read with no arguments.
    unsafe { reactor_webrtc_sys::reactor_webrtc_time_micros() }
}

/// The process's conversion. The first call takes the origin from
/// `origin_us`; later calls ignore it. A reader that races the first call can
/// see a value a few microseconds under `BASE_US`, and when a push, a sender
/// transform or a stats poll takes the origin first, the first reading is
/// above it; all share one shift.
fn process_rebase(origin_us: impl FnOnce() -> i64) -> Rebase {
    static REBASE: OnceLock<Rebase> = OnceLock::new();
    *REBASE.get_or_init(|| Rebase::new(origin_us(), cfg!(target_vendor = "apple")))
}

/// A reading of the public clock.
pub(crate) fn now_us() -> i64 {
    let engine = engine_now_us();
    process_rebase(|| engine).public_us(engine)
}

/// A declared capture time on the engine clock, or `None` for "on arrival".
pub(crate) fn engine_capture_us(declared_us: i64) -> Option<i64> {
    let engine = engine_now_us();
    process_rebase(|| engine).capture_us(declared_us, engine)
}

/// The process's conversion, taking the origin now if nothing has yet.
pub(crate) fn rebase() -> Rebase {
    process_rebase(engine_now_us)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 25 hours of uptime: the shift is exactly 24 hours.
    const LONG_UP: i64 = 90_000_000_000;
    /// 10 seconds of uptime: the shift is negative.
    const JUST_BOOTED: i64 = 10_000_000;

    fn shifted(origin_us: i64) -> Rebase {
        Rebase::new(origin_us, true)
    }

    #[test]
    fn the_shift_is_the_origin_less_the_base() {
        assert_eq!(
            shifted(LONG_UP),
            Rebase::Shifted {
                shift_us: 86_400_000_000
            }
        );
        assert_eq!(
            shifted(JUST_BOOTED),
            Rebase::Shifted {
                shift_us: -3_590_000_000
            }
        );
        assert_eq!(Rebase::new(LONG_UP, false), Rebase::Identity);
    }

    #[test]
    fn the_first_reading_is_the_base() {
        for origin in [LONG_UP, JUST_BOOTED, 90_000_000_123] {
            assert_eq!(shifted(origin).public_us(origin), BASE_US);
        }
    }

    #[test]
    fn a_reading_converts_back_to_the_engine_time_it_was_read_at() {
        for origin in [LONG_UP, JUST_BOOTED] {
            let r = shifted(origin);
            let read_at = origin + 5_000_000;
            let reading = r.public_us(read_at);
            assert_eq!(reading, BASE_US + 5_000_000);
            assert_eq!(r.capture_us(reading, read_at + 1_000), Some(read_at));
        }
    }

    #[test]
    fn a_stamp_from_another_clock_is_timed_on_arrival() {
        let r = shifted(LONG_UP);
        let now = LONG_UP + 5_000_000;
        let reading = r.public_us(now);
        assert_eq!(r.capture_us(reading + 1, now), None, "ahead of now");
        assert_eq!(
            r.capture_us(reading - WINDOW_US - 1, now),
            None,
            "over a minute old"
        );
        assert_eq!(
            r.capture_us(reading + 3_600_000_000, now),
            None,
            "an hour ahead"
        );
        assert_eq!(r.capture_us(5_000, now), None, "counted from zero");
        for non_positive in [0, -1, i64::MIN] {
            assert_eq!(r.capture_us(non_positive, now), None);
            let booted = shifted(JUST_BOOTED);
            assert_eq!(
                booted.capture_us(non_positive, JUST_BOOTED + 5_000_000),
                None
            );
        }
    }

    #[test]
    fn the_rules_edges_are_inclusive() {
        let r = shifted(LONG_UP);
        let now = LONG_UP + 120_000_000;
        let reading = r.public_us(now);
        assert_eq!(r.capture_us(reading, now), Some(now));
        assert_eq!(
            r.capture_us(reading - WINDOW_US, now),
            Some(now - WINDOW_US)
        );
        // `0 < e` can only decide in the first minute after boot.
        let r = shifted(JUST_BOOTED);
        assert_eq!(
            r.capture_us(3_590_000_000, 20_000_000),
            None,
            "converts to zero"
        );
        assert_eq!(r.capture_us(3_590_000_001, 20_000_000), Some(1));
    }

    #[test]
    fn public_ms_leaves_signals_alone_and_preserves_differences() {
        for r in [shifted(90_000_000_123), shifted(JUST_BOOTED + 123)] {
            for signal in [0, -1, -123_456] {
                assert_eq!(r.public_ms(signal), signal);
            }
            assert_eq!(r.public_ms(90_000_500) - r.public_ms(90_000_100), 400);
        }
        assert_eq!(shifted(LONG_UP).public_ms(90_000_000), 3_600_000);
        // shift_ms is floor(shift / 1000), not a truncation toward zero.
        assert_eq!(shifted(BASE_US + 1_999).public_ms(10), 9);
        assert_eq!(shifted(BASE_US - 1).public_ms(10), 11);
    }

    #[test]
    fn with_no_shift_every_rule_returns_its_input() {
        let r = Rebase::Identity;
        for x in [i64::MIN, -1, 0, 1, BASE_US, i64::MAX] {
            assert_eq!(r.public_us(x), x);
            assert_eq!(r.capture_us(x, 1_000), Some(x));
            assert_eq!(r.public_ms(x), x);
        }
    }

    #[test]
    fn extreme_inputs_do_not_overflow() {
        for origin in [i64::MIN, -1, 0, JUST_BOOTED, LONG_UP, i64::MAX] {
            let r = shifted(origin);
            for x in [i64::MIN, -1, 0, 1, i64::MAX] {
                let _ = (r.public_us(x), r.public_ms(x));
                for now in [i64::MIN, 0, LONG_UP, i64::MAX] {
                    let _ = r.capture_us(x, now);
                }
            }
        }
        assert_eq!(shifted(LONG_UP).capture_us(i64::MAX, LONG_UP), None);
        assert_eq!(shifted(JUST_BOOTED).capture_us(i64::MIN, JUST_BOOTED), None);
    }

    // The three below read the real clocks. nextest gives each its own process.

    #[test]
    fn the_public_clock_lands_on_the_engines_present() {
        let reading = now_us();
        let engine = engine_capture_us(reading).expect("a fresh reading is honoured");
        let lag = engine_now_us() - engine;
        assert!((0..1_000_000).contains(&lag), "lag {lag} µs");
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn the_clock_is_rebased_on_apple_platforms() {
        let reading = now_us();
        let hour_one = BASE_US - 1_000_000..BASE_US + 600_000_000;
        assert!(hour_one.contains(&reading), "{reading}");
        assert!(matches!(rebase(), Rebase::Shifted { .. }));
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn the_clock_is_the_engines_everywhere_else() {
        let before = engine_now_us();
        let reading = now_us();
        assert!(before <= reading && reading <= engine_now_us());
        assert_eq!(rebase(), Rebase::Identity);
    }
}
