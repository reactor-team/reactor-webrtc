//! A received audio track carries the remote's silence: once its receiver has
//! had its first RTP packet, every 10 ms block reaches the sink, all-zero
//! blocks included, and a track whose remote never sends reaches it with none.
//!
//! ```sh
//! REACTOR_WEBRTC_LIB_DIR=webrtc-build/out/mac-arm64-release/dist \
//!   cargo test -p reactor-webrtc --test audio_silence -- --nocapture
//! ```
#![cfg(have_libwebrtc)]

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_webrtc::{
    AudioFrame, AudioTrackOptions, AudioTrackSource, IceCandidate, PeerConnection,
    PeerConnectionFactory, PeerConnectionObserver, PeerConnectionState, RemoteTrack,
    RtcConfiguration,
};

const RATE: u32 = 48_000;
const BLOCK: usize = (RATE / 100) as usize; // 10 ms

// Channel 0 of every block a received track's sink was handed, in order.
#[derive(Default)]
struct Lane {
    rate: Mutex<u32>,
    pcm: Mutex<Vec<i16>>,
}

#[derive(Default)]
struct Peer {
    ice: Mutex<VecDeque<IceCandidate>>,
    connected: AtomicBool,
    // By on_track order, which is the order the sender added its tracks in.
    voice: Arc<Lane>,
    idle: Arc<Lane>,
    recv: Mutex<Vec<RemoteTrack>>,
}

fn make_peer(
    factory: &PeerConnectionFactory,
    config: &RtcConfiguration,
) -> (PeerConnection, Arc<Peer>) {
    let s = Arc::new(Peer::default());
    let obs = PeerConnectionObserver::new()
        .on_ice_candidate({
            let s = s.clone();
            move |c| s.ice.lock().unwrap().push_back(c)
        })
        .on_connection_state_change({
            let s = s.clone();
            move |state| {
                if state == PeerConnectionState::Connected {
                    s.connected.store(true, Ordering::SeqCst);
                }
            }
        })
        .on_track({
            let s = s.clone();
            move |track| {
                if let RemoteTrack::Audio(a) = &track {
                    let lane = match s.recv.lock().unwrap().len() {
                        0 => s.voice.clone(),
                        _ => s.idle.clone(),
                    };
                    a.on_frame(move |f| {
                        *lane.rate.lock().unwrap() = f.sample_rate;
                        let step = f.channels.max(1) as usize;
                        lane.pcm.lock().unwrap().extend(f.pcm.iter().step_by(step));
                    });
                }
                s.recv.lock().unwrap().push(track); // keep the sink alive
            }
        });
    let pc = factory
        .create_peer_connection(config, obs)
        .expect("peer connection");
    (pc, s)
}

fn trickle(from: &Peer, to: &PeerConnection) {
    // Pop in a block so the guard drops before add_ice_candidate, which
    // waits on the signaling thread that may be waiting for this lock.
    while let Some(c) = {
        let mut q = from.ice.lock().unwrap();
        q.pop_front()
    } {
        let _ = to.add_ice_candidate(&c);
    }
}

fn negotiate(pc1: &PeerConnection, pc2: &PeerConnection) {
    let offer = pc1.create_offer().expect("offer");
    pc1.set_local_description(&offer).expect("pc1 local");
    pc2.set_remote_description(&offer).expect("pc2 remote");
    let answer = pc2.create_answer().expect("answer");
    pc2.set_local_description(&answer).expect("pc2 local");
    pc1.set_remote_description(&answer).expect("pc1 remote");
}

// Block `index` of the sent audio: 1 s of a 440 Hz tone, 2 s of zeros, 1 s of
// tone, then zeros, as a sender goes on sending. A sender that stops leaves
// the receiver to conceal the missing audio with a fading copy of the tone.
fn block(index: usize) -> Vec<i16> {
    if (100..300).contains(&index) || index >= 400 {
        return vec![0; BLOCK];
    }
    (0..BLOCK)
        .map(|i| {
            let n = (index * BLOCK + i) as f64;
            ((2.0 * PI * 440.0 * n / RATE as f64).sin() * 8_000.0) as i16
        })
        .collect()
}

#[test]
fn a_received_track_carries_the_remotes_silence_and_an_idle_one_carries_nothing() {
    let factory = PeerConnectionFactory::builder().build().expect("factory");
    let config = RtcConfiguration::default();
    let local_push = || {
        let mut options = AudioTrackOptions::default();
        options.source = AudioTrackSource::LocalPush;
        options
    };
    let voice = factory
        .create_audio_track_with_options("voice", local_push())
        .expect("voice track");
    let idle = factory
        .create_audio_track_with_options("idle", local_push())
        .expect("idle track");

    let (pc1, s1) = make_peer(&factory, &config);
    let (pc2, s2) = make_peer(&factory, &config);
    pc1.add_track(&voice).expect("add voice");
    pc1.add_track(&idle).expect("add idle");
    negotiate(&pc1, &pc2);

    let start = Instant::now();
    while !(s1.connected.load(Ordering::SeqCst) && s2.connected.load(Ordering::SeqCst)) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "loopback did not connect"
        );
        trickle(&s1, &pc2);
        trickle(&s2, &pc1);
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(300));
    assert!(
        s2.voice.pcm.lock().unwrap().is_empty(),
        "audio reached the sink before the sender sent any"
    );

    // In real time, on absolute deadlines; only the voice track is fed.
    let started = Instant::now();
    for index in 0..450 {
        voice
            .push_frame(AudioFrame::new(&block(index), RATE, 1))
            .expect("push_frame");
        let next = started + Duration::from_millis(10 * (index as u64 + 1));
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    thread::sleep(Duration::from_millis(300));

    assert!(
        s2.idle.pcm.lock().unwrap().is_empty(),
        "a track whose remote never sent reached its sink"
    );
    let pcm = s2.voice.pcm.lock().unwrap();
    let rate = *s2.voice.rate.lock().unwrap() as usize;
    let first = pcm
        .iter()
        .position(|&x| x != 0)
        .expect("no tone reached the sink");
    let last = pcm.iter().rposition(|&x| x != 0).unwrap();
    // 4 s were sent from the first sample of tone to the last; the codec moves
    // the edges by a few milliseconds.
    let between = last - first + 1;
    assert!(
        between.abs_diff(4 * rate) <= rate / 10,
        "{between} samples reached the sink from the first tone to the last, for {} sent",
        4 * rate
    );
    let mut quiet = 0usize;
    let mut longest = 0usize;
    for &x in &pcm[first..=last] {
        quiet = if x == 0 { quiet + 1 } else { 0 };
        longest = longest.max(quiet);
    }
    assert!(
        longest * 10 >= rate * 18,
        "the longest silence that reached the sink is {longest} samples at {rate} Hz"
    );
}
