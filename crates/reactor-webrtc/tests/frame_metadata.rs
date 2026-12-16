//! End-to-end tests for per-frame metadata (packet trailer).
//!
//! Requires a native libwebrtc (see build.rs):
//!
//! ```sh
//! REACTOR_WEBRTC_LIB_DIR=webrtc-build/out/mac-arm64-release/dist \
//!   cargo test -p reactor-webrtc --test frame_metadata -- --nocapture
//! ```
#![cfg(have_libwebrtc)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_webrtc::{
    EncodedVideoFrame, FrameAction, FrameDirection, FrameMetadata, FrameTransform, IceCandidate,
    LocalVideoTrack, MediaKind, PeerConnection, PeerConnectionFactory, PeerConnectionObserver,
    PeerConnectionState, PreEncodedOptions, RtcConfiguration, TrackVideoEncoder,
    TransceiverDirection, VideoTrackOptions,
};

// ── Shared test plumbing (mirrors the pattern in encoded_transform.rs) ────────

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
/// `create_answer` mirrors it. The same declared bytes go to
/// `set_local_description`, so this also covers libwebrtc accepting our unknown
/// extmap URI in a *local* description.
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

/// Run the exchange with a peer that does not understand frame metadata.
///
/// `pc2` is still a reactor-webrtc connection, so its answer would normally
/// mirror ours; stripping the declaration from what it receives makes it behave
/// like a peer built before the capability existed.
fn negotiate_with_legacy_peer(pc1: &PeerConnection, pc2: &PeerConnection) {
    let offer = pc1.create_offer().expect("offer");
    pc1.set_local_description(&offer).expect("pc1 local");
    pc2.set_remote_description(&strip_frame_metadata(&offer))
        .expect("pc2 remote");

    let answer = pc2.create_answer().expect("answer");
    assert!(
        !answer.declares_frame_metadata(),
        "an offer with no declaration must produce an answer with none"
    );
    pc2.set_local_description(&answer).expect("pc2 local");
    pc1.set_remote_description(&answer).expect("pc1 remote");
}

/// Drop the frame-metadata declaration.
fn strip_frame_metadata(
    sdp: &reactor_webrtc::SessionDescription,
) -> reactor_webrtc::SessionDescription {
    let prefix = format!("a={}:", reactor_webrtc::FRAME_METADATA_ATTRIBUTE);
    let kept: String = sdp
        .sdp
        .lines()
        .filter(|l| !l.starts_with(prefix.as_str()))
        .map(|l| format!("{l}\r\n"))
        .collect();
    reactor_webrtc::SessionDescription {
        kind: sdp.kind,
        sdp: kept,
    }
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

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Sender pushes frames with `user_data`; receiver transform strips the
/// trailer and delivers `FrameMetadata` via `VideoFrame::metadata`.
/// Verifies `user_data`, monotonically-increasing `frame_id`, and a non-zero
/// `capture_time_us`.
#[test]
fn frame_metadata_roundtrip() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("meta-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    // Nothing is attached by hand: negotiate() advertises the capability, the
    // answer mirrors it, and set_remote_description installs both transforms.
    negotiate(&pc1, &pc2);
    assert!(pc1.frame_metadata_gate().is_open());

    let received: Arc<Mutex<Vec<FrameMetadata>>> = Arc::new(Mutex::new(Vec::new()));
    let user_data: &[u8] = b"reactor-meta-e2e";
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(seed);
                video
                    .push_frame_with_metadata(
                        reactor_webrtc::VideoFrame::new(&bgra, W, H),
                        user_data,
                    )
                    .expect("push frame");
                seed = seed.wrapping_add(7);
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        let mut recv_setup = false;

        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);

            // Wire up the receiver once the remote track arrives via on_track.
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

            if received.lock().unwrap().len() >= 3 || start.elapsed() > Duration::from_secs(20) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let metas = received.lock().unwrap().clone();
    assert!(!metas.is_empty(), "no metadata received within 20 s");

    for (i, meta) in metas.iter().enumerate() {
        assert_eq!(
            meta.user_data, user_data,
            "user_data mismatch on sample {i}"
        );
        assert!(meta.frame_id > 0, "frame_id must be non-zero (sample {i})");
        assert!(
            meta.capture_time_us > 0,
            "capture_time_us must be non-zero (sample {i})"
        );
    }

    let ids: Vec<u64> = metas.iter().map(|m| m.frame_id).collect();
    for w in ids.windows(2) {
        assert!(
            w[1] > w[0],
            "frame_ids not monotonically increasing: {ids:?}"
        );
    }

    println!(
        "frame_metadata_roundtrip ✅  — {} metadata frames received",
        metas.len()
    );
}

