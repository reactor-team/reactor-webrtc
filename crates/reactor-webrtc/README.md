# reactor-webrtc

Safe, idiomatic Rust API over an owned build of Google's WebRTC engine
(`libwebrtc`). The low-level FFI lives in the `reactor-webrtc-sys` crate.

## Quick start

```sh
cargo add reactor-webrtc
```

The build script automatically downloads the correct `libwebrtc` prebuilt for
your target when you run `cargo build` — no extra setup needed. The prebuilt is
cached in Cargo's build directory and not re-downloaded on subsequent builds.

To use a local build instead, set `REACTOR_WEBRTC_LIB_DIR=/path/to/prebuilt`.

## Example

```rust
use reactor_webrtc::{
    PeerConnectionFactory, PeerConnectionObserver, RtcConfiguration,
};

let factory = PeerConnectionFactory::builder().build()?;

let obs = PeerConnectionObserver::new()
    .on_ice_candidate(|c| println!("ICE: {:?}", c.candidate))
    .on_connection_state_change(|s| println!("state: {:?}", s));

let config = RtcConfiguration::default();
let pc = factory.create_peer_connection(&config, obs)?;

let offer = pc.create_offer()?;
pc.set_local_description(&offer)?;

// Exchange offer/answer with the remote peer via your signaling channel, then:
// pc.set_remote_description(&answer)?;
// pc.add_ice_candidate(&candidate)?;
```

## API surface

| Type | Description |
|------|-------------|
| `PeerConnectionFactory` | Entry point — creates peer connections and tracks |
| `PeerConnection` | Offer/answer, ICE, tracks, data channels, stats |
| `PeerConnectionObserver` | Callbacks: state change, ICE candidate, track, data channel |
| `DataChannel` | Reliable/unreliable messaging over SCTP |
| `VideoTrack` / `AudioTrack` | Media-typed tracks (local or remote); `on_frame` receives decoded frames, `push_frame` family feeds a local track, both in BGRA; `on_frame_as` and `VideoFrame::with_format` do the same in RGB24 (`PixelFormat`); `Deref` to the untyped `Track` core used by transceivers |
| `RemoteTrack` | `Video(VideoTrack) \| Audio(AudioTrack)` — what `on_track` delivers |
| `LocalVideoTrack` | `Raw(VideoTrack) \| Encoded(EncodedVideoTrack)` — return of `create_video_track_with_options` |
| `EncodedVideoTrack` | Push pre-encoded video frames (H.264, VP8, VP9, …); `on_encoder_feedback` surfaces BWE + keyframe requests |
| `VideoTrackOptions` | Per-track video choices: `encoder` (PreEncoded / Inline callback), `h264_backend`, `frame_metadata` |
| `AudioTrackOptions` | Per-track audio choices: `source` (factory ADM vs independent `LocalPush`), per-source AEC/NS/AGC/HPF |
| `H264Backend` | Per-track H.264 selection: `VideoToolbox` / `OpenH264` (Auto = platform default) |
| `EncoderFeedback` | `KeyFrameRequest` + `RateUpdate { bitrate_bps, framerate_fps }` for custom-encoded tracks |
| `Transceiver` | RTP send/recv direction + MID; `set_codec_preferences` for video codec choice |
| `StatsReport` | `inbound_rtp`, `outbound_rtp`, `candidate_pairs`, `data_channels` |
| `SessionDescription` | SDP offer or answer; `ice_ufrags`, `with_ice_credentials`, `declares_frame_metadata`, `with_frame_metadata` |
| `FrameMetadataGate` | What the remote declared about per-frame metadata |
| `IceCandidate` | Trickled ICE candidate |
| `RtcConfiguration` | ICE servers/policy, port range, bundle policy, TCP candidates, ICE timeouts, faster setup (`sctp_snap`) — see [`docs/configuration.md`](../../docs/configuration.md) |
| `AdmMode` | `Synthetic` (push PCM) or `Platform` (real mic/speaker) |
| `ApmConfig` | AEC3, noise suppression, AGC, high-pass filter |
| `codec::VideoCodecs` | Standalone video encoders and decoders, without a peer connection — see [Standalone video codecs](#standalone-video-codecs) |

`PeerConnection::set_bitrate` sets congestion-control bitrate limits after
the connection is created — also covered in
[`docs/configuration.md`](../../docs/configuration.md). For per-frame
metadata and custom encoded-frame transforms, see
[`docs/frame-metadata.md`](../../docs/frame-metadata.md). For synchronising
synthetic audio and video, see [`docs/av-sync.md`](../../docs/av-sync.md).

## Choosing your own ICE credentials

libwebrtc generates the ICE ufrag and password itself and exposes no setter — the
`SetIceParameters` entry point sits below the public API, and calling it out of
band would leave the transport disagreeing with the description that was
signalled. When something upstream needs to *recognise* a session by its ufrag —
an edge relay that demultiplexes on it, say — substitute the credentials in the
description before setting it locally:

```rust
let answer = pc.create_answer()?;
let answer = answer.with_ice_credentials(ufrag, pwd)?;
pc.set_local_description(&answer)?;

let ufrags = answer.ice_ufrags(); // one per m-section
```

This works because the local description is where libwebrtc reads the transport's
ICE parameters from, so the substituted values are the ones that reach the wire.
Every `a=ice-ufrag` and `a=ice-pwd` is replaced — bundled m-sections repeat the
attribute and have to agree — and nothing else is touched, `a=fingerprint`
included, so DTLS stays end-to-end.

Two things to get right:

- **Order.** Setting the local description is what creates the transport and
  starts gathering, so substituting afterwards acts on nothing.
- **Renegotiation.** Changing the credentials between generations *is* an ICE
  restart (RFC 8445 §9). On a renegotiation not meant to restart ICE, pass the
  values the session already uses; rotating a routing token out of habit would
  interrupt media.

Returns an error if a value falls outside RFC 8445's ranges (ufrag 4–256
characters, password 22–256) or contains anything outside `ice-char`
(`ALPHA / DIGIT / "+" / "/"`). That last check is also what stops a newline in a
credential from injecting an SDP line.

