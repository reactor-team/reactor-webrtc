# Changelog

## 0.36.0 — received audio keeps its silence

A received audio track now reaches its sink with every 10 ms block while its
remote sends, silence included, so an application that keeps time by the
samples it receives sees each pause at its true length. A sink that dropped
all-zero blocks now also gets the remote's silence; code that treated each call
as speech must look at the samples. No API or ABI changes. The prebuilt release
stays `webrtc-7907-a5ddff60-p18`.

### Fixed

- **The playout pump keeps its rate when its timer wakes late.** The pump
  that drives every received audio track's sink moved its schedule to each late
  wake-up, so the delay added to every 10 ms period. On a host whose timer woke
  20 ms late, received audio reached the application at half speed; macOS CI
  virtual machines did this. The pump now repays a late wake-up with the next
  pull at once, and drops only a stall longer than 100 ms.
- **A received audio track carries the remote's silence.** Its sink was not
  called for a 10 ms block whose samples were all zero, so a remote's digital
  silence reached the application as almost nothing: 2 s of zeros between two
  tones arrived as a few milliseconds. An application that keeps time by the
  samples it receives found every pause shorter than it was. The sink now
  starts with the receiver's first RTP packet, and from then on every block
  reaches it, silence included.
  - A track whose remote never sends still reaches its sink with nothing. The
    playout pump runs for every receiver, and an empty jitter buffer gives
    all-zero blocks; skipping them was what kept a peer that sends no audio
    from feeding the application a stream of zeros, and the first packet now
    does that.
  - A track whose remote stops sending, or that the remote pauses, reaches its
    sink for about 1 s after its last RTP packet and then with nothing, as
    before. An all-zero block passes only while the receiver's packets reach
    playout; the receiver's source tracker, polled every 100 ms on the worker
    thread, tells when the last one did. Without this, a peer that once sent
    audio fed the application zeros until its track ended. A block with signal
    always passes.

## 0.35.0 — no device uptime on Apple platforms

On macOS, iOS and tvOS, the engine clock no longer says how long the device has
been up, so neither capture times nor libwebrtc's own packets carry that off the
device. No API or ABI changes, but code on those platforms that stamps frames
from host time must stamp from `time_micros()` instead. The prebuilt release is
`webrtc-7907-a5ddff60-p18`.

### Changed

