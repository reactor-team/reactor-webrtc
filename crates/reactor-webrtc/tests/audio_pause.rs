//! Exploratory: what a client's audio sink sees when the runtime pauses its
//! outbound audio track, or idles it with silence.
#![cfg(have_libwebrtc)]

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reactor_webrtc::{
    AudioFrame, AudioTrackOptions, AudioTrackSource, IceCandidate, MediaKind, PeerConnection,
    PeerConnectionFactory, PeerConnectionObserver, PeerConnectionState, RemoteTrack,
    RtcConfiguration, SdpType, SessionDescription, TransceiverDirection,
};

const RATE: u32 = 48_000;
const BLOCK: usize = (RATE / 100) as usize;

#[derive(Default)]
struct Peer {
    ice: Mutex<VecDeque<IceCandidate>>,
    connected: AtomicBool,
    // (when, whether any sample was non-zero) per sink call.
    calls: Arc<Mutex<Vec<(Instant, bool)>>>,
    recv: Mutex<Vec<RemoteTrack>>,
}

fn make_peer(f: &PeerConnectionFactory) -> (PeerConnection, Arc<Peer>) {
    let s = Arc::new(Peer::default());
    let obs = PeerConnectionObserver::new()
        .on_ice_candidate({
            let s = s.clone();
            move |c| s.ice.lock().unwrap().push_back(c)
        })
        .on_connection_state_change({
            let s = s.clone();
            move |st| {
                if st == PeerConnectionState::Connected {
                    s.connected.store(true, Ordering::SeqCst);
                }
            }
        })
        .on_track({
            let s = s.clone();
            move |track| {
                if let RemoteTrack::Audio(a) = &track {
                    let calls = s.calls.clone();
                    a.on_frame(move |fr| {
                        let nz = fr.pcm.iter().any(|&x| x != 0);
                        calls.lock().unwrap().push((Instant::now(), nz));
                    });
                }
                s.recv.lock().unwrap().push(track);
            }
        });
    let pc = f
        .create_peer_connection(&RtcConfiguration::default(), obs)
        .expect("pc");
    (pc, s)
}

fn trickle(from: &Peer, to: &PeerConnection) {
    while let Some(c) = {
        let mut q = from.ice.lock().unwrap();
        q.pop_front()
    } {
        let _ = to.add_ice_candidate(&c);
    }
}

fn tone(index: usize) -> Vec<i16> {
    (0..BLOCK)
        .map(|i| {
            let n = (index * BLOCK + i) as f64;
            ((2.0 * PI * 440.0 * n / RATE as f64).sin() * 8_000.0) as i16
        })
        .collect()
}

fn rewrite(sdp: &str, from: &str, to: &str) -> String {
    assert!(sdp.contains(from), "no {from} in sdp");
    sdp.replace(from, to)
}

#[derive(Clone, Copy, Debug)]
enum Pause {
    /// Not paused: the model is idle and the runtime feeds zeros.
    IdleZeros,
    /// The sender stops pushing; nothing signalled.
    StopPushing,
    /// What the runtime does: its own descriptions go inactive, the client is
    /// not told. The runtime keeps pushing zeros, which the engine drops.
    RuntimeLocalInactive,
    /// A full renegotiation: the client learns the section is inactive.
    SignalledInactive,
}