## Codec preferences

```rust
let tx = pc.add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)?;
tx.set_track(&video_track)?;
tx.set_codec_preferences(&[VideoCodec::Vp9, VideoCodec::Vp8])?;

let answer = pc.create_answer()?;
pc.set_local_description(&answer)?;
```

`set_codec_preferences` reorders the transceiver's negotiable codecs so the
given ones sort first — a codec this build does not actually support (no
hardware H.264, say) is silently skipped rather than rejected. Nothing else
is dropped: unlisted codecs, and every retransmission/RED/FEC entry, keep
their original relative order after the preferred ones.

`set_local_description`/`set_remote_description` also make this
transceiver's own sender actually *encode* with whichever preferred codec
was negotiated, once negotiation completes — not just list it first in the
SDP. SDP negotiation and a sender's codec selection are separate mechanisms
in libwebrtc, and only the first is driven by preference order, so this is
handled automatically rather than requiring a second call.

## Per-frame metadata

Arbitrary bytes can ride alongside each encoded video frame, in a protobuf trailer
appended to the payload:

```text
[ encoded payload ][ proto bytes ][ u32 LE: proto_len ][ b"RXMT" ]
```

Push it with the frame; read it off the decoded one:

```rust
track.push_frame_with_metadata(VideoFrame::new(&bgra, w, h), b"anything you like")?;

track.on_frame(|frame| {
    if let Some(meta) = frame.metadata {
        // meta.user_data, meta.frame_id, meta.capture_time_us
    }
});
```

That only works if the far end strips the trailer before its decoder sees it, so
support is negotiated in the SDP and **you do not have to do anything for it** —
there are no transforms to build or attach:

- `create_offer` advertises the capability as one session-level
  `a=x-reactor-frame-metadata:1`, inserted before the first media section.
- `create_answer` mirrors an offer that asked for it.
- `set_remote_description` arms the connection's `FrameMetadataGate` and, when it
  is open, installs the embed and strip transforms on the video transceivers. The
  remote track exists by then: libwebrtc creates it while applying the
  description, which is the same point `on_track` fires.
- The sender transform still consults the gate per frame, so a renegotiation in
  which the peer drops support stops the trailers without detaching anything.

A peer that has never heard of the attribute ignores it — RFC 8866 §6 requires
unrecognised attributes to be ignored — and the gate stays closed, so `user_data`
is silently dropped rather than corrupting that peer's decode. Check
`pc.frame_metadata_gate().is_open()` if you want to know whether the peer agreed.

Three details worth knowing:

- **Session level, not per m-section.** Understanding the trailer is a property of
  a peer's code, not of one of its tracks, so one line covers the session — audio-only
  descriptions included, which keeps a renegotiation that adds video from having to
  introduce the capability mid-session.
- **Read it from the SDP string.** libwebrtc discards `a=` lines it does not
  recognise while parsing, so the declaration is only ever visible in the signalled
  text — not in anything the stack hands back. Nothing in this crate depends on the
  parsed form. Browsers behave the same way, so a browser peer must read the raw
  signalled SDP too.
