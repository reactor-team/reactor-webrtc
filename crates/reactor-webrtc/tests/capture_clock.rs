//! Capture times at the crate's boundary: what `time_micros()` reads, what a
//! push hands libwebrtc, and what a sender transform reports back.
//!
//! On Apple platforms the engine clock is the device's uptime and the public
//! clock counts from the process's first use of it, starting at one hour. These
//! loopbacks check that every capture time a caller sees is on the public clock
//! and that a stamp from another clock still delivers its trailer exactly.
//! Elsewhere the two clocks are one.
//!
//! Some tests depend on what uses the clock first in their process, which holds
//! because `cargo nextest` runs each test in its own. Requires a native
//! libwebrtc (see build.rs):
//!
//! ```sh
//! REACTOR_WEBRTC_LIB_DIR=webrtc-build/out/mac-arm64-release/dist \
//!   cargo nextest run -p reactor-webrtc --test capture_clock
//! ```
#![cfg(have_libwebrtc)]

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_webrtc::{
    AudioFrame, AudioTrackOptions, AudioTrackSource, FrameAction, FrameDirection, FrameMetadata,
    FrameTransform, IceCandidate, MediaKind, PeerConnection, PeerConnectionFactory,
    PeerConnectionObserver, PeerConnectionState, PixelFormat, RtcConfiguration, StreamKind,
    TimingFrameInfo, TransceiverDirection, VideoFrame, VideoTrack,
};

// ── Shared test plumbing (mirrors the pattern in frame_metadata.rs) ──────────

#[derive(Default)]
struct Ice {
    q: Mutex<VecDeque<IceCandidate>>,
    connected: AtomicBool,
    recv: Mutex<Vec<reactor_webrtc::RemoteTrack>>,
}

fn make_peer(
    factory: &PeerConnectionFactory,
    config: &RtcConfiguration,
) -> (PeerConnection, Arc<Ice>) {
    let ice = Arc::new(Ice::default());
    let observer = PeerConnectionObserver::new()
        .on_ice_candidate({
            let s = ice.clone();
            move |c| s.q.lock().unwrap().push_back(c)
        })
        .on_connection_state_change({
            let s = ice.clone();
            move |state| {
                if state == PeerConnectionState::Connected {
                    s.connected.store(true, Ordering::SeqCst);
                }
            }
        })
        .on_track({
            let s = ice.clone();
            move |track| {
                s.recv.lock().unwrap().push(track);
            }
        });
    let pc = factory
        .create_peer_connection(config, observer)
        .expect("create pc");
    (pc, ice)
}

fn forward_ice(from: &Ice, to: &PeerConnection) {
    while let Some(c) = {
        let mut q = from.q.lock().unwrap();
        q.pop_front()
    } {
        let _ = to.add_ice_candidate(&c);
    }
}

/// Run the offer/answer exchange between two peers.
///
/// Nothing here mentions frame metadata: `create_offer` advertises it and
/// `create_answer` mirrors it.
fn negotiate(pc1: &PeerConnection, pc2: &PeerConnection) {
    let offer = pc1.create_offer().expect("offer");
    assert!(
        offer.declares_frame_metadata(),
        "create_offer must always advertise frame-metadata support"
    );
    pc1.set_local_description(&offer).expect("pc1 local");
    pc2.set_remote_description(&offer).expect("pc2 remote");

    let answer = pc2.create_answer().expect("answer");
    assert!(
        answer.declares_frame_metadata(),
        "the answer must mirror the offer's declaration"
    );
    pc2.set_local_description(&answer).expect("pc2 local");
    pc1.set_remote_description(&answer).expect("pc1 remote");
}

const W: u32 = 320;
const H: u32 = 240;

fn varying_bgra(seed: u8) -> Vec<u8> {
    let mut buf = vec![0x20u8; (W * H * 4) as usize];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (i as u8).wrapping_add(seed);
    }
    buf
}

// ── Loopbacks ─────────────────────────────────────────────────────────────────

const LIMIT: Duration = Duration::from_secs(20);