fn run(p: Pause) {
    let f = PeerConnectionFactory::builder().build().expect("factory");
    let mut o = AudioTrackOptions::default();
    o.source = AudioTrackSource::LocalPush;
    let voice = f
        .create_audio_track_with_options("voice", o)
        .expect("track");

    // The client offers to receive; the runtime answers sending, as in prod.
    let (client, cs) = make_peer(&f);
    let (runtime, rs) = make_peer(&f);
    client
        .add_transceiver(MediaKind::Audio, TransceiverDirection::RecvOnly)
        .expect("recvonly");
    let offer = client.create_offer().expect("offer");
    client.set_local_description(&offer).expect("c local");
    runtime.set_remote_description(&offer).expect("r remote");
    let tc = runtime
        .transceivers()
        .into_iter()
        .next()
        .expect("transceiver");
    tc.set_track(&voice).expect("set_track");
    tc.set_direction(TransceiverDirection::SendOnly)
        .expect("sendonly");
    let answer = runtime.create_answer().expect("answer");
    runtime.set_local_description(&answer).expect("r local");
    client.set_remote_description(&answer).expect("c remote");

    let t0 = Instant::now();
    while !(cs.connected.load(Ordering::SeqCst) && rs.connected.load(Ordering::SeqCst)) {
        assert!(t0.elapsed() < Duration::from_secs(30), "no connect");
        trickle(&cs, &runtime);
        trickle(&rs, &client);
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(300));
    let before = cs.calls.lock().unwrap().len();

    // 1 s of tone, then 3 s of the pause under test.
    let started = Instant::now();
    let mut pause_at = None;
    for index in 0..400 {
        if index == 100 {
            pause_at = Some(Instant::now());
            match p {
                Pause::RuntimeLocalInactive => {
                    let off = SessionDescription {
                        kind: SdpType::Offer,
                        sdp: rewrite(&offer.sdp, "a=recvonly", "a=inactive"),
                    };
                    runtime.set_remote_description(&off).expect("pause remote");
                    tc.set_track(&voice).expect("set_track");
                    tc.set_direction(TransceiverDirection::Inactive)
                        .expect("inactive");
                    let ans = SessionDescription {
                        kind: SdpType::Answer,
                        sdp: rewrite(&answer.sdp, "a=sendonly", "a=inactive"),
                    };
                    runtime.set_local_description(&ans).expect("pause local");
                }
                Pause::SignalledInactive => {
                    tc.set_direction(TransceiverDirection::Inactive)
                        .expect("inactive");
                    let off = client.create_offer().expect("re-offer");
                    client.set_local_description(&off).expect("c local 2");
                    runtime.set_remote_description(&off).expect("r remote 2");
                    let ans = runtime.create_answer().expect("re-answer");
                    runtime.set_local_description(&ans).expect("r local 2");
                    client.set_remote_description(&ans).expect("c remote 2");
                }
                _ => {}
            }
        }
        let push = match p {
            Pause::StopPushing | Pause::SignalledInactive => index < 100,
            Pause::IdleZeros | Pause::RuntimeLocalInactive => true,
        };
        if push {
            let pcm = if index < 100 {
                tone(index)
            } else {
                vec![0; BLOCK]
            };
            let _ = voice.push_frame(AudioFrame::new(&pcm, RATE, 1));
        }
        let next = started + Duration::from_millis(10 * (index as u64 + 1));
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }

    let pause_at = pause_at.unwrap();
    let calls = cs.calls.lock().unwrap();
    let tone_calls = calls.iter().filter(|(t, _)| *t < pause_at).count();
    let after: Vec<_> = calls.iter().filter(|(t, _)| *t >= pause_at).collect();
    let nz_after = after.iter().filter(|(_, nz)| *nz).count();
    let last_ms = after
        .last()
        .map(|(t, _)| t.duration_since(pause_at).as_millis())
        .unwrap_or(0);
    eprintln!(
        "{p:?}: before send {before} | tone {tone_calls} calls | after pause {} calls \
         ({nz_after} non-zero), last one {last_ms} ms after it",
        after.len()
    );
    assert_eq!(before, 0, "{p:?}: the sink ran before the remote sent");
    assert!(
        tone_calls >= 90,
        "{p:?}: {tone_calls} calls during the tone"
    );
    match p {
        // The remote's sent silence reaches the sink, block for block.
        Pause::IdleZeros => assert!(after.len() >= 290, "{p:?}: {} calls", after.len()),
        // A remote that stops sending gives at most ~1 s of silence.
        _ => assert!(
            last_ms <= 1_500,
            "{p:?}: the sink ran {last_ms} ms into the pause"
        ),
    }
}

#[test]
fn idle_zeros() {
    run(Pause::IdleZeros)
}
#[test]
fn stop_pushing() {
    run(Pause::StopPushing)
}
#[test]
fn runtime_local_inactive() {
    run(Pause::RuntimeLocalInactive)
}
#[test]
fn signalled_inactive() {
    run(Pause::SignalledInactive)
}