/// A stamp from a clock ahead of the engine's, such as host time on Apple
/// platforms, reaches the far end exactly. libwebrtc moves such a frame's own
/// capture time to the present, which must not cost it the trailer.
#[test]
fn a_stamp_ahead_of_the_clock_delivers_its_trailer_exactly() {
    const DAY_US: i64 = 86_400_000_000;

    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();
    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("ahead-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");
    negotiate(&pc1, &pc2);

    let received: Arc<Mutex<Vec<u64>>> = Arc::default();
    let mut pushed = Vec::new();
    let mut recv_setup = false;
    let start = Instant::now();
    while received.lock().unwrap().len() < 3 && start.elapsed() < Duration::from_secs(20) {
        forward_ice(&s1, &pc2);
        forward_ice(&s2, &pc1);
        if !recv_setup {
            let tracks = s2.recv.lock().unwrap();
            if let Some(remote) = tracks.iter().find_map(|t| t.as_video()) {
                let out = received.clone();
                remote.on_frame(move |frame| {
                    if let Some(meta) = frame.metadata {
                        out.lock().unwrap().push(meta.capture_time_us);
                    }
                });
                recv_setup = true;
            }
        }

        let stamp = reactor_webrtc::time_micros() + DAY_US;
        let bgra = varying_bgra(pushed.len() as u8);
        pushed.push(stamp as u64);
        video
            .push_frame_with_metadata_at(
                reactor_webrtc::VideoFrame::new(&bgra, W, H),
                b"ahead",
                stamp,
            )
            .expect("push frame");
        thread::sleep(Duration::from_millis(33));
    }

    let received = received.lock().unwrap().clone();
    assert!(received.len() >= 3, "trailers received: {received:?}");
    for stamp in &received {
        assert!(pushed.contains(stamp), "{stamp} was never pushed");
    }
}