- **On macOS, iOS and tvOS, libwebrtc's clock counts from the process's first
  reading instead of the device's boot.** It starts at about one hour.
  libwebrtc puts values derived from its clock on the wire (the SCTP heartbeat,
  transport feedback), and so do callers, as capture times: all of them said how
  long the device had been up, which Apple's required-reason rules do not let an
  app send. `time_micros()` reads the same clock. Only the difference between
  two readings taken in one process means anything. Linux, Android and Windows
  are unchanged.
  - A capture time taken from host time (`mach_absolute_time`,
    `CACurrentMediaTime()`, Python's `time.monotonic()`) used to be on the
    engine's clock on these platforms and no longer is. Stamp from
    `time_micros()`.
  - The prebuilt tag becomes `webrtc-7907-a5ddff60-p18`, whose Apple archives
    are built with `rtc_exclude_system_time=true`: the C++ glue supplies the
    clock. Patch 0013 now drops the unshipped `WebRTC.framework` from the iOS
    build too, because it cannot link without that clock. An archive built
    locally before this change must be rebuilt; it fails to link with a
    duplicate `webrtc::SystemTimeNanos()`.

### Fixed

- **A video frame stamped ahead of `time_micros()` keeps its metadata
  trailer**, on every platform. The trailer carries the stamp exactly and the
  frame is timed on arrival. Before, libwebrtc moved the frame's capture time to
  the present and the trailer no longer matched it.

## 0.34.0 — tvOS prebuilts

A tvOS build downloads its libwebrtc as every other platform does: the prebuilt
release `webrtc-7907-a5ddff60-p17` now has an archive for Apple TV hardware and
one for the simulator on Apple Silicon. The archives of the other platforms are
the ones 0.33.0 shipped with, and no API or ABI changes.

### Added

- **tvOS prebuilts, for Apple TV hardware and the simulator.** The prebuilt
  release `webrtc-7907-a5ddff60-p17` gains
  `reactor-webrtc-tvos-arm64-device-release.tar.zst` and
  `reactor-webrtc-tvos-arm64-simulator-release.tar.zst`. `reactor-webrtc-sys`
  downloads them for `aarch64-apple-tvos` and `aarch64-apple-tvos-sim` as it
  does on the other platforms, so a tvOS build no longer needs a libwebrtc
  built locally and given through `REACTOR_WEBRTC_LIB_DIR`. 0.33.0 resolves
  the same tag and finds them too. Both are built for tvOS 17.0. The simulator
  archive is arm64, for an Apple Silicon Mac: the Intel simulator
  (`x86_64-apple-tvos`) has none.
  - `webrtc-build.yml` builds both in its `apple` and `full` target sets, so
    every later prebuilt tag carries them. Its new `tvos` target builds them
    alone, which is how they were added to p17: the archives of the other
    platforms were not rebuilt and keep their checksums.
  - Its new `tvos-link` job links `reactor-webrtc-sys` and its tests for both
    tvOS targets against the archives of the run. A release waits for it, so
    an archive that does not link is not published.
  - `rust-toolchain.toml` installs `aarch64-apple-tvos-sim`.

### Changed

- `webrtc-build/package.sh` refuses a tvOS archive unless every object in it
  is built for the slice it is packaged as. The device and simulator archives
  are both arm64, and only each object's build platform tells them apart. An
  object with no build platform is refused too. Packaging other platforms is
  unchanged.
- `webrtc-build/publish.sh` fails if an asset the release already had differs
  after the upload. Consumers pin a published asset by its sha256, so an
  upload may add to a release and must not change it. Uploading the same bytes
  again still passes.

## 0.33.0 — H.265, and NVENC on NVIDIA GPUs

H.265 crosses a peer connection, and NVIDIA GPUs encode H.264, H.265 and AV1
with NVENC and decode H.265 with NVDEC. On an RTX PRO 6000, NVENC encodes a
720p AV1 frame in 1.7 ms where libaom takes 3.7 ms. The prebuilt becomes
`webrtc-7907-a5ddff60-p17`, and `ReactorFactoryOptions` grows, so code that
builds it through `reactor-webrtc-sys` directly needs this version's headers.

### Added

- **H.265 crosses a peer connection.** libwebrtc is built with
  `rtc_use_h265=true` on every platform. It brings H.265's RTP packetizer and
  depacketizer (RFC 7798) and its SDP negotiation (profile, tier, level,
  `tx-mode`). Before, `rtc_use_h265` followed `proprietary_codecs`, which is
  `false` outside Chromium. The H.265 that custom encoder slots advertise then
  went out on the generic packetizer, which no other endpoint reads, and a
  receiver had no depacketizer for it. No H.265 encoder or decoder comes with
  it: a custom slot or a pre-encoded track supplies the bitstream, and a
  received stream still reaches the null decoder.
- **NVENC encodes H.264, H.265 and AV1 on NVIDIA GPUs** (Linux), opt-in:
  `PeerConnectionFactoryBuilder::with_nvenc()` puts it ahead of the software
  encoders in the factory, and `VideoCodecs::builder().nvenc()` adds an
  `NVENC` hardware encoder to the standalone codecs; in Python,
  `with_nvenc()` on the builder and `VideoCodecs(nvenc=True)`. Each codec is
  offered where the first visible GPU encodes it (an RTX PRO 6000 or L20Z
  does; an A100, H100 or B200 has no encoder). VP8 and VP9 have no NVENC
  encoder.
  - The encoder is synchronous and low-latency: ultra-low-latency tuning on
    preset P4, CBR with a one-frame rate buffer, no B-frames, and an infinite
    GOP with a key frame only when one is asked for. Each key frame carries its
    sequence header. H.264 is constrained baseline in packetization mode 1, as
    OpenH264 lists it. H.265 is Main profile, Main tier, listed at level 5.2
    with `tx-mode=SRST`, as Chrome lists it. H.265 and AV1 carry the
    dependency descriptor's L1T1 structure, as libaom does for AV1.
  - NVENC is loaded at run time with `dlopen` from the NVIDIA driver
    (`libnvidia-encode.so.1`, which a container mounts only with the `video`
    driver capability), through the nv-codec-headers loader already vendored
    for NVDEC. Nothing is linked. Without a GPU, a driver or an encoder, the
    backend is left out and nothing fails.
  - A stream NVENC does not take (an odd size, one outside the GPU's limits,
    no encode session left) goes to the codec's software encoder, in a peer
    connection and in the standalone codecs. Mid-stream, a session that fails
    or a new frame size it cannot reopen at hands over to it in a peer
    connection.
- **NVDEC decodes H.265** (Main, 8-bit 4:2:0) where the GPU does, with the
  other four codecs, and so does the `NVDEC` standalone decoder.
- **H.265 runs standalone**: `VideoCodec::H265` is no longer refused by
  `VideoCodecs`, and runs where NVENC encodes it or NVDEC decodes it. It has
  no software backend, so without them creating it still fails with
  `CodecError::Unsupported`.
- **ABI.** `ReactorFactoryOptions` gains `use_nvenc` at its end, so its size
  grows from 144 to 152 and both sides assert its offset.
  `reactor_webrtc_codec_context_create` takes a `use_nvenc` argument.

### Fixed

- **A Python process with a live peer connection no longer aborts on exit
  (Linux).** WebRTC calls back on its own threads: an RTP packet reaching a
  `FrameTransform`, an ICE candidate, a data channel message. One that arrived
  while Python was finalizing asked for the GIL. CPython ended that thread with
  `pthread_exit`, whose unwind crossed the callback's `extern "C"` trampoline
  and aborted the process ("panic in a function that cannot unwind"). An
  `atexit` hook now runs before finalization. It stops callbacks from entering
  Python and waits, with the GIL released, for those already inside. A callback
  that arrives after that point does nothing: a `FrameTransform` forwards the
  frame and an inline encoder drops it.

- **A tvOS app no longer references a camera API through libwebrtc.** The tvOS
  build carried a helper category on `AVCaptureSession` that only the camera
  capturer calls, and tvOS has no camera capturer. An app links libwebrtc with
  `-ObjC`, which loads every category, so its binary referenced the class and
  the App Store asked it for `NSCameraUsageDescription`. Patch 0015 leaves the
  helper out of tvOS builds.

### Changed

- The prebuilt tag becomes `webrtc-7907-a5ddff60-p17`, for `rtc_use_h265=true`
  on every platform. It also carries patch 0015, published as p16, which
  changes the tvOS build only.
- `webrtc-build/package.sh` refuses a tvOS archive that references an
  `AVCapture*` symbol, so a new camera reference fails the local tvOS build
  instead of an App Store submission. Packaging other platforms is unchanged.

## 0.32.0 — tvOS as a build target

`reactor-webrtc-sys` builds for tvOS devices, against a libwebrtc built
locally. Nothing changes on the other platforms beyond the new prebuilt tag.

### Added

- **tvOS as a build target** (arm64 device, tvOS 17+): `webrtc-build/build.sh
  tvos arm64` builds libwebrtc for it and `reactor-webrtc-sys` links it for
  `aarch64-apple-tvos`. No tvOS prebuilt is published yet, so a tvOS build
  takes a local one through `REACTOR_WEBRTC_LIB_DIR`.

### Changed

- The prebuilt tag becomes `webrtc-7907-a5ddff60-p15`, for patches 0013 and
  0014. 0013 changes the build graph on tvOS only. 0014 lets the Windows
  build compile with Visual Studio 18.12 and changes no behavior.

## 0.31.1 — standalone decoders fall back from NVDEC

The prebuilt stays `webrtc-7907-a5ddff60-p14`: the fix is in the glue, which
is built from source, and no libwebrtc patch changed.

### Fixed

- **A standalone decoder on `Backend::Auto` falls back to software on a stream
  NVDEC does not decode,** as a peer connection's decoder does. NVDEC answers
  a stream outside its limits (VP9 or AV1 below 128x128, a bit depth it does
  not take) by asking for software, which the standalone decoder turned into
  a failed decode on every key frame. Now the codec's software decoder takes
  over from that frame on, and the decoder keeps NVDEC's name. A decoder
  opened on `Backend::Hardware` still fails on such a stream: there is nothing
  to fall back to.

## 0.31.0 — decoded pictures without copies, and RGB from NVDEC

A decoded picture is converted once, straight into the buffer that holds it
for the caller, with every decoder, and NVDEC makes its pictures RGB on the
GPU. With NVDEC on an NVIDIA B200, a 1080p frame reaches Python in about
1.1 ms instead of 2.6 ms.

The prebuilt stays `webrtc-7907-a5ddff60-p14`: the changes are in the glue,
which is built from source, and no libwebrtc patch changed.

### Added

- **`VideoDecoder::decode_into`** (Rust) and
  **`reactor_webrtc_video_decoder_decode_into`** (`reactor_webrtc_sys`):
  decode one frame and write its picture to a buffer the caller hands over
  once the picture's size is known, converted once, in place. A caller that
  keeps one buffer reuses it across frames. Every backend takes it, hardware
  or software.

### Changed

- **Standalone decoding makes no copy of the picture after converting it.**
  `VideoDecoder::decode` converts straight into the `Vec` it returns, and
  Python's `VideoDecoder.decode` straight into the numpy array it returns,
  for every backend. Before, the picture was converted into the glue's own
  buffer and copied out, and Python copied it once more. On an NVIDIA B200, a
  1080p frame decodes about 0.9 ms sooner in Python with NVDEC, OpenH264,
  libvpx and dav1d alike, and a 720p frame about 0.35 ms sooner.
- The media path's frame sink and the standalone decoder convert a picture to
  RGB24 or BGRA through one function, so both take the same route.
- That function refuses a picture whose I420 view has another size than the
  picture, instead of writing past the buffer sized for it.
- **NVDEC converts its pictures to RGB on the GPU.** A small kernel, loaded
  from PTX by the driver at run time (no NVIDIA toolkit to build), turns each
  NV12 picture into packed RGB on the decoder's own CUDA stream, and the
  picture leaves the GPU into page-locked memory. The media path's frame sink
  hands an RGB24 picture to its callback as it is, and the standalone decoder
  writes it to the caller's buffer, with no conversion on the CPU; BGRA is
  reordered from it, and any other consumer reads it as I420. Each decoder
  has its own stream, so several decode side by side. A driver that cannot
  load the kernel gets NV12 pictures, converted on the CPU, as before. RGB
  from the GPU differs from libyuv's by at most 2 per channel (it rounds in
  floating point). Together with `decode_into` above, on an NVIDIA B200
  against 0.30.0, a 1080p frame reaches Python in 1.08 ms instead of 2.58 ms
  (H.264), 1.83 instead of 3.28 (VP8), 1.37 instead of 2.92 (VP9) and 1.22
  instead of 2.71 (AV1); three 640x480 H.264 cameras decode side by side in
  0.41-0.47 ms a frame instead of 0.77, with half the CPU.

### Removed

- **`reactor_webrtc_video_decoder_decode`** and **`ReactorCodecDecodedFrame`**
  (`reactor_webrtc_sys`): nothing calls them since `VideoDecoder::decode`
  goes through `reactor_webrtc_video_decoder_decode_into`, which they
  duplicated.

## 0.30.0 — video decode on NVIDIA GPUs with NVDEC

On a Linux machine with an NVIDIA GPU, video can now be decoded on NVDEC
instead of the CPU, in a peer connection and in the standalone codecs. It is
opt-in, and without a GPU nothing changes.

The prebuilt stays `webrtc-7907-a5ddff60-p14`: NVDEC is in the glue, which is
built from source, and no libwebrtc patch changed.

### Added

