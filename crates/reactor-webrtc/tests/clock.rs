//! The clock `time_micros()` reads, which is the engine's own.
//!
//! Requires a native libwebrtc (see build.rs). `cargo nextest` runs each test in
//! its own process, so a test's first reading is its process's first.
#![cfg(have_libwebrtc)]

use std::time::{Duration, Instant};

use reactor_webrtc::time_micros;

/// The device's uptime must not reach a reading: capture times and libwebrtc's
/// own wire fields derive from this clock.
#[cfg(target_vendor = "apple")]
#[test]
fn the_clock_counts_from_about_one_hour() {
    const HOUR_US: i64 = 3_600_000_000;
    const MINUTE_US: i64 = 60_000_000;
    let reading = time_micros();
    // The random offset is under a minute; the second one allows for a slow start.
    assert!(
        (HOUR_US..HOUR_US + 2 * MINUTE_US).contains(&reading),
        "{reading}"
    );
}

#[test]
fn the_clock_advances_in_real_time() {
    let (clock, wall) = (time_micros(), Instant::now());
    std::thread::sleep(Duration::from_millis(500));
    let (clock, wall) = (time_micros() - clock, wall.elapsed().as_micros() as i64);
    assert!(
        (clock - wall).abs() < 50_000,
        "the clock advanced {clock} µs in {wall} µs"
    );
}