/// Push frames with a trailer, the i-th stamped `stamp(i)`, every 33 ms until
/// three trailers arrive. Returns the stamps pushed and the trailers received.
fn deliver_stamped(stamp: impl Fn(i64) -> i64 + Sync) -> (HashSet<u64>, Vec<FrameMetadata>) {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("stamped-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    negotiate(&pc1, &pc2);

    let pushed: Mutex<HashSet<u64>> = Mutex::default();
    let received: Arc<Mutex<Vec<FrameMetadata>>> = Arc::default();
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            let mut i = 0i64;
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let at = stamp(i);
                // What the trailer can carry: its field is unsigned.
                pushed.lock().unwrap().insert(at.max(0) as u64);
                video
                    .push_frame_with_metadata_at(
                        VideoFrame::new(&varying_bgra(seed), W, H),
                        b"stamped",
                        at,
                    )
                    .expect("push frame");
                i += 1;
                seed = seed.wrapping_add(7);
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        let mut recv_setup = false;
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);

            if !recv_setup {
                let tracks = s2.recv.lock().unwrap();
                if let Some(video) = tracks.iter().find_map(|t| t.as_video()) {
                    let out = received.clone();
                    video.on_frame(move |frame| {
                        if let Some(meta) = frame.metadata {
                            out.lock().unwrap().push(meta);
                        }
                    });
                    recv_setup = true;
                }
            }

            if received.lock().unwrap().len() >= 3 || start.elapsed() > LIMIT {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let pushed = pushed.into_inner().unwrap();
    let received = received.lock().unwrap().clone();
    (pushed, received)
}

/// Call `push(track, seed)` every 33 ms, with a seed that changes the picture,
/// until a sender transform has seen three video frames. Returns the
/// `capture_time_ms` of each frame it saw.
fn sent_video_capture_times(push: impl Fn(&VideoTrack, u8) + Sync) -> Vec<i64> {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("pushed-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    let seen: Arc<Mutex<Vec<i64>>> = Arc::default();
    let transform = FrameTransform::new({
        let seen = seen.clone();
        move |frame| {
            if frame.direction == FrameDirection::Send && frame.kind == MediaKind::Video {
                seen.lock().unwrap().push(frame.capture_time_ms);
            }
            FrameAction::Forward
        }
    });
    tx1.set_sender_transform(&transform)
        .expect("sender transform");

    negotiate(&pc1, &pc2);

    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                push(&video, seed);
                seed = seed.wrapping_add(7);
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            if seen.lock().unwrap().len() >= 3 || start.elapsed() > LIMIT {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let seen = seen.lock().unwrap().clone();
    seen
}

/// Push 10 ms of silence on a LocalPush audio track, the i-th block stamped
/// `stamp(i)`, until a sender transform has seen ten audio frames.
fn sent_audio_capture_times(stamp: impl Fn(i64) -> i64 + Sync) -> Vec<i64> {
    const RATE: u32 = 48_000;

    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let audio = factory
        .create_audio_track_with_options("pushed-audio", {
            let mut options = AudioTrackOptions::default();
            options.source = AudioTrackSource::LocalPush;
            options
        })
        .expect("audio track");

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Audio, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    tx1.set_track(&audio).expect("set track");

    let seen: Arc<Mutex<Vec<i64>>> = Arc::default();
    let transform = FrameTransform::new({
        let seen = seen.clone();
        move |frame| {
            if frame.direction == FrameDirection::Send && frame.kind == MediaKind::Audio {
                seen.lock().unwrap().push(frame.capture_time_ms);
            }
            FrameAction::Forward
        }
    });
    tx1.set_sender_transform(&transform)
        .expect("sender transform");

    negotiate(&pc1, &pc2);

    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let silence = vec![0i16; (RATE / 100) as usize];
            let mut i = 0i64;
            while !stop.load(Ordering::SeqCst) {
                audio
                    .push_frame_at(AudioFrame::new(&silence, RATE, 1), stamp(i))
                    .expect("push audio");
                i += 1;
                thread::sleep(Duration::from_millis(10));
            }
        });

        let start = Instant::now();
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            if seen.lock().unwrap().len() >= 10 || start.elapsed() > LIMIT {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let seen = seen.lock().unwrap().clone();
    seen
}

/// libwebrtc needs a few seconds of a two-way call to estimate the far clock.
const TWO_WAY_LIMIT: Duration = Duration::from_secs(40);

/// Both peers send video, so each can estimate the other's clock. Polls the
/// second peer's stats every 200 ms until its inbound video reports a timing
/// frame whose sender stamps have turned positive, and returns that frame.
fn a_timing_frame_with_positive_sender_stamps() -> Option<TimingFrameInfo> {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let video1 = factory.create_video_track("video-1").expect("video track");
    let video2 = factory.create_video_track("video-2").expect("video track");
    pc1.add_track(&video1).expect("add video 1");
    pc2.add_track(&video2).expect("add video 2");

    negotiate(&pc1, &pc2);

    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(seed);
                for video in [&video1, &video2] {
                    video
                        .push_frame(VideoFrame::new(&bgra, W, H))
                        .expect("push frame");
                }
                seed = seed.wrapping_add(7);
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        let found = loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            let timing = pc2
                .get_stats()
                .expect("stats")
                .inbound_rtp
                .into_iter()
                .find(|s| s.kind == StreamKind::Video)
                .and_then(|s| s.timing_frame)
                .filter(|t| t.sender.capture_ms > 0);
            if timing.is_some() || start.elapsed() > TWO_WAY_LIMIT {
                break timing;
            }
            thread::sleep(Duration::from_millis(200));
        };
        stop.store(true, Ordering::SeqCst);
        found
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

// Only the Apple-only tests use it.
#[cfg(target_vendor = "apple")]
const BASE_US: i64 = 3_600_000_000;
const MINUTE_MS: i64 = 60_000;

fn on_the_public_clock(capture_ms: i64) -> bool {
    capture_ms > 0 && (reactor_webrtc::time_micros() / 1000 - capture_ms).abs() < MINUTE_MS
}

/// Whether a reported capture millisecond is that of one of the stamps
/// `pushed`, in microseconds. On Apple platforms the conversion's offset is not
/// a whole number of milliseconds, so it can be the stamp's millisecond or the
/// next; elsewhere it is exactly the stamp's.
fn at_a_pushed_stamp(capture_ms: i64, pushed: &[i64]) -> bool {
    pushed
        .iter()
        .any(|&t| (0..=1).contains(&(capture_ms - t / 1000)))
}

#[cfg(target_vendor = "apple")]
#[test]
fn the_public_clock_counts_from_one_hour() {
    let reading = reactor_webrtc::time_micros();
    let hour_one = BASE_US - 1_000_000..BASE_US + 600_000_000;
    assert!(hour_one.contains(&reading), "{reading}");
}

#[test]
fn a_stamp_counted_from_zero_delivers_its_trailer_exactly() {
    // A stamp counted from zero, which is what the Reactor robot SDK sends.
    // This test must not read time_micros(): in its process the first use of
    // the clock is the conversion of a foreign stamp.
    let (pushed, received) = deliver_stamped(|i| 5_000 + i * 33_333);
    assert!(!received.is_empty(), "no trailer arrived within 20 s");
    for meta in &received {
        assert!(
            pushed.contains(&meta.capture_time_us),
            "{} was never pushed",
            meta.capture_time_us
        );
    }
}

#[cfg(target_vendor = "apple")]
#[test]
fn a_stamp_an_hour_ahead_delivers_its_trailer_exactly() {
    let base = reactor_webrtc::time_micros() + BASE_US;
    let (pushed, received) = deliver_stamped(|i| base + i * 33_333);
    assert!(!received.is_empty(), "no trailer arrived within 20 s");
    for meta in &received {
        assert!(
            pushed.contains(&meta.capture_time_us),
            "{} was never pushed",
            meta.capture_time_us
        );
    }
}

#[test]
fn every_way_of_pushing_reports_a_capture_time_on_the_public_clock() {
    // One loopback per case; every assertion message names its case.
    fn check(case: &str, push: impl Fn(&VideoTrack, u8) + Sync) {
        let seen = sent_video_capture_times(push);
        assert!(
            seen.len() >= 3,
            "{case}: {} frames seen: {seen:?}",
            seen.len()
        );
        assert!(
            seen.iter().all(|&ms| on_the_public_clock(ms)),
            "{case}: not on the public clock: {seen:?}"
        );
    }

    check("unstamped BGRA", |video, seed| {
        video
            .push_frame(VideoFrame::new(&varying_bgra(seed), W, H))
            .expect("unstamped BGRA");
    });
    check("stamped BGRA", |video, seed| {
        video
            .push_frame_at(
                VideoFrame::new(&varying_bgra(seed), W, H),
                reactor_webrtc::time_micros(),
            )
            .expect("stamped BGRA");
    });
    check("unstamped, with a trailer", |video, seed| {
        video
            .push_frame_with_metadata(VideoFrame::new(&varying_bgra(seed), W, H), b"x")
            .expect("unstamped, with a trailer");
    });
    check("stamped, with a trailer", |video, seed| {
        video
            .push_frame_with_metadata_at(
                VideoFrame::new(&varying_bgra(seed), W, H),
                b"x",
                reactor_webrtc::time_micros(),
            )
            .expect("stamped, with a trailer");
    });
    check("unstamped RGB24", |video, seed| {
        let rgb = &varying_bgra(seed)[..(W * H * 3) as usize];
        video
            .push_frame(VideoFrame::new(rgb, W, H).with_format(PixelFormat::Rgb24))
            .expect("unstamped RGB24");
    });
}

#[test]
fn stamped_audio_reports_a_capture_time_on_the_public_clock() {
    let seen = sent_audio_capture_times(|_| reactor_webrtc::time_micros());
    assert!(
        seen.len() >= 10 && seen.iter().all(|&ms| on_the_public_clock(ms)),
        "{seen:?}"
    );
}

#[cfg(target_vendor = "apple")]
#[test]
fn audio_stamped_from_another_clock_goes_unstamped() {
    let base = reactor_webrtc::time_micros() + BASE_US;
    let seen = sent_audio_capture_times(|i| base + i * 10_000);
    assert!(
        seen.len() >= 10 && seen.iter().all(|&ms| ms <= 0),
        "{seen:?}"
    );
}

#[test]
fn a_stamp_five_seconds_old_times_its_video_frame_at_the_stamp() {
    // Recent enough to be honoured, and old enough that a frame timed on
    // arrival would be seconds off. One loopback per case.
    fn check(case: &str, push: impl Fn(&VideoTrack, u8, i64) + Sync) {
        let t0 = reactor_webrtc::time_micros() - 5_000_000;
        let next = AtomicI64::new(0);
        let pushed: Mutex<Vec<i64>> = Mutex::default();
        let seen = sent_video_capture_times(|video, seed| {
            let at = t0 + next.fetch_add(1, Ordering::SeqCst) * 33_333;
            pushed.lock().unwrap().push(at);
            push(video, seed, at);
        });
        let pushed = pushed.into_inner().unwrap();
        assert!(!seen.is_empty(), "{case}: no frame seen within 20 s");
        for &ms in &seen {
            assert!(
                at_a_pushed_stamp(ms, &pushed),
                "{case}: {ms} is not a pushed stamp's millisecond; the first was {}: {seen:?}",
                t0 / 1000
            );
        }
    }

    check("BGRA", |video, seed, at| {
        video
            .push_frame_at(VideoFrame::new(&varying_bgra(seed), W, H), at)
            .expect("BGRA");
    });
    check("RGB24", |video, seed, at| {
        let rgb = &varying_bgra(seed)[..(W * H * 3) as usize];
        video
            .push_frame_at(
                VideoFrame::new(rgb, W, H).with_format(PixelFormat::Rgb24),
                at,
            )
            .expect("RGB24");
    });
    check("with a trailer", |video, seed, at| {
        video
            .push_frame_with_metadata_at(VideoFrame::new(&varying_bgra(seed), W, H), b"x", at)
            .expect("with a trailer");
    });
}

#[test]
fn a_stamp_five_seconds_old_times_its_audio_at_the_stamp() {
    let t0 = reactor_webrtc::time_micros() - 5_000_000;
    let pushed: Mutex<Vec<i64>> = Mutex::default();
    let seen = sent_audio_capture_times(|i| {
        let at = t0 + i * 10_000;
        pushed.lock().unwrap().push(at);
        at
    });
    let pushed = pushed.into_inner().unwrap();
    assert!(!seen.is_empty(), "no audio frame seen within 20 s");
    for &ms in &seen {
        assert!(
            at_a_pushed_stamp(ms, &pushed),
            "{ms} is not a pushed stamp's millisecond; the first was {}: {seen:?}",
            t0 / 1000
        );
    }
}

#[cfg(target_vendor = "apple")]
#[test]
fn a_stamp_counted_from_zero_times_a_frame_with_a_trailer_on_arrival() {
    let next = AtomicI64::new(0);
    let seen = sent_video_capture_times(|video, seed| {
        let at = 5_000 + next.fetch_add(1, Ordering::SeqCst) * 33_333;
        video
            .push_frame_with_metadata_at(VideoFrame::new(&varying_bgra(seed), W, H), b"x", at)
            .expect("push frame");
    });
    assert!(!seen.is_empty(), "no frame seen within 20 s");
    assert!(
        seen.iter().all(|&ms| on_the_public_clock(ms)),
        "not timed on arrival: {seen:?}"
    );
}

#[test]
fn in_a_two_way_call_the_senders_timing_stamps_are_on_the_public_clock() {
    // In a one-way call they never turn positive (stats.rs).
    let t = a_timing_frame_with_positive_sender_stamps()
        .expect("the sender's timing stamps did not turn positive within 40 s");
    let now_ms = reactor_webrtc::time_micros() / 1000;
    let s = t.sender;
    for stamp in [
        s.capture_ms,
        s.encode_start_ms,
        s.encode_finish_ms,
        s.packetization_finish_ms,
        s.pacer_exit_ms,
    ] {
        assert!(
            (now_ms - stamp).abs() < MINUTE_MS,
            "sender stamp {stamp}, now {now_ms}: {t:?}"
        );
    }
}