- **The version is the compatibility token.** An incompatible change to the trailer
  format bumps `FRAME_METADATA_VERSION`, and old and new then never agree.

An `a=extmap` would have been the recognisable spelling, and was the first thing
tried, but it means "I will send this RTP header extension" — which is not true, no
header extension is ever emitted — and it drags in a shared id namespace that the
*peer* validates (RFC 8843: one id, one URI, across a BUNDLE group), so a collision
would surface as the far side's `set_remote_description` failing. An unregistered
`x-` attribute claims nothing false and has no id to collide.
- **Your own `FrameTransform` composes with it.** libwebrtc holds one transformer
  per sender and per receiver, so the crate owns those slots and runs both things
  that want them. Your callback goes first in both directions, so it sees exactly
  the bytes that traverse the network — before a trailer is appended on send,
  before one is stripped on receive. Apply `metadata::decode_and_strip_trailer`
  yourself if you want the payload without the framing.

To keep frame metadata out of a connection entirely — no `a=extmap`, no mirroring,
no transforms, `user_data` dropped — build it with the capability off:

```rust
let config = RtcConfiguration { frame_metadata: false, ..Default::default() };
```

Or scoped elsewhere — a whole factory (`with_metadata(false)` on the builder),
or a single track (`VideoTrackOptions::frame_metadata: Some(false)`, whose
pushes drop `user_data` silently). Worth doing for a peer whose encoded
payloads must be byte-identical to the encoder's output, a rollout that has
not reached both ends, or to rule frame metadata out while bisecting
something else.

## Audio modes

```rust
// Headless / server: synthetic ADM (default) — push PCM programmatically
let factory = PeerConnectionFactory::builder().build()?;
factory.push_audio_frame(&pcm_i16, 48000, 1);

// Desktop client: real mic + AEC3 + noise suppression + AGC
let factory = PeerConnectionFactory::builder().with_platform_adm().build()?;

// Per-track source (LocalPush): an independent push pipe of its own, fed
// directly. An audio track's RTP timestamp counts the samples it has been
// handed, so it says how much audio exists but not when it happened — stamp
// it and the video with one clock read to keep them together. On Apple
// platforms time_micros() counts from the first time the process reads it,
// starting at one hour. Elsewhere it is the engine's monotonic clock. See
// docs/av-sync.md.
let audio = factory.create_audio_track_with_options("music", {
    let mut o = AudioTrackOptions::default();
    o.source = AudioTrackSource::LocalPush;
    o
})?;
let now = reactor_webrtc::time_micros();
video.push_frame_at(VideoFrame::new(&bgra, w, h), now)?;
audio.push_frame_at(AudioFrame::new(&pcm_i16, 48000, 1), now)?;
```

## Pre-encoded video

```rust
let factory = PeerConnectionFactory::builder().build()?;
let video = {
    let mut options = VideoTrackOptions::default();
    options.encoder = Some(TrackVideoEncoder::PreEncoded(PreEncodedOptions::new(1280, 720)));
    match factory.create_video_track_with_options("cam", options)? {
        LocalVideoTrack::Encoded(t) => t,
        LocalVideoTrack::Raw(_) => panic!("expected a pre-encoded track"),
    }
};

// Encoder feedback (BWE + keyframe requests) rides the same handle:
// video.on_encoder_feedback(|fb| ...) — see docs or examples/pre_encoded.rs.

let pc = factory.create_peer_connection(&config, observer)?;
let tx = pc.add_transceiver(MediaKind::Video, TransceiverDirection::SendOnly)?;
tx.set_track(video.track())?;

// From your encoder thread:
video.push_frame(EncodedVideoFrame {
    data: h264_annex_b,
    is_key_frame: true,
    width: 1280, height: 720,
    rtp_timestamp: 0,
})?;
```

## H.264

The builtin codec path (a plain `PeerConnectionFactory::builder().build()`)
doesn't compile H.264 from source — `libwebrtc.a` is built
with `rtc_use_h264=false` everywhere. H.264 sits under the MPEG LA patent
pool, and shipping our own from-source implementation would make every
consumer of this crate responsible for that licensing. Instead, real H.264
support comes from codecs that already carry their own coverage: the OS's own
hardware encoder/decoder (macOS/iOS via VideoToolbox — wired into the default
factory constructors; Android via MediaCodec, through
`with_android_hw_h264`), or Cisco's specific prebuilt OpenH264 binary, whose
own MPEG LA arrangement covers *that* binary and not a build from source.

Two more ways to get real H.264, available on any platform:

- **Bring your own encoder / bitstream**: `TrackVideoEncoder` on a
  `create_video_track_with_options` — `PreEncoded` if you already have H.264
  bytes from somewhere (hardware encoder, another library), `Inline` for
  libwebrtc to call your encoder with every raw frame.
- **Per-track backend selection**: `VideoTrackOptions::h264_backend` picks
  the H.264 engine per track ([`H264Backend`]): a camera on VideoToolbox next
  to a screen share on OpenH264, one factory.
- **OpenH264, on Linux/Windows**: enable the `openh264` crate feature, then
  ```rust
  use reactor_webrtc::{openh264, PeerConnectionFactory};

  // Required by Cisco's binary license — show this in your app's
  // licensing/EULA surface.
  println!("{}", openh264::OPENH264_ATTRIBUTION);

  let lib_path = openh264::ensure_available(None)?; // downloads on first run
  let factory = PeerConnectionFactory::builder().with_openh264(&lib_path).build()?;
  ```
  This downloads Cisco's official prebuilt OpenH264 shared library at
  runtime and `dlopen`s it — the same approach Firefox and Chrome use. See
  `reactor-webrtc-sys`'s `openh264` module docs for the exact platforms
  covered (Linux/Windows x64/arm64).

## Standalone video codecs

`reactor_webrtc::codec` runs the same H.264, VP8, VP9 and AV1 backends
without a peer connection: raw frames in, one encoded frame out per call, and
back. Each
call returns its own frame's output before it returns, so the encoded stream
can travel over any reliable channel.

```rust
use reactor_webrtc::codec::{VideoCodecs, VideoEncoderConfig};
use reactor_webrtc::{PixelFormat, VideoCodec};

let codecs = VideoCodecs::new()?; // or VideoCodecs::with_openh264(&path)
println!("{:?}", codecs.capabilities()); // codecs and backends, hardware first

let mut encoder = codecs.encoder(&VideoEncoderConfig::new(VideoCodec::H264, 1280, 720))?;
let mut decoder = codecs.decoder(VideoCodec::H264)?;

let encoded = encoder.encode(&rgb, 1280, 720, PixelFormat::Rgb24, timestamp_us)?;
if let Some(frame) = encoded {
    // frame.data: one Annex B access unit (H.264), one frame (VP8, VP9) or one
    // temporal unit of OBUs (AV1); frame.key_frame says if a decoder can start here.
    let picture = decoder.decode(&frame.data, frame.timestamp_us, PixelFormat::Rgb24)?;
}
encoder.request_key_frame(); // the next frame is a key frame
decoder.reset()?;            // the decoder now refuses anything but a key frame
```

The encoder is rate-controlled (`bitrate_bps` / `framerate`, changed with
`set_rates`), makes no B-frames, and makes a key frame for its first frame, a
new frame size, the frame after an error and the frame after
`request_key_frame`. The decoder keeps its references between calls and
answers `CodecError::NeedKeyFrame` to an inter frame until it has had a key
frame. For H.264, hardware comes first (VideoToolbox on Apple), OpenH264 with
the `openh264` feature is the software backend, and `Backend` restricts a
codec to either. VP8 and VP9 run on libvpx and AV1 on libaom (encode) and
dav1d (decode), all software. `capabilities()` leaves out what this build
cannot run. The `codec` module docs hold the full contract.

## Target support

| Platform | Architecture | Notes |
|----------|-------------|-------|
| macOS | arm64, x64 | VideoToolbox H.264, in the default factory |
| iOS | arm64 (device + simulator) | VideoToolbox H.264, in the default factory |
| Linux (glibc) | x64, arm64 | bundled libc++ (ABI `__Cr`); H.264 via `openh264` feature |
| Linux (musl / Alpine) | x64, arm64 | bundled libc++; Cisco OpenH264 downloads require glibc |
| Android | arm64 | NDK + bundled libc++; MediaCodec H.264 via `with_android_hw_h264` (needs `libwebrtc.jar` on the app's classpath) |
| Windows | x64 | MSVC STL; H.264 via `openh264` feature |

## License

Apache-2.0 — see [LICENSE](../../LICENSE).

Upstream WebRTC is BSD-3-Clause + the WebRTC patent grant; attribution recorded
in the SBOM published with every prebuilt release.

The optional `openh264` feature downloads Cisco's prebuilt OpenH264 binary
(BSD-2-Clause + a separate Cisco binary license covering the AVC/H.264
patent pool for that specific binary) at runtime — see the `openh264` module
docs and the "H.264" section above for the attribution your application must
display.