- **Video decode on NVIDIA GPUs with NVDEC** (Linux, opt-in): H.264, VP8,
  VP9 (profile 0) and AV1 (main), each where the GPU decodes it. It is the
  hardware decoder of the factory
  (`PeerConnectionFactoryBuilder::with_nvdec`, `with_nvdec()` in Python) and
  of the standalone codecs (`VideoCodecs::builder().nvdec()`,
  `VideoCodecs(nvdec=True)` in Python), ahead of the software decoders. The
  CUDA driver and NVDEC are loaded from the NVIDIA driver at run time through
  the vendored, MIT-licensed `nv-codec-headers` loader, so nothing is linked
  and no NVIDIA toolkit is needed to build. On a machine without an NVIDIA
  GPU, a driver or decode of any of the four codecs, or on another platform,
  the backend is left out and video decodes as before; so does a codec the
  GPU does not decode. In a peer connection, a stream NVDEC does not decode
  (a size outside the GPU's limits, 10-bit AV1, or no decoder left on the
  GPU) falls back to the software decoder.
  The standalone codecs list it as the `NVDEC` hardware decoder of each codec
  it decodes. `CUDA_VISIBLE_DEVICES` picks the GPU. It decodes 8-bit 4:2:0,
  which is what WebRTC carries; it does not encode.

### Changed

- **`reactor_webrtc_sys` (breaking for direct users of the C API):**
  - `ReactorFactoryOptions` gains a `use_nvdec` field, in the padding at its
    end, so the struct stays 144 bytes. A struct literal that lists every
    field must add it; `Default` sets it to 0.
  - `reactor_webrtc_codec_context_create` takes a `use_nvdec` argument.

  The `reactor_webrtc` crate and the Python package only add API.

## 0.29.0 — standalone video encoders and decoders

libwebrtc's H.264, VP8, VP9 and AV1 encoders and decoders now run without a
peer connection: raw frames in, one encoded frame out per call, and back. An
application can then carry an encoded video stream over a channel of its own,
such as a data channel, with the same codec stack as its media tracks.

The prebuilt stays `webrtc-7907-a5ddff60-p14`: the codecs are in the glue,
which is built from source.

### Added

- **`reactor_webrtc::codec`** (Rust). `VideoCodecs` collects the backends this
  process can run; `capabilities()` lists them per codec and direction,
  hardware first, and leaves out what the build cannot run.
  `VideoCodecs::encoder` and `VideoCodecs::decoder` take the codec as a
  parameter, and `Backend` restricts one to hardware or software.
  - The encoder takes RGB or another `PixelFormat` with a timestamp and returns
    that frame's encoded output before it returns. It is rate-controlled
    (`bitrate_bps` and `framerate`, changed with `set_rates`), makes no
    B-frames, marks each key frame, and makes one for its first frame, a new
    frame size, the frame after an error and the frame after
    `request_key_frame()`.
  - The decoder keeps its references between calls. After `reset()`, or
    before its first frame, it answers `CodecError::NeedKeyFrame` until it gets
    a key frame.
  - One encoded frame is one Annex B access unit for H.264, one frame for VP8
    and VP9, and one temporal unit of OBUs for AV1.
  - H.264 uses VideoToolbox on Apple and OpenH264 (the `openh264` feature) in
    software. VP8 and VP9 run on libvpx, AV1 on libaom to encode and dav1d to
    decode.
- **`reactor_webrtc_sys`: the C functions and structs behind the codecs**
  (`reactor_webrtc_codec_context_*`, `reactor_webrtc_video_encoder_*`,
  `reactor_webrtc_video_decoder_*`).
- **Python: `VideoCodecs`, `VideoEncoder`, `VideoDecoder`,
  `CodecCapabilities`.** Frames are numpy `uint8` arrays of shape `(H, W, 3)`;
  numpy comes with the new `numpy` extra
  (`pip install 'reactor-webrtc[numpy]'`) and the rest of the module does not
  need it. Encode and decode release the GIL. `CodecUnsupported` and
  `CodecNeedsKeyFrame` report a codec with no backend here and a decoder
  waiting for a key frame. See "Standalone video codecs" in the package README
  and the stub for the full contract.

## 0.28.0 — TURN over TLS with Let's Encrypt certificates

libwebrtc checks a `turns:` server's certificate against a list of roots
compiled into it in 2023. That list has no ISRG root, so a TURN server with a
Let's Encrypt certificate, which is most of them, failed the TLS handshake. On
a network that allows only TCP 443, the connection then failed. Browsers are
not affected: they use their own trust store.

The prebuilt stays `webrtc-7907-a5ddff60-p14`.

### Breaking

- **Rust: `RtcConfiguration` gains `tls_cert_verifier`.** Code that builds one
  with a struct literal has to set it or use `..Default::default()`.
- **Rust: `reactor_webrtc_sys::ReactorRtcConfig` gains `tls_verify`,
  `tls_release` and `tls_userdata`.** It has no `Default`: set the first two to
  `None` and `tls_userdata` to null.

### Fixed

- **TURN over TLS accepts Let's Encrypt chains.** When libwebrtc's built-in
  roots refuse a chain, it now goes to a verifier. The default,
  `WebPkiVerifier::mozilla()`, checks it with `rustls-webpki` against the
  Mozilla roots from `webpki-roots`. libwebrtc still checks the host name
  afterwards. Python uses this default and has no new setting.

### Added

- **`TlsCertVerifier` and `WebPkiVerifier`** (Rust).
  `WebPkiVerifier::from_der_roots` takes other roots, for example the platform
  store, and `tls_cert_verifier: None` keeps the built-in roots only. See
  "TURN over TLS certificates" in `docs/configuration.md`.

## 0.27.0 — no abort when a video sender closes mid-frame

With frame metadata negotiated, every outgoing video frame goes through a frame
transformer, and libwebrtc hands each transformed frame back to the sender on a
task queue it creates for that. Closing the sender while one of those frames was
still on the queue could destroy the queue from its own thread. On Linux,
Android and Windows that aborts the process with
`Check failed: 0 == pthread_join(*handle_, nullptr) (0 vs. 35)`.

The prebuilt tag becomes `webrtc-7907-a5ddff60-p14`.

### Breaking

- **Rust: `reactor_webrtc_sys::ReactorFactoryOptions` gains a public field**,
  `sender_transform_hold_ms`. Code that builds one with a struct literal has to
  set it or use `..Default::default()`. The struct only grows at its end, behind
  `size`.

### Fixed

- **Closing a video sender no longer aborts the process** (patch 0012). When
  the sender's transform delegate is destroyed on its own queue, the queue is
  deleted from a separate thread instead of joining itself. Every other
  teardown is unchanged.

### Added

- **`with_sender_transform_hold_for_testing`** on the factory builder (Rust,
  hidden from docs): each transformed frame keeps the delegate alive that much
  longer on its queue, so a test can close a sender and hit the teardown above
  every time. Off unless set.

## 0.26.0 — the far end's jitter on outbound stats

A send stream's round-trip time and loss already came from the far end's RTCP
receiver report about it, but not its jitter, which the same report carries.
So a native client could not report the jitter of what it sends, as the
browser does.

The prebuilt tag stays `webrtc-7907-a5ddff60-p13`.

### Breaking

- **Rust: `OutboundRtpStats` gains a public field** (below). Code that builds
  one with a struct literal has to set it.

### Added

In Rust and Python:

- **`OutboundRtpStats::jitter_s`**: the jitter, in seconds, that the far end
  reports about this stream in its RTCP receiver report
  (`RTCRemoteInboundRtpStreamStats`), next to the round-trip time and loss
  from the same report. `0.0` until the first report arrives. The glue fills
  the stat entry's existing `jitter` field, so the C ABI does not change.

## 0.25.0 — RGB24 video, and audio concealment in stats

Video crossed this library's boundary as BGRA only, so a caller with RGB
pixels, as most model inputs and outputs are, converted every frame on its own
side. A video track now takes and delivers RGB24 as well, in the same native
step as the conversion to and from I420. A native client also could not tell
how much of the audio it played was made up to cover loss; inbound stats now
carry libwebrtc's sample counters for that.