/// Full E2E for `EncodedVideoTrack::push_encoded_frame_with_metadata`.
///
/// Phase 1: capture a real VP8 key frame from a standard BGRA loopback via a
/// sender FrameTransform.  Phase 2: replay those bytes via an `EncodedVideoTrack`
/// with `sender_metadata_transform` attached; verify that the receiver's
/// `on_video_frame` delivers `FrameMetadata` with the expected `user_data`,
/// non-zero `frame_id`, and monotonically increasing `frame_id`s.
#[test]
fn encoded_frame_metadata_roundtrip() {
    let config = RtcConfiguration::default();

    // ── Phase 1: capture a VP8 key frame ─────────────────────────────────────
    let kf_bytes: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    {
        let factory = PeerConnectionFactory::builder().build().expect("factory");
        let (pc1, s1) = make_peer(&factory, &config);
        let (pc2, s2) = make_peer(&factory, &config);

        let tx1 = pc1
            .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
            .expect("tx");
        let video = factory
            .create_video_track("cap-video")
            .expect("video track");
        tx1.set_track(&video).expect("set track");

        let kf = kf_bytes.clone();
        let cap_tf = FrameTransform::new(move |frame| {
            if frame.direction == FrameDirection::Send && frame.is_key_frame {
                let mut g = kf.lock().unwrap();
                if g.is_none() {
                    *g = Some(frame.data.to_vec());
                }
            }
            FrameAction::Forward
        });
        tx1.set_sender_transform(&cap_tf)
            .expect("capture transform");

        // No metadata in this phase — just capturing encoded bytes.
        negotiate(&pc1, &pc2);

        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut seed = 0u8;
                while !stop.load(Ordering::SeqCst) {
                    let bgra = varying_bgra(seed);
                    video
                        .push_frame(reactor_webrtc::VideoFrame::new(&bgra, W, H))
                        .expect("push frame");
                    seed = seed.wrapping_add(7);
                    thread::sleep(Duration::from_millis(33));
                }
            });
            let start = Instant::now();
            loop {
                forward_ice(&s1, &pc2);
                forward_ice(&s2, &pc1);
                if kf_bytes.lock().unwrap().is_some() || start.elapsed() > Duration::from_secs(10) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            stop.store(true, Ordering::SeqCst);
        });
        drop(cap_tf);
    } // pc1, pc2, video drop here; factory drops here

    let vp8_bytes = kf_bytes
        .lock()
        .unwrap()
        .clone()
        .expect("no VP8 key frame captured in phase 1");

    // ── Phase 2: replay with metadata via a pre-encoded video track ──────────
    let factory2 = PeerConnectionFactory::builder().build().expect("factory2");
    let enc_track = {
        let mut options = VideoTrackOptions::default();
        options.encoder = Some(TrackVideoEncoder::PreEncoded(PreEncodedOptions::new(W, H)));
        match factory2
            .create_video_track_with_options("enc-meta", options)
            .expect("encoded track")
        {
            LocalVideoTrack::Encoded(t) => t,
            LocalVideoTrack::Raw(_) => panic!("expected a pre-encoded track"),
        }
    };

    let (pc3, s3) = make_peer(&factory2, &config);
    let (pc4, s4) = make_peer(&factory2, &config);

    let tx3 = pc3
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("tx3");
    tx3.set_track(enc_track.track()).expect("set track");

    // The FIFO source EncodedVideoTrack registered for this native track is what
    // the installed transform finds — no wiring here.
    negotiate(&pc3, &pc4);

    let received: Arc<Mutex<Vec<FrameMetadata>>> = Arc::new(Mutex::new(Vec::new()));
    let user_data: &[u8] = b"enc-meta-e2e";
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                enc_track
                    .push_frame_with_metadata(
                        EncodedVideoFrame {
                            data: vp8_bytes.clone(),
                            is_key_frame: true,
                            width: W,
                            height: H,
                            rtp_timestamp: 0,
                        },
                        user_data,
                    )
                    .expect("push frame");
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        let mut recv_setup = false;

        loop {
            forward_ice(&s3, &pc4);
            forward_ice(&s4, &pc3);

            if !recv_setup {
                let tracks = s4.recv.lock().unwrap();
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

            if received.lock().unwrap().len() >= 3 || start.elapsed() > Duration::from_secs(20) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let metas = received.lock().unwrap().clone();
    assert!(!metas.is_empty(), "no metadata received within 20 s");

    for (i, meta) in metas.iter().enumerate() {
        assert_eq!(
            meta.user_data, user_data,
            "user_data mismatch on sample {i}"
        );
        assert!(meta.frame_id > 0, "frame_id must be non-zero (sample {i})");
        assert!(
            meta.capture_time_us > 0,
            "capture_time_us must be non-zero (sample {i})"
        );
    }

    let ids: Vec<u64> = metas.iter().map(|m| m.frame_id).collect();
    for w in ids.windows(2) {
        assert!(
            w[1] > w[0],
            "frame_ids not monotonically increasing: {ids:?}"
        );
    }

    println!(
        "encoded_frame_metadata_roundtrip ✅  — {} metadata frames received",
        metas.len()
    );
}

/// Against a peer that never declares the capability, no trailer reaches the wire
/// at all — asserted on the encoded bytes, not on the absence of decoded metadata.
///
/// This is what the gate is for: `push_video_frame_with_metadata` keeps being
/// called, and the push site has no way to know the far end would not strip. The
/// receiver here installs its own `FrameTransform` to inspect the payload, which
/// is also how the assertion stays honest — with no declaration there is no strip
/// transform, so "metadata is None" would be true whether or not a trailer was
/// appended.
#[test]
fn legacy_peer_gets_no_trailer() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("legacy-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    negotiate_with_legacy_peer(&pc1, &pc2);
    assert!(
        !pc1.frame_metadata_gate().is_open(),
        "gate must stay closed when the answer does not declare support"
    );

    let rx2 = pc2
        .transceivers()
        .into_iter()
        .find(|t| t.kind() == MediaKind::Video)
        .expect("pc2 video transceiver");

    let seen = Arc::new(Mutex::new(0usize));
    let trailers = Arc::new(Mutex::new(0usize));
    let inspect = FrameTransform::new({
        let seen = seen.clone();
        let trailers = trailers.clone();
        move |frame| {
            if frame.direction == FrameDirection::Receive {
                *seen.lock().unwrap() += 1;
                if frame.data.ends_with(b"RXMT") {
                    *trailers.lock().unwrap() += 1;
                }
            }
            FrameAction::Forward
        }
    });
    rx2.set_receiver_transform(&inspect)
        .expect("inspect transform");

    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(seed);
                video
                    .push_frame_with_metadata(
                        reactor_webrtc::VideoFrame::new(&bgra, W, H),
                        b"must-not-ship",
                    )
                    .expect("push frame");
                seed = seed.wrapping_add(7);
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            if *seen.lock().unwrap() >= 5 || start.elapsed() > Duration::from_secs(20) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let frames = *seen.lock().unwrap();
    let tagged = *trailers.lock().unwrap();
    assert!(frames > 0, "no encoded frames arrived within 20 s");
    assert_eq!(
        tagged, 0,
        "{tagged} of {frames} encoded frames carried a trailer with the gate closed"
    );

    println!("legacy_peer_gets_no_trailer ✅  — {frames} frames, 0 trailers");
}

/// A caller's own sender transform and the metadata trailer work on the same
/// transceiver.
///
/// libwebrtc gives a sender one `SetFrameTransformer` slot, so this is only
/// expressible because the crate owns that slot and composes: the caller's callback
/// runs first, on the bytes the encoder produced, and the trailer is appended after.
/// Both observations are checked — the callback ran, *and* the receiver decoded
/// metadata. The callback also rewrites the payload, and the metadata step has to
/// build on the rewrite rather than on the bytes the callback was handed: the
/// sender's marker must reach the receiver ahead of the trailer, and the
/// receiver's own rewrite (taking the marker back out) must survive the strip.
#[test]
fn caller_transform_and_metadata_compose_on_one_sender() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("composed-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    const MARKER: &[u8] = b"CALR";

    // What the caller sees must be the encoder's output, with no trailer yet.
    let ran = Arc::new(AtomicBool::new(false));
    let saw_trailer = Arc::new(AtomicBool::new(false));
    let mine = FrameTransform::new({
        let ran = ran.clone();
        let saw_trailer = saw_trailer.clone();
        move |frame| {
            if frame.direction == FrameDirection::Send {
                ran.store(true, Ordering::SeqCst);
                if frame.data.ends_with(b"RXMT") {
                    saw_trailer.store(true, Ordering::SeqCst);
                }
                let mut out = frame.data.to_vec();
                out.extend_from_slice(MARKER);
                frame.replace_data(&out);
            }
            FrameAction::Forward
        }
    });
    tx1.set_sender_transform(&mine).expect("my transform");

    negotiate(&pc1, &pc2);
    assert!(pc1.frame_metadata_gate().is_open());

    // Count received frames whose payload ends in the sender's marker, then
    // remove it before the strip step runs.
    let rx2 = pc2
        .transceivers()
        .into_iter()
        .find(|t| t.kind() == MediaKind::Video)
        .expect("pc2 video transceiver");
    let marked = Arc::new(AtomicU32::new(0));
    let unmark = FrameTransform::new({
        let marked = marked.clone();
        move |frame| {
            if let Some((_, payload)) =
                reactor_webrtc::metadata::decode_and_strip_trailer(frame.data)
            {
                if let Some(original) = payload.strip_suffix(MARKER) {
                    marked.fetch_add(1, Ordering::SeqCst);
                    let mut out = original.to_vec();
                    out.extend_from_slice(&frame.data[payload.len()..]);
                    frame.replace_data(&out);
                }
            }
            FrameAction::Forward
        }
    });
    rx2.set_receiver_transform(&unmark)
        .expect("unmark transform");

    let received: Arc<Mutex<Vec<FrameMetadata>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(seed);
                video
                    .push_frame_with_metadata(
                        reactor_webrtc::VideoFrame::new(&bgra, W, H),
                        b"composed",
                    )
                    .expect("push frame");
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
            if received.lock().unwrap().len() >= 2 || start.elapsed() > Duration::from_secs(20) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    assert!(
        ran.load(Ordering::SeqCst),
        "the caller's sender transform never ran"
    );
    assert!(
        !saw_trailer.load(Ordering::SeqCst),
        "the caller's transform saw a trailer — it must run before the metadata step"
    );
    let metas = received.lock().unwrap().clone();
    assert!(
        !metas.is_empty(),
        "no metadata arrived — composing dropped the metadata step"
    );
    assert_eq!(metas[0].user_data, b"composed");
    assert!(
        marked.load(Ordering::SeqCst) > 0,
        "the sender's rewrite never reached the wire — the trailer was appended to the original payload"
    );

    println!(
        "caller_transform_and_metadata_compose_on_one_sender ✅  — {} metadata frames",
        metas.len()
    );
}

/// `RtcConfiguration::frame_metadata = false` keeps the capability out of the SDP
/// and off the wire, on a connection that is otherwise identical.
#[test]
fn disabled_frame_metadata_never_negotiates() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let off = RtcConfiguration {
        frame_metadata: false,
        ..Default::default()
    };
    let on = RtcConfiguration::default();

    // Offerer disabled: it does not advertise, so the answerer has nothing to
    // mirror even though the answerer has the capability on.
    let (pc1, _s1) = make_peer(&factory, &off);
    let (pc2, _s2) = make_peer(&factory, &on);
    pc1.add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("tx");

    let offer = pc1.create_offer().expect("offer");
    assert!(
        !offer.declares_frame_metadata(),
        "a disabled connection must not advertise the capability"
    );
    pc1.set_local_description(&offer).expect("pc1 local");
    pc2.set_remote_description(&offer).expect("pc2 remote");
    let answer = pc2.create_answer().expect("answer");
    assert!(!answer.declares_frame_metadata());
    pc2.set_local_description(&answer).expect("pc2 local");
    pc1.set_remote_description(&answer).expect("pc1 remote");
    assert!(!pc1.frame_metadata_gate().is_open());
    assert!(!pc2.frame_metadata_gate().is_open());

    // Answerer disabled: the offer declares, but it must not mirror.
    let (pc3, _s3) = make_peer(&factory, &on);
    let (pc4, _s4) = make_peer(&factory, &off);
    pc3.add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("tx");

    let offer = pc3.create_offer().expect("offer3");
    assert!(offer.declares_frame_metadata());
    pc3.set_local_description(&offer).expect("pc3 local");
    pc4.set_remote_description(&offer).expect("pc4 remote");
    let answer = pc4.create_answer().expect("answer3");
    assert!(
        !answer.declares_frame_metadata(),
        "a disabled answerer must not mirror the offer's declaration"
    );
    assert!(!pc4.frame_metadata_gate().is_open());
    pc4.set_local_description(&answer).expect("pc4 local");
    pc3.set_remote_description(&answer).expect("pc3 remote");
    assert!(
        !pc3.frame_metadata_gate().is_open(),
        "an unmirrored offer must leave the offerer's gate shut"
    );

    println!("disabled_frame_metadata_never_negotiates ✅");
}