The prebuilt tag stays `webrtc-7907-a5ddff60-p13`.

### Breaking

- **Rust: `VideoFrame`'s pixel field is now `pixels`** (was `bgra`), and the
  frame carries its `format`. Code that reads `frame.bgra` has to read
  `frame.pixels`.
- **Python: `push_video_frame`'s first argument is now called `pixels`.** A
  call that passes it by keyword (`bgra=...`) has to use `pixels=...`; a
  positional call is unchanged.
- **Rust: `InboundRtpStats` gains four public fields** (below). Code that
  builds one with a struct literal has to set them.

### Added

In Rust and Python:

- **RGB24 video.** Tightly packed RGB24 (`width * height * 3` bytes, R,G,B,
  rows with no padding) next to BGRA, as a parameter of the existing push and
  receive methods. In Rust, a `PixelFormat` enum (`Bgra`, the default, or
  `Rgb24`): `VideoFrame::with_format` on push, and `on_frame_as` /
  `on_frame_as_timed` on receive; `on_frame` / `on_frame_timed` stay the BGRA
  shorthand. In Python, `format="bgra" | "rgb24"` (any case) on
  `push_video_frame` and `on_video_frame`; an unknown format raises
  `ValueError`. Receive converts with libyuv's `I420ToRAW` in one step. Push
  expands to BGRA with `RAWToARGB` and then runs `ARGBToI420`, one extra native
  pass, because the libyuv in libwebrtc reads `RAWToI420`'s input as B,G,R.
  `handoff_stats` and `sink_timings` count the RGB conversion as they count the
  BGRA one. The sys crate adds `reactor_webrtc_video_track_add_sink_format` and
  `reactor_webrtc_video_track_push_frame_format_ts`; the BGRA C entry points
  are unchanged.
- **Inbound audio concealment counters** on `InboundRtpStats`:
  `total_samples_received`, `concealed_samples`, `silent_concealed_samples` and
  `concealment_events`, from `RTCInboundRtpStreamStats`. All are cumulative
  since the stream started and `0` on video. Between two reads, the change in
  `concealed_samples` over the change in `total_samples_received` is the share
  of the audio played that was concealed, and less the change in
  `silent_concealed_samples`, the share a listener could hear.
  `ReactorStatEntry` grows from 624 to 656 bytes, with the new fields at its
  end.

### Changed

- **Every video push checks its size**, for either format. A buffer shorter
  than `width * height` pixels, a zero size, or a size whose byte count
  overflows `usize` returns `Err` (`RuntimeError` in Python). Before, a short
  BGRA buffer went to the native side unchecked, and a zero-size BGRA push was
  dropped without an error.
- **The optional `openh264` feature requires patched CA trust** for its
  download client: webpki-roots 1.0.10 and rustls-webpki 0.103.16, through
  version floors on ureq and rustls that also update an existing lockfile.
  Builds without the feature keep a TLS-free dependency graph.
- **A local mac build of the prebuilt can pick its SDK** with `MAC_SDK_PATH`,
  for Xcode 27, whose SDK the lld of this milestone cannot read. CI is
  unaffected.

## 0.24.2 — data channel latency, and a factory on an x86_64 android emulator

A data channel message spent most of its time in per-packet overhead and in
round trips that dcsctp's bulk-transfer defaults add on a long path. This
release cuts both, and fixes the crash that 0.24.1's `android-x64` prebuilt hit
on every factory create.

The prebuilt tag becomes `webrtc-7907-a5ddff60-p13`.

### Added

In Rust and Python:

- **`with_sctp_tuning`** on the factory builder: `SctpTuning` in Rust,
  `with_sctp_tuning(low_latency=..., **overrides)` in Python. It overrides six
  dcsctp defaults: the initial window, the window floor after a loss, the
  initial and minimum retransmission timeouts, how long a SACK is held, and
  the window below which a SACK is sent at once. A value left unset keeps
  upstream's. `SctpTuning::low_latency()` starts at 200 packets, keeps 100
  after a loss, holds SACKs at most 20 ms and sends them at once below 1000
  packets. On a 200 ms path with 0.1% loss it takes a 1 MB command from
  5.5 s to 1.8 s median. A factory without it behaves as before.
- **`with_dc_callbacks_on_network_thread`** on the factory builder: data
  channel callbacks run on libwebrtc's network thread instead of hopping to
  the signaling thread, which cuts a 64 B ping's loopback round trip by
  30-40%. Off by default: the callbacks then hold up the network thread, so
  they must return quickly and must not call `PeerConnection` methods.

### Changed

- **Less work per SCTP packet** (patches 0007-0010): SCTP and STUN packets
  skip a no-op task on the worker thread, UDP sockets cache their IP overhead
  instead of calling `getsockname()` per send, and on Linux the datagrams a
  task sends go out in one `sendmmsg()` while reads take up to 16 datagrams
  per event. On macOS this cut the CPU per 100 KB command from ~1.85 to
  ~1.1 ms.
- **A chunked frame takes one trip to the network thread**, not three: `Send`
  and the buffered amount after it run in one blocking call. A ping between
  the runtime and the SDK in one Linux container went from 469 to 406 us
  median.

### Fixed

- **The android glue uses relative vtables on arm64 only**, as the prebuilt
  does. It used them on every android target, so on x86_64 its classes'
  vtables did not match the absolute ones libwebrtc reads, and the first call
  from libwebrtc into the glue jumped to garbage. Archives now record their
  vtable ABI in `lib/cxx_vtables`, and the glue follows it.
- **Dropping the last `DataChannel` from inside one of its callbacks** no
  longer unregisters the observer on the network thread or frees the channel
  while the callback still reads it; the release waits for the callback to
  return.

## 0.24.1 — the android x64 prebuilt

An `x86_64-linux-android` build, the ABI an Android emulator on an x86_64 host
runs, found no prebuilt and fell back to API/check-only, so linking failed.

### Added

- **`x86_64-linux-android` links the `android-x64` prebuilt**, published in
  `webrtc-7907-a5ddff60-p11` next to `android-arm64`, downloaded and checked
  against its `.sha256` the same way.

## 0.24.0 — where the engine's hand-offs spend their time

0.23.0 showed where a data-channel message's time goes on the wire. Two
hand-offs on this side were still in no stage: a chunked message's way from
`send` into libwebrtc, and a decoded frame's or a received message's way from
libwebrtc into the caller's callback. This release times both, as running
totals the caller samples.

### Breaking (`reactor-webrtc-sys` only)

- The video sink C callback that `reactor_webrtc_video_track_add_sink` takes
  gains a 7th argument, `convert_ns: i64`: the nanoseconds the native sink took
  with the frame, its conversion to BGRA included. A direct user of the sys
  crate's C API has to add it. `reactor-webrtc` and the Python binding are
  updated, and their APIs only gain methods and types.

### Added

In Rust and Python:

- **`ChunkingStats`** gains the steps of handing a chunked message to
  libwebrtc: `enqueue_s`, from `send` until the message is in the queue
  (deciding the chunking on a channel's first send, the state check, the
  queue's lock and the copy); `first_check_s`, `first_build_s` and
  `first_native_s`, the steps of handing over a message's first frame, all
  within `queue_wait_s`; and `native_send_s`, libwebrtc's `Send` of every
  frame, over `frames_sent`. `enqueue_s` and `queue_wait_s` together cover
  `send` to the first frame leaving, without overlap.

In Rust:

- **`VideoTrack::sink_timings()`**, a `VideoSinkTimings` with `convert`, from
  libwebrtc handing a decoded frame to the sink until the `on_frame` closure
  has it, and `frames`, added up since the sink was attached. It can be called
  from the closure.
- **`VideoTrack::on_frame_timed`**: `on_frame`, with each frame's share of
  `convert`, for a caller adding up its own totals alongside it.

In Python:

- **`Track.handoff_stats()`**, a `HandoffStats` with `convert_s`,
  `handoff_s` (from the native closure until `on_video_frame`'s callback is
  called: the wait for the GIL and the copy into `bytes`) and `frames`, added
  up since the callback was set.
- **`DataChannel.handoff_stats()`**, a `MessageHandoffStats` with `handoff_s`
  and `messages`, the same for `on_message`.

Each reading's times and counts describe the same frames or messages.

### Notes

The native sink times its share on `steady_clock` and hands it over in
nanoseconds. libwebrtc's `TimeMicros` is millisecond-coarse on Windows and read
a sub-millisecond conversion as zero.

The sys crate's C callback changes, which is why this is a minor release.

All crates advance to 0.24.0.

## 0.23.0 — where a data-channel message's time goes

0.22.0 showed where a video frame spends its time. A data-channel message had
no such view: the stats copy carried RTP streams and candidate pairs only, so a
slow message could not be told apart into time queued, a small congestion
window, a long round trip or loss. This release reports each of those, and
names the encoder and decoder a video stream runs, since those decide much of
its encode and decode times.

Additive. Nothing removed, nothing renamed.

### Added

In Rust and Python:

- **`StatsReport::data_channels`**: one `DataChannelStats` per channel, with
  its label, SCTP stream id, state, and messages and bytes each way. On a
  chunked channel libwebrtc sees each frame as a message, so its counts there
  are frames.
- **`DataChannel::chunking_stats()`**, a `ChunkingStats` with running totals
  since the channel opened: `queue_wait_s` and `send_s` over `messages_sent`,
  `stall_s` over `stalls` (the native buffer at its high-water mark with frames
  still queued), and `reassembly_s` over `messages_received`, with frame counts
  both ways. `None` on a plain channel.
- **`StatsReport::sctp`**, an `Option<SctpStats>` for the association: packets
  and messages each way, retransmitted packets and bytes, congestion window,
  chunks in flight, smoothed RTT, the peer's receive window, and whether
  message interleaving was negotiated. `None` before a data channel has created
  the association.
- **`OutboundRtpStats::encoder_implementation`** and
  `power_efficient_encoder`, **`InboundRtpStats::decoder_implementation`** and
  `power_efficient_decoder`: which implementation runs the stream and whether
  it is the hardware one.

### Notes

`StatsReport`, `InboundRtpStats` and `OutboundRtpStats` gain public fields,
which is why this is a minor rather than a patch release.

The SCTP metrics need patch 0006 (`DcSctpTransport::GetMetrics()`), so the
prebuilt libwebrtc moves to `webrtc-7907-a5ddff60-p11`.

`ReactorStatEntry` grew from 408 to 560 bytes, with the new fields appended and
their offsets pinned on both the C++ and Rust sides; the SCTP metrics come in
their own 80-byte struct. The glue is compiled from source, so no ABI version
changed.

All crates advance to 0.23.0.

## 0.22.1 — both ends of a channel chunk, or neither

A connection could lose every message on a data channel. The connection
reported open and media flowed, but nothing sent on a data channel arrived,
and neither side logged anything. Seen on about 3 sessions in 100 between a
runtime and a client that both offer chunking.

### Fixed

- **Data-channel chunking is recorded before the description is applied.**
  `set_local_description` and `set_remote_description` recorded the chunking
  negotiation only after libwebrtc returned. Once libwebrtc applies a
  description, the SCTP association can come up at once, so a channel could
  open inside that gap and stay plain for its whole life while the other end
  sent chunked frames. A chunked end that receives plain bytes closes the
  channel, and a plain end passes the frame headers up, so no message got
  through. The negotiation is now recorded first, and undone when libwebrtc
  rejects the description. After a timeout the record stays, since libwebrtc
  may still apply the description.
- Descriptions on a connection with chunking are now applied one at a time,
  so an undo never discards a description applied from another thread in
  between. Do not call `set_local_description` or `set_remote_description`
  from an observer callback: an apply in progress on another thread waits on
  the signaling thread, and both would stall until the timeout.

No API change. All crates advance to 0.22.1.

## 0.22.0 — where a frame's time goes

libwebrtc already measures how long each video frame spends in each stage on
both sides of a call, but the stats copy carried only the decode total and
jitter. A caller who wanted to know whether a slow frame was spent encoding,
in the pacer, waiting in the jitter buffer or decoding had nothing to read.

Additive. Nothing removed, nothing renamed.

### Added

**Per-stage totals**, in Rust and Python:

- `OutboundRtpStats`: `frames_encoded`, `total_encode_time_s` and
  `total_packet_send_delay_s` (time in the pacer, summed over packets).
- `InboundRtpStats`: `total_processing_delay_s` (from the frame's arrival to
  the end of its decode).

These are cumulative, like `total_decode_time_s`. The average over an interval
is the change in a total divided by the change in its count; the pacer delay
divides by `packets_sent`.

**`InboundRtpStats::timing_frame`**, an `Option<TimingFrameInfo>`: one video
frame stamped at capture, encode start and finish, packetization, pacer exit,
receive start and finish, and decode start and finish. It is the only
per-frame view of the capture-to-encode wait, the packetizer and the pacer.
libwebrtc reports the frame that took longest among those marked in the last
second (a frame every 200 ms, plus size outliers, told apart by `is_outlier`
and `is_timer_triggered`), and none when none arrived. The stamps come in two
groups, `sender` (`TimingFrameSenderTimestamps`) and `receiver`
(`TimingFrameReceiverTimestamps`); differences within a group are exact, across
groups only an estimate. It needs the `video-timing` RTP header extension,
which libwebrtc and Chrome negotiate by default.

[docs/configuration.md](docs/configuration.md) covers how to read all of it.

### Notes

`InboundRtpStats` and `OutboundRtpStats` gain public fields and have no
`Default`, which is why this is a minor rather than a patch release.

`ReactorStatEntry` grew from 296 to 408 bytes, with the new fields appended and
their offsets pinned on both the C++ and Rust sides. The glue is compiled from
source, so no ABI version changed.

## 0.21.0 — the frame you decoded, sooner

Two things a robot-control client found out the hard way. Per-frame metadata
could end up on the wrong frame, because the receive side matched it to
decoded frames by queue order. And every received video frame waited ~10 ms of
render smoothing before decode, with no way to turn that off.

### Fixed

**Frame metadata stays on its own frame when libwebrtc drops one.** The receive
transform strips every assembled frame's trailer, but not every assembled frame
is rendered: a decode error, the keyframe wait after one, or a frame skipped as
late each left an entry behind, and from then on every decoded frame was handed
its predecessor's metadata. Metadata is now matched to the decoded frame by SSRC
and RTP timestamp, and the entries of frames that never rendered are discarded.

**A caller's `replace_data` survives the metadata step.** With metadata
negotiated, the metadata step worked on the frame's original bytes rather than
the rewritten ones, so a `FrameTransform` that rewrote the payload was silently
undone — on send the trailer was appended to the original payload, on receive
the strip put it back. It now builds on the current payload, as the docs said.

### Added

**Playout delay**, in Rust and Python, through a new `PlayoutDelay { min, max }`:

- `PeerConnectionFactoryBuilder::with_receive_playout_delay` plays every
  received video stream within the limits, whatever the sender asks for.
  `PlayoutDelay::IMMEDIATE` (both zero) decodes each frame as soon as it is
  complete; on a loopback the wait before decode goes from ~11 ms to ~30 µs.
- `PeerConnectionFactoryBuilder::with_send_playout_delay` stamps the
  playout-delay RTP header extension on every video frame sent, for receivers
  you do not control.

Both are factory-wide: libwebrtc reads them from field trials in the factory's
`Environment`, like `with_dtls_in_stun`.

**`Transceiver::set_jitter_buffer_minimum_delay`**, a per-receiver floor
(`RTCRtpReceiver.jitterBufferTarget`), honoured from the first frame when set
before the stream exists.

**Jitter buffer stats** on `InboundRtpStats`: `jitter_buffer_delay_s`,
`jitter_buffer_target_delay_s`, `jitter_buffer_minimum_delay_s`,
`jitter_buffer_emitted_count`, and `average_jitter_buffer_delay()`
(`average_jitter_buffer_delay_s` in Python) — the per-frame wait before decode.

[docs/video-latency.md](docs/video-latency.md) covers all of it.

### Breaking

`reactor-webrtc-sys` only: the `on_frame` callback of
`reactor_webrtc_video_track_add_sink` takes two more arguments, the decoded
frame's `ssrc` and `rtp_timestamp`. Code using `reactor-webrtc` or the Python
package is unaffected. `InboundRtpStats` gains public fields, which is why this
is a minor rather than a patch release.

### Notes

`ReactorStatEntry` grew from 264 to 296 bytes, and `ReactorFactoryOptions` by
six `int`s. As in 0.15.0 the glue is compiled from source, so no ABI version
changed; the stats struct pins the offsets of its three new delays, which share
a width and a unit.

## 0.20.0 — which transceiver, which codec

`get_stats` said whether a stream was audio or video, but not which track it
belonged to or what it was encoded with. A reader with one track of each kind
could get by on `kind`; one with two video tracks could not tell them apart,
and nothing in the report named the codec at all. Both are what a client needs
to report per-track quality the way the browser does, where every RTP stream
carries its `mid` and a `codecId` pointing at its codec.

Additive. Nothing removed, nothing renamed.

### Added

**`mid` and `codec_mime_type` on both stream types**, each an `Option<String>`.
`mid` is the transceiver the stream belongs to (`RTCInboundRtpStreamStats::mid`,
`RTCOutboundRtpStreamStats::mid`); match it against `Transceiver::mid`.
`codec_mime_type` is the codec's mime type (`"video/VP9"`, `"audio/opus"`),
followed through the stream's `codec_id` to its `RTCCodecStats` the same way the
send path's RTT is followed through `remote_id`. Both are `None` until the
stream has been negotiated and has a codec. Python gets the same two attributes,
as `Optional[str]`.

### Notes

The C ABI struct grew by two fixed 32-byte string buffers. A `mid` too long to
fit is reported as absent rather than truncated, because a truncated mid could
match a transceiver it does not belong to. As in 0.15.0 the glue is compiled
from source, so no ABI version changed; both copies of the struct pin the
offsets of the two strings as well as the new size, since they share a width
and swapping them on one side would leave the size unchanged.

## 0.19.1 — Default native archive p10 in every build

`reactor-webrtc-sys`'s fallback prebuilt tag, used when `WEBRTC_VERSION` is
not readable (a build from the crate rather than this repository), now names
`webrtc-7907-a5ddff60-p10`; 0.19.0 left it on p9 in the source, which lacks
libwebrtc patch 0005, so such a build would ignore `with_dc_chunking`'s
`max_burst`. The crates published as 0.19.0 already carried p10, since the
release workflow rewrites the fallback before publishing. All crates advance to
0.19.1; no API change.

## 0.19.0 — Large data-channel messages (max_burst and chunking)

A data-channel message used to take several round trips once it passed a few
KB, and could not exceed 256 KiB on the wire or 16 MiB queued without
libwebrtc closing the channel. Both limits go, for peers that opt in.

- `PeerConnectionFactoryBuilder::with_dc_chunking(DcChunking)` sets dcsctp's
  `max_burst` for every data channel of the factory (libwebrtc patch 0005,
  default 256 instead of upstream's 4): a 100 KB message takes about one round
  trip instead of five. It also offers chunking to every connection, through
  a session-level `a=x-reactor-dc-chunking:1 max-message-size=<bytes>`
  attribute that an answerer mirrors only when its own factory chunks.
  `RtcConfiguration::dc_chunking` (default `true`) opts one connection out.
- On a chunked channel (negotiated, ordered and fully reliable; see
  `DataChannel::is_chunked`) `send` accepts messages up to 64 MiB, queues up
  to 128 MiB beyond libwebrtc's buffer and feeds it 64 KiB frames, never
  letting that buffer near the 16 MiB at which libwebrtc closes a channel.
  `on_message` fires once per whole message. A refused send returns
  `Error::DataChannel(DcSendError::{TooLarge, QueueFull})` and leaves the
  channel open. New: `DataChannel::drain`, `close(drain_timeout)`, `ordered`,
  `reliable`, `PeerConnection::dc_chunking` and `dc_chunking_negotiated`.
- The framing, the SDP helpers and the send queue live in a new sans-I/O
  crate, `reactor-webrtc-dc-chunking`, which builds for wasm32 so the browser
  SDK can implement the same wire format.
- Python: `PeerConnectionFactoryBuilder.with_dc_chunking(...)`,
  `RtcConfiguration(dc_chunking=...)`, the new `DataChannel` methods
  (`drain` is awaitable), and `DataChannelMessageTooLarge` /
  `DataChannelQueueFull`, both `RuntimeError` subclasses.

Breaking (0.x): `DataChannel`'s callback setters take `&self`, and
`on_open`, `on_close` and `on_state_change` are independent instead of
replacing one another. The glue ABI version advances 4 -> 5. All crates
advance to 0.19.0, and the default native archive is
`webrtc-7907-a5ddff60-p10`.

Known limitation: dcsctp can stall for tens of seconds recovering from the
first loss episode of a large transfer that overruns a queue on the path, at
any `max_burst`.

## 0.18.0 — Faster connection setup (WARP: SPED + SNAP)

Expose the two WARP connection-setup opt-ins our pinned libwebrtc already
carries but the binding never reached. Both default to off, and both need the
peer to opt in too — against a peer that has never heard of either, setup
falls back to the normal path.

- SNAP (`RtcConfiguration::sctp_snap`) puts this side's SCTP INIT parameters
  in the data m-section, so a data channel skips the cookie exchange.
- SPED (`PeerConnectionFactoryBuilder::with_dtls_in_stun`) carries the DTLS
  handshake inside the ICE binding requests instead of waiting for ICE to
  settle. It requires ECDSA certificates.

The glue ABI version advances 3 -> 4. All three crates advance to 0.18.0; the
default native archive remains `webrtc-7907-a5ddff60-p9`.

## 0.17.4 — Android JNI registration packaging

Include the generated `GEN_JNI` registration class in the Android WebRTC JAR,
so R8 consumers can resolve all JNI wrappers. All three crates advance to
0.17.4 and the default native archive is `webrtc-7907-a5ddff60-p9`.

## 0.17.3 — Complete Android JNI distribution

Include generated JNI wrapper classes in the Android WebRTC JAR and reject
missing runtime classes before packaging. This fixes R8 missing-class errors
and missing Java-to-native callback wrappers in downstream Android apps.

All three crates advance to 0.17.3. The default native archive, including the
fallback embedded in the published sys crate, is `webrtc-7907-a5ddff60-p8`.

## 0.17.2 — Android C++ ABI compatibility

Match the glue to libwebrtc’s relative-vtable ABI on Android, preventing a
crash during synthetic audio-device creation. All three crates advance to
0.17.2; the default native archive remains `webrtc-7907-a5ddff60-p7`.

## 0.17.1 — Android Java namespace and iOS linking fixes

Release `reactor-webrtc-sys`, `reactor-webrtc`, and `reactor-webrtc-py` in
lockstep at 0.17.1. The default native build is `webrtc-7907-a5ddff60-p7`,
including the fallback embedded in the published sys crate.

- Relocate Android WebRTC and JNI Zero Java classes to match the native JNI
  package prefix. Require and validate the matching JAR before packaging.
- Link `Network.framework` on iOS to resolve WebRTC network-monitor symbols.


## 0.17.0 — the feedback a stream carried

`get_stats` reported what a stream delivered and what went missing from it, but
not what either endpoint asked for when packets did not arrive. That request
traffic is the earliest reading available: a retransmission that arrives in time
repairs the stream, so a path deteriorating shows up here while the picture is
still intact and loss has not moved yet.

Additive. Nothing removed, nothing renamed.

### Added

**`nack_count`, `pli_count` and `fir_count` on both stream types.** Which way
they point follows from the type. On `InboundRtpStats` this endpoint sent them,
about media it was not receiving. On `OutboundRtpStats` the far end sent them,
about media this endpoint was sending — and there only `nack_count` had even an
indirect stand-in, in `retransmitted_packets_sent`, which counts the packets
sent in answer rather than the requests and cannot tell a request that went
unanswered from one that did.

The two levels are worth reading apart. A NACK asks for one packet again. A
Picture Loss Indication says the decoder cannot continue and needs a fresh
keyframe, which is the step from a path that is repairing itself to a picture
breaking up — and answering one costs a keyframe, so it is a bitrate spike with
a cause attached. `fir_count` serves the same purpose as `pli_count`, and which
one a decoder sends depends on the codec, so a reader after "the stream had to
be restarted" wants the two together.

### Changed

**The layout guard pins offsets, not just the size.** The C struct and its
`repr(C)` mirror are hand-written, and the size assertion they already carried
misses a transposition: two fields of the same width swapped on one side only
leaves the size unchanged, and the symptom is one counter reporting another's
value. Both sides now assert the offsets of the three feedback counters as well.

## 0.16.0 — Alpine / musl support

Release `reactor-webrtc-sys`, `reactor-webrtc`, and `reactor-webrtc-py` in
lockstep at 0.16.0. Use the `webrtc-7907-a5ddff60-p6` native build, including
the fallback embedded in the published sys crate.

- Add Linux musl prebuilts for x86_64 and aarch64 (`linux-musl-x64` and
  `linux-musl-arm64`). The p6 build uses an Alpine 3.22 sysroot, packages
  matching libc++ archives, and runs the Rust library tests on musl before upload.
- Select Linux prebuilts by Cargo's target environment as well as architecture.
  Reject a prebuilt with the wrong libc instead of attempting to link it.

## 0.15.0 — the stats report says which stream is which

`get_stats` reported a subset of libwebrtc's report, and the subset was narrower
than a client needs. Building `get_stats()` for the Reactor Python and C++ SDKs
turned up four fields those SDKs could not fill and one absence that forced them
to answer a different question than the browser does.

Additive except for two counters that widen from `u32` to `u64` — see Fixed.
Nothing removed, nothing renamed.

### Added

**`kind` on both stream types** (`RTCRtpStreamStats::kind`, as `StreamKind`).
The one that changes an answer rather than adding one. Without it a reader has
only the SSRC and cannot tell which of several receive streams is the video one
— so "the video stream's jitter" was not a question that could be asked, and
consumers aggregated across every stream instead.

**Most of the candidate pair.** `nominated` is the pair ICE actually selected;
before it, "selected" had to be inferred from `state` plus `priority`. Also
`writable`, `total_round_trip_time_s`, the pair's own `bytes_sent` /
`bytes_received` / `packets_sent` / `packets_received`, and
`available_outgoing_bitrate_bps` / `available_incoming_bitrate_bps` — the
congestion controller's own estimates, which nothing else substitutes for.

**`local_candidate_type` and `local_relay_protocol`** (`IceCandidateType`,
`RelayProtocol`), resolved through the pair's `local_candidate_id`.
`IceCandidateType::Relay` is what says a session is going through TURN, which is
the first thing worth knowing when latency is bad. It lives on a stat type the
glue did not visit at all.

**Frame counters.** `frames_per_second`, `frame_width` / `frame_height`, plus
`frames_decoded` / `frames_dropped` inbound and `frames_sent` outbound.

### Fixed

**Three packet counters were narrowed to 32 bits and wrapped silently.**
libwebrtc reports `RTCSentRtpStreamStats::packets_sent`,
`RTCOutboundRtpStreamStats::retransmitted_packets_sent` and the candidate
pair's `packets_sent` / `packets_received` as `uint64_t`; the C ABI struct
declared all of them `uint32_t`. A connection carrying a thousand packets a
second passes 2^32 in about seven weeks, after which a cumulative counter
appears to go backwards — the one thing a cumulative counter must not do.

`OutboundRtpStats::packets_sent` and
`OutboundRtpStats::retransmitted_packets_sent` are therefore now `u64`. That is
this release's only breaking change, and it is a widening: `let n: u64 =
stats.packets_sent` keeps working, `let n: u32` does not.
`InboundRtpStats::packets_received` stays `u32`, because
`RTCReceivedRtpStreamStats` genuinely reports 32 bits there.

**`OutboundRtpStats::round_trip_time_s` was a hard `0.0`.** libwebrtc moved the
send path's RTT out of `RTCOutboundRtpStreamStats` in M7907 and into the
receiver's report about us (`RTCRemoteInboundRtpStreamStats`); the field stayed
declared and stopped being assigned. Every caller reading it since that
milestone bump got a zero, which reads as a zero-latency link rather than as a
missing measurement.

Now followed through `remote_id`, along with `total_round_trip_time_s`,
`fraction_lost` and `packets_lost` from the same report — the send path's loss
numbers, equally absent before. It still reports `0.0` until the far end has
sent an RTCP receiver report, so a zero means "not measured yet"; the loopback
test waits for the value rather than for a frame count, because a lookup that
matches nothing is exactly the failure this had.

### Notes

The report's C ABI struct grew, and `glue/reactor_webrtc.cpp` is compiled from
source on every build, so no ABI version changed. What does need care is the
hand-written `repr(C)` mirror in `reactor-webrtc-sys`: both copies now carry a
size assertion against the same number, so editing one without the other fails
the build instead of shifting every field after it.

## 0.14.1 — say when a sender has encodings to write

`set_send_bitrate` documented itself as callable "before or after negotiation".
That is true of a transceiver from `add_transceiver`, which seeds a default
encoding, and false of the shape every answerer actually has:

| Transceiver from | audio | video |
|---|---|---|
| `add_transceiver` | has encodings | has encodings |
| applying a remote description | **none until the local description is applied** | has encodings |

An answerer that bounds its audio senders while building the answer gets
`sender has no encodings`, which took down a whole negotiation in
reactor-runtime before the cause was clear.

The refusal now names the cause and when the call becomes valid, rather than
leaving the reader to inspect their own track plumbing.

Only the *default* being lifted is video-specific — it is keyed on frame size.
The bounds themselves apply to an audio sender too, capping its allocation. So
an answerer that only wants to clear that default can bound its video senders
while building the answer; one that also wants an audio bound applies it after
`set_local_description`.

Docs corrected in the Rust API, the C ABI and `docs/configuration.md`. No API
change.

## 0.14.0 — per-sender bitrate bounds

`PeerConnection::set_bitrate` bounds the congestion controller's estimate for
the whole connection. Nothing bounded a single sender, and that is the ceiling
which actually caps a video encoder: with no explicit per-stream maximum,
libwebrtc derives one from the frame size alone, and it is **2500 kbps for
anything above 960x540**. 720p, 1080p and 4K all cap at 2.5 Mbps, and no amount
of congestion-control headroom lifts it — the two ceilings are conjunctive, so
the lower one wins.

Additive. Nothing removed, nothing renamed.

### Added

`Transceiver::set_send_bitrate(min_bps, max_bps)` — sets
`RtpEncodingParameters::min/max_bitrate_bps` on the sender's first encoding.
Callable before or after negotiation, and again to change the bounds mid-call.

```rust
// Let a 1080p track use up to 8 Mbps instead of libwebrtc's 2.5.
transceiver.set_send_bitrate(None, Some(8_000_000))?;
```

```python
await transceiver.set_send_bitrate(max_bps=8_000_000)
```

Both bounds are optional; `None` leaves one at the libwebrtc default. A
negative value is refused rather than read as "unset" — `None` is how a bound
is left alone, so a negative is far likelier to be a typo or an arithmetic slip
than a request, and quietly removing a cap somebody set would be the opposite
of what was asked. `min_bps` above `max_bps` is refused too, with a message
naming the pair, which libwebrtc's own rejection does not.

The C ABI gains `reactor_webrtc_rtp_transceiver_set_send_bitrate`, where `-1`
— and only `-1` — spells "leave at the default".

See the new "Per-sender bitrate limits" section in
[`docs/configuration.md`](docs/configuration.md), which spells out how this
ceiling relates to `set_bitrate`'s. They are easy to confuse and only one of
them lifts the default.

## 0.13.0 — composable factory builder + per-track options

The factory learns a single composable builder, tracks learn per-track
options, and everything semantic moved out of the factory constructors
into `create_*_track` calls — where it always belonged.

Rust is a breaking release across most of the factory/track surface
(everything below). **Python keeps its existing API entirely** — the same
names keep working (`push_video_frame`, `push_pcm`, `on_video_frame`, …);
the new capabilities are additions only. See the Python paragraph after
the Rust table.

### Removed in Rust (with the exact replacement)

| Removed | Replacement |
|---|---|
| `PeerConnectionFactory::new()` | `PeerConnectionFactory::builder().build()?` |
| `PeerConnectionFactory::with_adm(mode)` | `builder().with_adm(mode).build()?` |
| `PeerConnectionFactory::with_adm_apm(mode, apm)` | `builder().with_adm(mode).with_apm(apm).build()?` |
| `PeerConnectionFactory::with_platform_adm()` | `builder().with_platform_adm().build()?` |
| `PeerConnectionFactory::with_openh264(path, mode, apm)` | `builder().with_openh264(&path).build()?` |
| `PeerConnectionFactory::with_custom_video_encoder(enc)` | `create_video_track_with_options(id, { encoder: Some(TrackVideoEncoder::Inline(cb)), … })` |
| `PeerConnectionFactory::with_encoded_video_track(id, w, h)` | `create_video_track_with_options(id, { encoder: Some(TrackVideoEncoder::PreEncoded(PreEncodedOptions::new(w, h))), … })` → `LocalVideoTrack::Encoded` |
| `PeerConnectionFactory::encoded_video_builder()` (a.k.a `EncodedVideoBuilder`, `MixedVideoTrack`) | `create_video_track_with_options`, one call per track — raw and pre-encoded mix freely on one factory |
| `CustomVideoEncoder`(public) | `TrackVideoEncoder::{ PreEncoded, Inline }` (one slot mechanism; `InlineEncoderCallback` alias) |
| `Track::push_video_frame(_at)` | `VideoTrack::push_frame(VideoFrame::new(..))` / `push_frame_at(.., capture_time_us)?` |
| `Track::push_video_frame_with_metadata(_at)` | `VideoTrack::push_frame_with_metadata(_at)(frame, user_data)?` |
| `Track::push_pcm(_at)` | `AudioTrack::push_frame(AudioFrame::new(..))` / `push_frame_at(..)` |
| `EncodedVideoTrack::push_encoded_frame(_with_metadata)` | `EncodedVideoTrack::push_frame(_with_metadata)` |
| `Track::on_video_frame` / `on_audio_frame` | `VideoTrack::on_frame` / `AudioTrack::on_frame` |
| `PeerConnectionObserver::on_track` with `(MediaKind, Track)` | `on_track` with one [`RemoteTrack`](Video/Audio) per call |
| `PeerConnectionFactory::create_audio_track_with_local_source(id)` | **kept as a deprecated shim** over `create_audio_track_with_options(id, { source: AudioTrackSource::LocalPush, … })` — deprecated but functional so 0.12 callers keep building |
| FFI `reactor_webrtc_factory_create(_with_adm/_with_adm_apm/_with_custom_video_encoder/_with_openh264)` | FFI `reactor_webrtc_factory_create(const ReactorFactoryOptions*, err, err_cap)` |
| FFI `reactor_webrtc_audio_track_create_with_local_source` | `reactor_webrtc_audio_track_create(factory, id, const ReactorAudioTrackOptions*)` |

### Added in Rust

**Composable factory builder** — process-physical knobs only, everything
else moved to track options:

```rust
let factory = PeerConnectionFactory::builder()
    .with_platform_adm()             // or .with_synthetic_adm() / .with_adm(mode)
    .with_apm(ApmConfig { .. })      // DSP chain, all-off default
    .with_metadata(true)             // factory-wide frame-metadata kill switch
    .with_openh264(&lib_path)        // feature-gated OpenH264 registration
    .build()?;
```

**Per-track video options** — `VideoTrackOptions { encoder, h264_backend, frame_metadata }`:

```rust
// Pre-encoded (push already-encoded bytes at your own pace):
let screen = factory.create_video_track_with_options("scr", {
    let mut o = VideoTrackOptions::default();
    o.encoder = Some(TrackVideoEncoder::PreEncoded(PreEncodedOptions::new(1920, 1080)));
    o.frame_metadata = Some(false);        // drop this track's trailers
    o
})?;

// Inline encoder callback (libwebrtc calls you with every raw frame):
let v = factory.create_video_track_with_options("cam", {
    let mut o = VideoTrackOptions::default();
    o.encoder = Some(TrackVideoEncoder::Inline(Box::new(|raw| encode(raw)?)));
    o.frame_metadata = Some(false);
    o
})?;
```

Any mix of raw / pre-encoded / inline tracks shares one factory; the
positional slot-assignment rule is documented on `create_video_track`.
`H264Backend { VideoToolbox, OpenH264 }` selects the H.264 engine per raw
track (Auto = platform default: VideoToolbox on Apple, OpenH264 elsewhere;
a forced-but-unusable backend fails at track creation).
`VideoTrackOptions::frame_metadata: Option<bool>` overrides the per-track
trailer.

**Per-track audio options** — `AudioTrackOptions { source: Adm|LocalPush, echo_cancellation, noise_suppression, auto_gain_control, high_pass_filter: Option<bool> }`. `LocalPush` is the per-track push pipe (music next to mic).

**Typed media wrappers** — `VideoTrack` / `AudioTrack` / `EncodedVideoTrack`
(local and remote) alongside the untyped `Track` core (everything pushes via
`push_frame` and friends; pushing onto a remote track is an `Err`). `on_track`
delivers `RemoteTrack::{ Video, Audio }`.

**Encoder feedback** — `EncoderFeedback::{ KeyFrameRequest, RateUpdate { bitrate_bps, framerate_fps } }` through
`EncodedVideoTrack::on_encoder_feedback` (pre-encoded) and
`VideoTrack::on_encoder_feedback` (inline). SetRates was a silent
no-op for custom encoders previously — BWE now actually reaches your code.
Answer a `KeyFrameRequest` by pushing an IDR promptly.

**Example upgrades** — `pre_encoded` (IDR-on-demand via feedback), `multi_track`
(all three modes side by side), `openh264_codec` (both H.264 choices in one
factory), `music_mic_simulated` (portable mic+music showcase) and
`music_and_mic` (real device).

### Behavioral notes worth a second look

- **SDP advertisement is now dynamic**: H264/H265 are claimed exactly when a
  custom slot could feed a bitstream (pre-encoded/inline slots present) or a
  real backend exists — plain factories keep the builtin set. Decoder-side
  blacklist got stricter for plain factories (they never silently negotiate a
  codec they can't decode).
- **macOS + registered OpenH264**: explicit registration no longer outranks
  VideoToolbox for raw tracks on Auto; force it per track when you prefer it.
- **Every raw track creation reserves a registry slot**, so a raw track can
  no longer steal another track's pre-encoded slot by side effect.
- **Python stays compatible**: names intact; new in 0.13 are
  `PeerConnectionFactoryBuilder` (also `PeerConnectionFactory.builder()`),
  `create_video_track_with_options` / `create_audio_track_with_options`,
  `on_encoder_feedback` (+ `KeyFrameRequest`, `RateUpdate`,
  `AudioTrackSource`, `H264Backend`, `RawVideoFrameInfo`) and, on wheels built
  with the feature, `builder.with_openh264(lib_path)` /
  `H264Backend.OpenH264`.

### Milestone

[REA-5601](https://linear.app/reactor-team/issue/REA-5601) — full stack under
milestone *v0.13 — composable factory builder + per-track options*.