/// The answerer attaches its outbound track *after* applying the offer, and
/// metadata still flows.
///
/// This is the order a server-side peer actually uses — apply the offer, attach
/// tracks, answer — and it is not the order the install can assume. When the offer
/// armed the gate, the sender had no track to find metadata state on; the install
/// has to run again once the answer is set locally. Regression test for exactly
/// that: found by reactor-runtime's loopback, where metadata silently never
/// arrived.
#[test]
fn answerer_attaching_its_track_after_the_offer_still_sends_metadata() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (offerer, s1) = make_peer(&factory, &config);
    let (answerer, s2) = make_peer(&factory, &config);

    // The offerer only receives; the answerer is the one that sends metadata.
    offerer
        .add_transceiver(MediaKind::Video, TransceiverDirection::RecvOnly)
        .expect("recv transceiver");

    let offer = offerer.create_offer().expect("offer");
    offerer
        .set_local_description(&offer)
        .expect("offerer local");
    answerer
        .set_remote_description(&offer)
        .expect("answerer remote");

    // Only now — after the offer has been applied — does the answerer attach the
    // track its sender will use.
    let video = factory
        .create_video_track("late-video")
        .expect("video track");
    let tx = answerer
        .transceivers()
        .into_iter()
        .find(|t| t.kind() == MediaKind::Video)
        .expect("answerer video transceiver");
    tx.set_track(&video).expect("set track");
    tx.set_direction(TransceiverDirection::SendOnly)
        .expect("send only");

    let answer = answerer.create_answer().expect("answer");
    answerer
        .set_local_description(&answer)
        .expect("answerer local");
    offerer
        .set_remote_description(&answer)
        .expect("offerer remote");
    assert!(answerer.frame_metadata_gate().is_open());

    let received: Arc<Mutex<Vec<FrameMetadata>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(seed);
                video
                    .push_frame_with_metadata(
                        reactor_webrtc::VideoFrame::new(&bgra, W, H),
                        b"late-attach",
                    )
                    .expect("push frame");
                seed = seed.wrapping_add(7);
                thread::sleep(Duration::from_millis(33));
            }
        });

        let start = Instant::now();
        let mut recv_setup = false;
        loop {
            forward_ice(&s2, &offerer);
            forward_ice(&s1, &answerer);
            if !recv_setup {
                let tracks = s1.recv.lock().unwrap();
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
            if received.lock().unwrap().len() >= 2 || start.elapsed() > Duration::from_secs(20) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let metas = received.lock().unwrap().clone();
    assert!(
        !metas.is_empty(),
        "no metadata arrived — the install did not pick up a track attached after \
         the offer was applied"
    );
    assert_eq!(metas[0].user_data, b"late-attach");

    println!(
        "answerer_attaching_its_track_after_the_offer_still_sends_metadata ✅  — {} frames",
        metas.len()
    );
}

// ── Per-track flag + factory kill switch (REA-5614) ─────────────────────────

/// Per-track gate: on one negotiated connection, the track created with
/// `frame_metadata` off drops its `user_data` while its sibling's metadata
/// flows. SDP stays session-level — both directions negotiate the capability.
#[test]
fn per_track_metadata_flag_gates_trailer() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();
    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let meta_track = factory
        .create_video_track("meta-on")
        .expect("meta-on track");
    let LocalVideoTrack::Raw(plain_track) = factory
        .create_video_track_with_options("meta-off", {
            let mut options = VideoTrackOptions::default();
            options.frame_metadata = Some(false);
            options
        })
        .expect("meta-off track")
    else {
        panic!("meta-off must come back raw");
    };

    for t in [&meta_track, &plain_track] {
        let tx = pc1
            .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
            .expect("tx");
        tx.set_track(t).expect("set track");
    }

    negotiate(&pc1, &pc2);
    assert!(
        pc1.frame_metadata_gate().is_open(),
        "capability should still negotiate — session-level SDP is untouched"
    );

    let on_frames = Arc::new(AtomicU32::new(0));
    let on_meta = Arc::new(AtomicU32::new(0));
    let off_frames = Arc::new(AtomicU32::new(0));
    let off_meta = Arc::new(AtomicU32::new(0));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(0);
                meta_track
                    .push_frame_with_metadata(reactor_webrtc::VideoFrame::new(&bgra, W, H), b"on")
                    .expect("push on");
                plain_track
                    .push_frame_with_metadata(reactor_webrtc::VideoFrame::new(&bgra, W, H), b"off")
                    .expect("push off (user_data silently dropped)");
                thread::sleep(Duration::from_millis(33));
            }
        });

        let timed_out = Instant::now() + Duration::from_secs(20);
        let mut wired = false;
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            if !wired {
                let tracks = s2.recv.lock().unwrap();
                if tracks.len() >= 2 {
                    for (idx, t) in tracks.iter().enumerate() {
                        if let Some(v) = t.as_video() {
                            let (on_f, on_m, off_f, off_m) = (
                                on_frames.clone(),
                                on_meta.clone(),
                                off_frames.clone(),
                                off_meta.clone(),
                            );
                            v.on_frame(move |f| {
                                if idx == 0 {
                                    on_f.fetch_add(1, Ordering::SeqCst);
                                    if f.metadata.is_some() {
                                        on_m.fetch_add(1, Ordering::SeqCst);
                                    }
                                } else {
                                    off_f.fetch_add(1, Ordering::SeqCst);
                                    if f.metadata.is_some() {
                                        off_m.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            });
                        }
                    }
                    wired = true;
                }
            }
            let done =
                on_frames.load(Ordering::SeqCst) >= 2 && off_frames.load(Ordering::SeqCst) >= 2;
            if done || Instant::now() > timed_out {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    assert!(
        on_frames.load(Ordering::SeqCst) > 0,
        "no meta-on frames decoded"
    );
    assert!(
        off_frames.load(Ordering::SeqCst) > 0,
        "no meta-off frames decoded"
    );
    assert!(
        on_meta.load(Ordering::SeqCst) > 0,
        "meta-on track's metadata never arrived"
    );
    assert_eq!(
        off_meta.load(Ordering::SeqCst),
        0,
        "the meta-off track must not emit metadata"
    );
    println!("per-track metadata flag ✅");
}

/// Factory kill switch: `with_metadata(false)` makes every connection behave
/// like one configured with `frame_metadata` off — video flows, trailers
/// don't, whatever any per-PC config says.
#[test]
fn factory_metadata_kill_switch_blocks_everything() {
    let factory = PeerConnectionFactory::builder()
        .with_metadata(false)
        .build()
        .expect("factory");

    let config = RtcConfiguration::default(); // frame_metadata: true here — factory wins
    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("tx");
    let video = factory
        .create_video_track("meta-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    // Plain offer/answer — `negotiate()` asserts the capability is advertised,
    // and here the whole point is that it isn't.
    {
        let offer = pc1.create_offer().expect("offer");
        assert!(
            !offer.declares_frame_metadata(),
            "kill switch must keep the capability out of the offer"
        );
        pc1.set_local_description(&offer).expect("pc1 local");
        pc2.set_remote_description(&offer).expect("pc2 remote");
        let answer = pc2.create_answer().expect("answer");
        assert!(
            !answer.declares_frame_metadata(),
            "kill switch must keep the capability out of the answer"
        );
        pc2.set_local_description(&answer).expect("pc2 local");
        pc1.set_remote_description(&answer).expect("pc1 remote");
    }
    assert!(
        !pc1.frame_metadata_gate().is_open(),
        "kill switch must keep the gate closed"
    );

    let frames = Arc::new(AtomicU32::new(0));
    let metas = Arc::new(AtomicU32::new(0));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(0);
                video
                    .push_frame_with_metadata(reactor_webrtc::VideoFrame::new(&bgra, W, H), b"x")
                    .expect("push");
                thread::sleep(Duration::from_millis(33));
            }
        });

        let timed_out = Instant::now() + Duration::from_secs(20);
        let mut wired = false;
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            if !wired {
                let tracks = s2.recv.lock().unwrap();
                if let Some(v) = tracks.iter().find_map(|t| t.as_video()) {
                    let (f, m) = (frames.clone(), metas.clone());
                    v.on_frame(move |frame| {
                        f.fetch_add(1, Ordering::SeqCst);
                        if frame.metadata.is_some() {
                            m.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                    wired = true;
                }
            }
            if frames.load(Ordering::SeqCst) >= 2 || Instant::now() > timed_out {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    assert!(frames.load(Ordering::SeqCst) > 0, "video must still flow");
    assert_eq!(
        metas.load(Ordering::SeqCst),
        0,
        "kill switch leaked metadata"
    );
    println!("factory metadata kill switch ✅");
}

/// Codex #71: a transceiver negotiated with a metadata-disabled track must
/// START emitting trailers after set_track swaps in a metadata-enabled one —
/// replaceTrack without a renegotiation, matching how the source-swap path
/// already behaves for a plain enabled→enabled replace.
#[test]
fn replace_track_starts_metadata_after_swap() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();
    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let off_track = factory
        .create_video_track_with_options("meta-off", {
            let mut options = VideoTrackOptions::default();
            options.frame_metadata = Some(false);
            options
        })
        .expect("meta-off track");
    let LocalVideoTrack::Raw(off_track) = off_track else {
        panic!("must be raw");
    };

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("tx");
    tx1.set_track(&off_track).expect("set track");

    negotiate(&pc1, &pc2);
    assert!(pc1.frame_metadata_gate().is_open());

    // Swap the disallowed track for an allowed one — standalone, no new offer.
    let on_track = factory
        .create_video_track("meta-on")
        .expect("meta-on track");
    tx1.set_track(&on_track).expect("replace track");

    let on_frames = Arc::new(AtomicU32::new(0));
    let on_meta = Arc::new(AtomicU32::new(0));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let bgra = varying_bgra(0);
                on_track
                    .push_frame_with_metadata(reactor_webrtc::VideoFrame::new(&bgra, W, H), b"on")
                    .expect("push on");
                thread::sleep(Duration::from_millis(33));
            }
        });

        let timed_out = Instant::now() + Duration::from_secs(20);
        let mut wired = false;
        loop {
            forward_ice(&s1, &pc2);
            forward_ice(&s2, &pc1);
            if !wired {
                let tracks = s2.recv.lock().unwrap();
                if let Some(v) = tracks.iter().find_map(|t| t.as_video()) {
                    let (f, m) = (on_frames.clone(), on_meta.clone());
                    v.on_frame(move |frame| {
                        f.fetch_add(1, Ordering::SeqCst);
                        if frame.metadata.is_some() {
                            m.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                    wired = true;
                }
            }
            if on_meta.load(Ordering::SeqCst) >= 2 || Instant::now() > timed_out {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    assert!(
        on_frames.load(Ordering::SeqCst) > 0,
        "no frames decoded after swap"
    );
    assert!(
        on_meta.load(Ordering::SeqCst) > 0,
        "metadata never flowed after swapping the disallowed track for an allowed one"
    );
    println!("replace-track metadata ✅");
}

/// AND-semantics: a track explicitly opting metadata ON cannot re-enable it
/// when the factory was built with `with_metadata(false)` — the kill switch
/// is a process-wide off, not a default.
#[test]
fn kill_switch_beats_per_track_opt_in() {
    let factory = PeerConnectionFactory::builder()
        .with_metadata(false)
        .build()
        .expect("factory");

    let config = RtcConfiguration::default(); // frame_metadata: true
    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("tx");
    // Explicit per-track Opt-IN against the kill switch.
    let LocalVideoTrack::Raw(video) = factory
        .create_video_track_with_options("meta-force-on", {
            let mut options = VideoTrackOptions::default();
            options.frame_metadata = Some(true);
            options
        })
        .expect("meta-force-on track")
    else {
        panic!("must be raw");
    };
    tx1.set_track(&video).expect("set track");

    {
        let offer = pc1.create_offer().expect("offer");
        assert!(
            !offer.declares_frame_metadata(),
            "kill switch must keep the capability out even with per-track Some(true)"
        );
        pc1.set_local_description(&offer).expect("pc1 local");
        pc2.set_remote_description(&offer).expect("pc2 remote");
        let answer = pc2.create_answer().expect("answer");
        assert!(!answer.declares_frame_metadata());
        pc2.set_local_description(&answer).expect("pc2 local");
        pc1.set_remote_description(&answer).expect("pc1 remote");
    }
    assert!(!pc1.frame_metadata_gate().is_open());
    println!("kill switch over per-track opt-in ✅");
}

/// Metadata stays paired with its own frame when libwebrtc drops decoded frames.
///
/// The receive transform strips every assembled frame's trailer, but not every
/// assembled frame reaches the sink: a decode error, and the keyframe wait that
/// follows it, discard frames whose metadata was already taken. Each frame's
/// gray level and its `user_data` carry the same sequence number, so a decoded
/// frame handed its predecessor's metadata shows up as a mismatch.
#[test]
fn metadata_stays_paired_when_decoded_frames_are_dropped() {
    const BUCKETS: u8 = 8;
    fn gray(seq: u8) -> u8 {
        (seq % BUCKETS) * 32 + 16
    }

    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);

    let tx1 = pc1
        .add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)
        .expect("send transceiver");
    let video = factory
        .create_video_track("dropped-video")
        .expect("video track");
    tx1.set_track(&video).expect("set track");

    negotiate(&pc1, &pc2);

    // Corrupt a few delta frames' payloads but keep their trailers, so the
    // metadata step still takes their metadata while the decoder rejects them.
    let rx2 = pc2
        .transceivers()
        .into_iter()
        .find(|t| t.kind() == MediaKind::Video)
        .expect("pc2 video transceiver");
    let assembled = Arc::new(AtomicU32::new(0));
    let corrupted = Arc::new(AtomicU32::new(0));
    let corrupt = FrameTransform::new({
        let assembled = assembled.clone();
        let corrupted = corrupted.clone();
        move |frame| {
            let n = assembled.fetch_add(1, Ordering::SeqCst);
            if !frame.is_key_frame && (n == 20 || n == 40 || n == 60) {
                if let Some((_, payload)) =
                    reactor_webrtc::metadata::decode_and_strip_trailer(frame.data)
                {
                    let trailer = &frame.data[payload.len()..];
                    let mut out = vec![0xFFu8];
                    out.extend_from_slice(trailer);
                    frame.replace_data(&out);
                    corrupted.fetch_add(1, Ordering::SeqCst);
                }
            }
            FrameAction::Forward
        }
    });
    rx2.set_receiver_transform(&corrupt)
        .expect("corrupting transform");

    // (gray level decoded, sequence number from user_data)
    let pairs: Arc<Mutex<Vec<(u8, u8)>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = AtomicBool::new(false);

    thread::scope(|scope| {
        scope.spawn(|| {
            let mut seq = 0u8;
            while !stop.load(Ordering::SeqCst) {
                let bgra = vec![gray(seq); (W * H * 4) as usize];
                video
                    .push_frame_with_metadata(reactor_webrtc::VideoFrame::new(&bgra, W, H), &[seq])
                    .expect("push frame");
                seq = seq.wrapping_add(1);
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
                    let out = pairs.clone();
                    video.on_frame(move |frame| {
                        let Some(meta) = frame.metadata else { return };
                        let center =
                            ((frame.height / 2 * frame.width + frame.width / 2) * 4) as usize;
                        let level = frame.pixels[center + 1];
                        out.lock().unwrap().push((level, meta.user_data[0]));
                    });
                    recv_setup = true;
                }
            }

            if assembled.load(Ordering::SeqCst) >= 120 || start.elapsed() > Duration::from_secs(30)
            {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
    });

    let pairs = pairs.lock().unwrap().clone();
    let corrupted = corrupted.load(Ordering::SeqCst);
    assert!(
        corrupted > 0,
        "no frame was corrupted; the test exercised nothing"
    );
    assert!(
        pairs.len() >= 30,
        "only {} frames decoded with metadata",
        pairs.len()
    );

    let mismatched: Vec<_> = pairs
        .iter()
        .enumerate()
        .filter(|(_, &(level, seq))| (level as i16 - gray(seq) as i16).abs() > 12)
        .collect();
    assert!(
        mismatched.is_empty(),
        "{} of {} decoded frames carried another frame's metadata after {corrupted} \
         corrupted frames (index, (gray, seq)): {:?}",
        mismatched.len(),
        pairs.len(),
        &mismatched[..mismatched.len().min(10)],
    );

    println!(
        "metadata_stays_paired_when_decoded_frames_are_dropped ✅  — {} frames, {corrupted} corrupted",
        pairs.len()
    );
}
