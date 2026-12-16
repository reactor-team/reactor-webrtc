# libwebrtc patch series

Our deterministic patches on top of upstream Google WebRTC, applied by the build
in order after syncing the pinned ref.

- **Applied by:** `webrtc-build/build.sh` (POSIX) and `webrtc-build/build.ps1`
  (Windows), with `git apply --3way` (Windows normalizes the patched files to LF
  first — the checkout is CRLF).
- **Pinned ref:** `WEBRTC_BRANCH`/`WEBRTC_COMMIT` in `../../WEBRTC_VERSION`.
- **Versioning:** bump **`REACTOR_PATCH_LEVEL`** in `../../WEBRTC_VERSION`
  whenever this series changes (even without a milestone bump). It becomes the
  `-p<level>` suffix of the release tag `webrtc-<milestone>-<commit>-p<level>`,
  so consumers can tell two builds of the same upstream commit apart.
- **`--3way`:** on upstream drift `git apply` falls back to a 3-way merge against
  the blobs the patch references, so a patch keeps applying across minor upstream
  changes (and fails loudly, rather than silently mis-applying, if it can't).

Keep patches **minimal and well-commented** — every hunk should be greppable
back to this file (each carries a `Reactor:` comment). Prefer doing things in the
**glue or gn args** over patching upstream where possible (see "Not patches"
below); a patch is only warranted when neither can express the change.

---

## Applied

### 0001 — add builtin codec factories

`0001-webrtc-add-builtin-codec-factories.patch` · touches `BUILD.gn` (+6 lines)

**What.** Adds four deps to the `//:webrtc` umbrella target:

```
api/audio_codecs:builtin_audio_encoder_factory
api/audio_codecs:builtin_audio_decoder_factory
api/video_codecs:builtin_video_encoder_factory
api/video_codecs:builtin_video_decoder_factory
```

**Why.** The `//:webrtc` umbrella is built as a `complete_static_lib` — the one
monolithic `libwebrtc.a` we ship. Upstream's umbrella pulls in
`create_peerconnection_factory` / `enable_media` but *not* these "leaf"
convenience factories, so a consumer linking only `libwebrtc.a` gets
`undefined symbol: webrtc::CreateBuiltinVideo{Encoder,Decoder}Factory()` (and the
audio equivalents). Our glue calls exactly those helpers to build a
`PeerConnectionFactory`, so they must be in the archive.

**How it works.** Adding them to the umbrella's `deps` pulls each factory **and
its transitive closure** into the `complete_static_lib`: the simulcast encoder
adapter, the internal VP8/VP9/AV1 software codecs, the software-fallback wrapper,
the builtin audio codecs (Opus, G722, PCMU/PCMA), etc. That is why the final lib
must be linked **whole-archive** (`static:+whole-archive=webrtc` in `build.rs`) —
the members have back-references the linker won't otherwise revisit — with a
final `-dead_strip`/`--gc-sections` to drop what the FFI doesn't use.

**Verify.** The `reactor-webrtc-sys` lib-link test prints the live factory codec
list, e.g. `opus, G722, PCMU, PCMA, VP8, AV1, VP9`. (H.264 is intentionally off
here — `rtc_use_h264=false`, since macOS/iOS have hardware H.264 available via
VideoToolbox instead of a software codec compiled into `libwebrtc.a`. That HW
path isn't wired into the glue yet, though — see `crates/reactor-webrtc/README.md`
→ "Target support" for the current, real per-platform H.264 status, and
`crates/reactor-webrtc-sys/src/openh264.rs` for the software path Linux/Windows
get instead.)

---

### 0002 — Android JNI package prefix, compat aliases and complete Java distribution

`0002-android-jni-package-prefix.patch` · touches `third_party/jni_zero/jni_zero.gni`
and `third_party/jni_zero/codegen/header_common.py`. Its Android half lives in
`../configure-android-jni-build.py`, which rewrites `sdk/android/BUILD.gn`
structurally: that file churns upstream every milestone, so a context diff for
it goes stale far faster than the jni_zero hunks.

**What.** Three coordinated changes, applied together for Android builds:

1. Adds a `declare_args() { android_jni_package_prefix = "" }` GN variable to
   `jni_zero.gni` and wires it as `--package-prefix <value>` into both the
   `generate_jni_registration` and `generate_jni_impl` templates (the two paths
   that invoke `jni_zero.py`). When the arg is non-empty, every JNI-generated
   Java class gets the prefix prepended to its package name.

2. Extends `class_accessors()` in jni_zero's C++ header codegen to emit a
   backward-compat `#define` alias whenever a package prefix is active:

   ```cpp
   // generated (new):
   inline jclass inc_reactor_org_webrtc_Foo_clazz(JNIEnv* env) { … }
   // alias (new, from this patch):
   #define org_webrtc_Foo_clazz inc_reactor_org_webrtc_Foo_clazz
   ```

3. `configure-android-jni-build.py` configures `dist_jar("libwebrtc")` to
   relocate WebRTC and JNI Zero Java bytecode using the same prefix (p7), sets
   `direct_deps_only = false` to include transitive generated `*Jni` wrappers
   (p8), and adds a `reactor_jni_registration_java` target that carries
   `GEN_JNI` into the dist JAR (p9). The package validator checks both
   namespace relocation and closure of runtime references within those two
   owned namespaces.

**Why.** WebRTC's Android SDK ships Java classes under `org.webrtc.*`. Setting
`android_jni_package_prefix = "inc.reactor"` in `build.sh` produces
`inc.reactor.org.webrtc.*` Java classes in `libwebrtc.jar` and the matching
`Java_inc_reactor_org_webrtc_*` JNI symbols in `libwebrtc.a`, avoiding
collisions with any other WebRTC consumer in the same process.

The GN change alone is insufficient: it renames every generated `_clazz` C++
identifier from `org_webrtc_*` to `inc_reactor_org_webrtc_*`, but four static
`.cc` files in `sdk/android/src/jni/` (`encoded_image.cc`, `stats_observer.cc`,
`ice_candidate.cc`, `media_stream.cc`) reference the old names directly and fail
to compile. Patching all four is brittle; emitting the alias in the generator
fixes the root cause once. The generated names and compatibility aliases must remain paired. The Java
distribution must also include matching bytecode and its generated wrappers.

**How it works.** `jni_zero.py` already supports `--package-prefix` natively
(it is used by Cronet for `"internal"`). The missing piece was a GN-level arg
to activate it project-wide. This patch adds that arg; `build.sh` sets it to
`"inc.reactor"` for the Android target. The same mechanism Cronet uses
(`_cronet_renaming_extra_args`) is the model.

**Note.** This patch spans `sdk/android/BUILD.gn` in the source checkout and
`third_party/jni_zero/`, tracked by the pinned third-party checkout. `build.sh`
restores the touched files before syncing and reapplies the patch from `src/`,
using `patch -p1` as the fallback from `git apply`.

**Verify.** After an Android build, `jar tf out/android-*/lib.java/sdk/android/libwebrtc.jar`
should list `inc/reactor/org/webrtc/PeerConnection.class`, generated wrappers
such as `inc/reactor/org/webrtc/JniCommonJni.class`, and JNI Zero runtime classes.
`check-android-jar.py` must pass before packaging; test the resulting JAR in an
R8-minified Android consumer as well.
`nm libwebrtc.a | grep Java_` should show `Java_inc_reactor_org_webrtc_*` symbols.
Android build completes without `use of undeclared identifier 'org_webrtc_*_clazz'` errors.

---

### 0003 — disable CREL relocations for linux/arm64

`0003-disable-crel-for-arm64.patch` · touches `build/config/compiler/BUILD.gn` (+3/-1 lines)

**What.** Extends an existing upstream exclusion in the `compiler` config so
`current_cpu != "arm64"` is also required before `-Wa,--crel,--allow-experimental-crel`
is added to `cflags` on Linux.

**Why.** Upstream already excludes `arm`/`s390x` from CREL (compact
relocations) because it segfaults there (see the upstream `TODO(crbug.com/376278218)`
and the linked `llvm-project` issue in the patch context) — but not `arm64`.
`reactor-webrtc-sys` links the prebuilt `libwebrtc.a` on Linux arm64 hosts with
**GNU ld**, not lld, and GNU ld does not yet support CREL relocations: a
`libwebrtc.a` compiled with them fails to link there with relocation errors.

**How it works.** One-line change to the existing `if` condition — no new gn
arg, no build.rs change. The linux/arm64 build (cross-compiled from x86_64,
see the parent `README.md` → "Bundled libc++") simply never emits CREL for
its objects, so GNU ld reads a compatible archive.

**Verify.** `reactor-webrtc-sys`'s lib-link test links and runs on Linux
arm64 without relocation errors from the linker.

---

### 0004 — Apple VideoToolbox H.264

`0004-webrtc-add-apple-videotoolbox-h264.patch` · touches `BUILD.gn` (+7 lines)

**What.** Adds two deps to the `//:webrtc` umbrella target, for `is_mac ||
is_ios`:

```
sdk:native_api
sdk:videotoolbox_objc
```

**Why.** Despite docs claiming macOS/iOS get H.264 "via VideoToolbox instead",
that was never actually true: the umbrella's only existing Apple-specific dep
is `if (is_ios) { deps += [ "sdk:framework_objc" ] }` (added upstream, not by
us), and `sdk:framework_objc` is an `apple_framework_bundle_with_umbrella_header`
— a bundle target that contributes **no object files** to a
`complete_static_lib`. Confirmed empirically: downloading both the current
`mac-arm64` and `ios-arm64-device` prebuilts and running
`nm libwebrtc.a | grep -i 'RTCVideoEncoderFactoryH264\|ObjCToNativeVideoEncoderFactory'`
returns nothing on either, and `ar t libwebrtc.a | grep -i objc` has zero
matches — the ObjC video-codec object files simply aren't in the archive on
any Apple platform today, mac included (which had no Apple-specific dep at
all before this patch).

**How it works.** `sdk:videotoolbox_objc` (`rtc_library`) is the real
VideoToolbox-backed `RTCVideoEncoderFactoryH264`/`RTCVideoDecoderFactoryH264`
Objective-C classes. `sdk:native_api` (`rtc_library`) is the C++ bridge
(`ObjCToNativeVideoEncoderFactory`/`ObjCToNativeVideoDecoderFactory` in
`sdk/objc/native/api/video_{encoder,decoder}_factory.mm`) our glue needs to
turn an `id<RTCVideoEncoderFactory>` into a native `webrtc::VideoEncoderFactory`.
Both are plain `rtc_library()` targets (not bundles), so — like 0001's builtin
factories — adding them to the umbrella's `deps` pulls their object files and
transitive closure straight into `libwebrtc.a`.

**Verify.** *Patch applies cleanly*: checked with `git apply --check` against
the real pinned-commit `BUILD.gn` (fetched from
`webrtc.googlesource.com` at `WEBRTC_COMMIT`), not yet against a live
`gclient sync` checkout. *Symbols land*: not yet verified — needs a real
`build.sh mac arm64` / `build.sh ios arm64` run (this repo's dev sandbox has
no depot_tools/ninja toolchain); after that, `nm libwebrtc.a` should show
`RTCVideoEncoderFactoryH264`/`ObjCToNativeVideoEncoderFactory` where it
previously showed nothing (see "Why" above for the exact before-state).

---

### 0005 — configurable dcsctp `max_burst`

`0005-dcsctp-configurable-max-burst.patch` · touches `media/sctp/dcsctp_transport.cc` (+13 lines)

**What.** `DcSctpTransport::CreateDcSctpOptions` reads the field trial
`WebRTC-DcSctp-MaxBurst/<n>/` and, when `n > 0`, uses it as
`DcSctpOptions::max_burst`. Unset (or `<= 0`) keeps upstream's default of 4, so
the patch changes nothing until a caller sets the trial.

**Why.** dcsctp sends at most `max_burst` packets per `Send()` and per incoming
SACK, and the receiver SACKs every second packet. A message larger than ~4
packets (~4.6 KB of payload) therefore leaves in bursts of 4, 8, 16, … packets,
one burst per round trip, even when the congestion window would let it all out
at once: about one extra RTT per doubling of message size. The window itself is
not the limit (dcsctp never shrinks it on idle), so every message pays the ramp
again. Measured over a 31 ms path: a single 100 KB message takes 5.4 RTT with
the default and 1.15 RTT with `max_burst` 256; 255 KB goes from 6.6 to 1.3 RTT.
The congestion window still bounds every send, so the larger burst never puts
more in flight than congestion control allows.

**How it works.** libwebrtc builds `DcSctpOptions` from `SctpOptions` and the
factory's `FieldTrialsView`, which our glue owns (`ReactorFieldTrials`), so the
binding can set the value per factory without new plumbing through
`SctpOptions`. The value is parsed with `std::atoi`; no new deps.

**Verify.** Built for mac arm64 release (`strings libwebrtc.a | grep
WebRTC-DcSctp-MaxBurst` finds the key) and measured with two reactor-webrtc
peers over an emulated 31 ms path: with the trial unset the curve matches the
unpatched prebuilt exactly; with 64 a message up to ~74 KB (64 packets) fits one
flight; with 256 everything up to the 256 KiB message limit does.

---

### 0006 — expose dcsctp's metrics

`0006-dcsctp-expose-metrics.patch` · touches `media/sctp/dcsctp_transport.{h,cc}` (+17 lines)

**What.** Adds `std::optional<dcsctp::Metrics> DcSctpTransport::GetMetrics() const`.
It returns the socket's own `GetMetrics()`, or `nullopt` before the socket
exists. Called from another thread, it runs itself on the network thread, where
the socket lives.

**Why.** dcsctp tracks what explains a slow data-channel message: the congestion
window, the smoothed RTT, the data in flight, retransmitted packets and bytes,
and the peer's receive window. Nothing upstream exposes them outside dcsctp:
`RTCDataChannelStats` counts messages and bytes, and `SctpTransportInformation`
carries only the state and the size limits. Without them a slow message cannot
be told apart into "the window is small", "the path is long" and "packets are
being lost", which have different fixes.

**How it works.** The glue reaches the transport through public API:
`PeerConnectionInterface::GetSctpTransport()` returns the `SctpTransport`, whose
`internal()` is the `SctpTransportInternal`, and a `dynamic_cast` (the build has
RTTI) gives the `DcSctpTransport`. The patch adds one public method and touches
nothing else, so a build that never calls it behaves exactly as before.

**Verify.** Applies cleanly on top of 0005 at the pinned commit. The binding's
loopback test reads non-zero `cwnd_bytes`, `srtt_ms` and packet counts once a
data channel has carried a message.

---

### 0007 — no worker-thread task per untracked sent packet

`0007-skip-sent-packet-task-for-untracked-packets.patch` · touches
`call/rtp_transport_controller_send.cc` (+10 lines)

**What.** `RtpTransportControllerSend::OnSentPacket` returns early, on the
network thread, for a packet with no transport sequence number
(`packet_id == -1`) that is neither `included_in_feedback` nor
`included_in_allocation`.

**Why.** Every UDP packet the transport sends is reported here, and upstream
posts a task to the worker thread for each one (a `futex_wake` / condition
broadcast per packet). For exactly those packets the task is a no-op:
`TransportFeedbackAdapter::ProcessSentPacket` only tracks packets with a
sequence number or in the allocation, and returns `nullopt` for the rest, which
ends `ProcessSentPacket` before anything else runs. SCTP data channel packets
(and STUN) are all such packets, and a 100 KB message is ~90 of them, plus a SACK
per two on the receiving side. Profiled under a 100 KB message loop (perf on
Linux, `sample` on macOS), posting these tasks was 24% of the sender's network
thread and 29% of the receiver's, more than the `sendto()` syscalls themselves.

**How it works.** The early return mirrors the adapter's own condition, so the
worker thread sees the same state as before. RTP keeps its path:
`RtpTransportControllerSend` sets `included_in_allocation` for every RTP packet
it sends, and transport-wide CC packets carry a `packet_id`.

### 0008 — cache the IP overhead of a UDP socket

`0008-cache-udp-ip-overhead.patch` · touches `rtc_base/async_udp_socket.{h,cc}`
(+21 lines)

**What.** `AsyncUDPSocket::Send`/`SendTo` fill `SentPacketInfo` through a new
`FillPacketInfo`, which caches `ip_overhead_bytes` (20 for IPv4, 40 for IPv6)
once the socket has a local address.

**Why.** Upstream's `CopySocketInformationToPacketInfo` asks the socket for its
local address on every send, which is a `getsockname()` syscall per packet, only
to read the address family. That was 4–5% of the sender's network thread.

**How it works.** The family of a bound socket never changes. Until the socket
has an address the overhead reads as 0 and is not cached, so it is looked up
again on the next send, as before.

### 0009 — batch UDP sends (Linux) and reads

`0009-batch-udp-sends-and-reads.patch` · touches
`rtc_base/physical_socket_server.{h,cc}`, `rtc_base/thread.cc`,
`rtc_base/async_udp_socket.{h,cc}` (+218 lines)

**What.** Two changes, so a data channel message, which leaves as ~1.2 KB SCTP
packets, stops costing a syscall and a wakeup per packet:

- **Sends (Linux, not Android).** A new `ScopedUdpSendBatch` makes a
  `PhysicalSocket` queue the datagrams `SendTo()` sends on that thread while a
  scope is open; they go out with one `sendmmsg()` per socket when the
  outermost scope closes, or as soon as 16 are queued, so the first packet of a
  long burst does not wait for the last. `Thread::Dispatch` opens a scope around
  every task: a data channel `Send` runs as one, so the packets of a message go
  out in batches. Elsewhere the scope does nothing.
- **Not socket events.** What an incoming SACK releases still leaves at once,
  so sends stay clocked by the SACKs, as upstream. A first version also batched
  each round of epoll events; that turned the data released by a round's SACKs
  into one back-to-back burst, which overran a receiver with no slower link in
  between (loopback): drops in its socket buffer, retransmission timeouts, and
  1 MB+ messages 2–3× slower. Behind any link of 1 Gbps or less it made no
  difference.
- **Reads (all platforms).** `AsyncUDPSocket::OnReadEvent` reads up to 16
  datagrams per read event instead of one, stopping when the socket would
  block. A burst costs one wakeup per 16 packets.

**Why.** After 0007 and 0008, one `sendto()` per packet was the largest
remaining cost of the sender's network thread (21% on Linux, more on macOS),
and on the receiver one `epoll_wait()` + `recvmsg()` per packet plus one
`sendto()` per SACK. dcsctp builds and sends each packet synchronously, so
nothing above the socket can batch them.

**How it works.**

- A queued datagram counts as sent, as UDP allows: if the flush fails it is
  lost (SCTP retransmits it), and a would-block error re-arms the socket's write
  event as a failed `sendto()` would. A datagram that fails on its own (an ICMP
  error for its destination) does not stop the others.
- Order is kept: `Send()`, `SetOption()` (ECN, DSCP) and `Close()` flush the
  socket's queue first, and a destroyed socket leaves its thread's flush list.
- `RTC_EXPORT`ed `ScopedUdpSendBatch` lives in `physical_socket_server.h`;
  `thread.cc` is in the same `rtc_base:threading` target, so there are no new
  deps.
- The read loop keeps a weak liveness flag, since a packet handler may destroy
  the socket.

**Verify.** The send batch is compiled only on Linux. On macOS 0007–0009 cut the
SDK's CPU per 100 KB command from ~1.85 to ~1.1 ms and the receiver's time per
packet from ~35 to ~22 µs. On Linux they halve the time per packet on both
sides. reactor-webrtc's Rust and Python suites pass on both, and a data channel
stress run (thousands of messages of 0 B–16 MB on several channels, both
directions, with integrity and order checks) finds no loss or corruption.

---

### 0010 — batch UDP sends on macOS with sendmsg_x()

`0010-macos-sendmsg-x-udp-send-batch.patch` · touches
`rtc_base/physical_socket_server.{h,cc}` (+96 lines)

**What.** Turns on 0009's send batch on macOS and flushes it with `sendmsg_x()`,
XNU's counterpart of `sendmmsg()`. Unlike Linux, macOS also batches what each
socket read event sends.

- **The call.** `sendmsg_x()` takes an array of `msghdr_x` (a `msghdr` plus
  `msg_datalen`). Each message carries its own destination, so a batch mixes ICE
  candidates freely. The SDK has neither the struct nor the prototype; they come
  from XNU's private `bsd/sys/socket_private.h`. The symbol is weak-imported, so
  a macOS without it still loads, and a missing symbol or `ENOSYS` falls back to
  one `sendto()` per datagram.
- **Read events batch too.** In a data channel transfer most packets leave when
  an incoming SACK frees the congestion window, which runs in a read event, not
  a task. With 0009's tasks-only batch, ~3% of datagrams went through
  `sendmsg_x()`, in flushes of about 4, and end-to-end latency did not move. With
  read events batched too, ~8.6 datagrams go per call.
- **A would-block error drops one datagram, not the rest.** macOS reports
  `ENOBUFS` (mapped to would-block) per destination, for example a VPN
  interface's queue during ICE. Since a read event's batch mixes checks to many
  candidates, the flush skips just the datagram that would block and keeps
  going, as separate `sendto()`s would.
- **Not on iOS.** It is private API, so App Store review may flag the symbol.
  `WEBRTC_IOS` builds never reference it, and any build that must not can
  define `WEBRTC_DISABLE_APPLE_SENDMSG_X`.

**Why not on Linux, and why not `recvmsg_x()`.** 0009 tried batching read events
on Linux and dropped it: on loopback, the burst a round of SACKs released
overran the receiver's socket buffer. On macOS the same change showed no extra
drops from 100 KB to 4 MB messages, plain and chunked (max_burst 256), and
macOS's default UDP receive buffer is much larger (786 KB against Linux's
~208 KB). A read-ahead with `recvmsg_x()` (16 datagrams per call) was prototyped
and dropped: inside libwebrtc each call cost ~3.6 µs per datagram against 1.5–1.9
µs for `recvmsg()`, it raised latency at every batch size from 2 to 16, and it
overflowed the receive buffer under streaming load.

**Verify.** On an M5 Pro over loopback, `examples/dc_bench` (two peers, each
with its own network thread; three alternating runs each), 0009 → 0010:

| Message | One-way latency, mean | p99 | Throughput |
|---|---|---|---|
| 100 KB, plain | 674 → 589 µs | 916 → 687 µs | 151 → 188 MB/s |
| 100 KB, chunked | 714 → 593 µs | 1040 → 681 µs | 153 → 179 MB/s |
| 1 MB, chunked | 7.04 → 5.97 ms | — | 152 → 178 MB/s |
| 4 MB, chunked | 26.9 → 23.1 ms | — | 155 → 184 MB/s |

UDP drops for full socket buffers did not change. The Rust data channel suites
fail as often on 0009 as on 0010 on that machine (ICE connect timeouts under
load), and `sctp_snap` passes 10 of 10 on both.

---

### 0011 — dcsctp congestion control and timers as field trials

`0011-dcsctp-latency-trials.patch` · touches `media/sctp/dcsctp_transport.cc` (+34 lines)

**What.** `DcSctpTransport::CreateDcSctpOptions` reads six more field trials
after 0005's `WebRTC-DcSctp-MaxBurst`, each overriding a `DcSctpOptions` default
when it holds a positive number:

| Trial | Option | Upstream |
|---|---|---|
| `WebRTC-DcSctp-InitialCwndMtus` | `cwnd_mtus_initial` | 10 |
| `WebRTC-DcSctp-MinCwndMtus` | `cwnd_mtus_min` | 4 |
| `WebRTC-DcSctp-RtoInitialMs` | `rto_initial` | 500 ms |
| `WebRTC-DcSctp-RtoMinMs` | `rto_min` | 400 ms |
| `WebRTC-DcSctp-DelayedAckMaxTimeoutMs` | `delayed_ack_max_timeout` | 200 ms |
| `WebRTC-DcSctp-ImmediateSackUnderCwndMtus` | `immediate_sack_under_cwnd_mtus` | 10 |

The glue answers them from `ReactorFactoryOptions` (`SctpTuning` in the binding);
a factory that sets none behaves exactly as before.

**Why.** Upstream tunes dcsctp for bulk transfers that share a path fairly. A
request/response channel on a long path pays for that in round trips, and on a
200 ms path a round trip is the whole latency budget:

- **After a loss the window halves, to no less than 4 packets, then grows one
  packet per round trip.** At 200 ms and 0.1% loss it hovers near 2 Mbit/s: a
  100 KB command takes two or three round trips and 1 MB about five seconds.
- **The receiver holds a SACK for up to 200 ms.** On a 200 ms path the SACK for
  the last packet of a message arrives at about RTT + 200 ms, the 400 ms
  retransmission timeout. It fires spuriously and drops the window to one
  packet, so after an idle pause the next large command starts from one packet.

**Verify.** Two Linux containers (a runtime and an SDK client, both on this
series), `tc netem` delay 100 ms each way on every egress, one session sending
commands back to back, 2 rounds × 30 s per scenario. Median (P90) round trip:

| 0.1% loss | upstream | `MinCwndMtus` 100 | immediate SACK¹ | all of `low_latency()`² |
|---|---|---|---|---|
| 100 KB | 605 (1,007) ms | 203 (208) ms | 407 (805) ms | 203 (403) ms |
| 200 KB | 1,007 (1,610) ms | 406 (409) ms | 1,212 (1,619) ms | 405 (409) ms |
| 1 MB | 5,546 (10,090) ms | 1,822 (2,227) ms | 4,431 (5,061) ms | 1,821 (1,833) ms |
| 1 MB, 1 s pause before each | 5,356 (7,451) ms | 1,819 (2,019) ms | 5,951 (7,860) ms | 1,825 (2,032) ms |

| no loss | upstream | `MinCwndMtus` 100 | immediate SACK¹ | all of `low_latency()`² |
|---|---|---|---|---|
| 1 MB, 1 s pause before each | 1,414 (3,230) ms | 816 (1,823) ms | 214 (217) ms | 214 (416) ms |

¹ `DelayedAckMaxTimeoutMs` 20 and `ImmediateSackUnderCwndMtus` 1000.
² Both, plus `InitialCwndMtus` 200.

Pings, and back-to-back commands on the clean path, are one round trip
(~203 ms) in every column. A 200-packet initial window alone and
`RtoMinMs` 250 alone changed nothing measurable. No runtime counted a UDP
receive-buffer drop. Applies cleanly on top of 0010 at the pinned commit.

---

### 0012 — never delete the sender transform queue on itself

`0012-transformer-queue-not-deleted-on-itself.patch` · touches
`modules/rtp_rtcp/source/rtp_sender_video_frame_transformer_delegate.{h,cc}`,
`modules/rtp_rtcp/source/rtp_sender_video.cc`, `modules/rtp_rtcp/BUILD.gn`
(+52 lines)

**What.** `RTPSenderVideoFrameTransformerDelegate` gets a destructor: when it
runs on the delegate's own `transformation_queue_`, it releases the queue and
deletes it from a detached thread (`PlatformThread::SpawnDetached`) instead.
For tests, the `Reactor-SenderTransformHoldMs` field trial makes each
transformed-frame task keep its reference to the delegate that many ms longer,
through a delayed no-op task on the same queue. Unset, nothing changes.

**Why.** A video sender with a frame transformer (ours: the frame-metadata
trailer) hands every transformed frame back through a task posted to
`transformation_queue_`, a `TaskQueueStdlib` the delegate owns. That task holds
a reference to the delegate. Close the sender while one is pending or still
unwinding, and the task drops the last reference, so the delegate is destroyed
on that queue's thread. Deleting a `TaskQueueStdlib` joins its thread, which is
the current one: `pthread_join` returns `EDEADLK` and the process aborts with

```
# Fatal error in: ../../src/src/rtc_base/platform_thread.cc, line 181
# Check failed: 0 == pthread_join(*handle_, nullptr) (0 vs. 35)
```

`TaskQueueStdlib::Delete()` only guards this with a `RTC_DCHECK`, so release
builds abort instead. Affects Linux and Android (`TaskQueueStdlib`) and Windows,
whose `Delete()` also joins. On Apple platforms the queue is GCD-backed and
`Delete()` does not join. Upstream `main` has the same code.

**How it works.** The detached thread calls `Delete()`, which asks the queue to
quit and joins its thread. That join returns once the current task, the one
running this destructor, has returned.

**Verify.** Without help, the abort needs a task preempted at the wrong moment,
which hundreds of closes do not reliably hit. The field trial removes the luck:
`crates/reactor-webrtc/tests/sender_transform_teardown.rs` builds its factory
with a 200 ms hold (`with_sender_transform_hold_for_testing`), closes
connections mid-stream with metadata negotiated, and waits past the hold, so
the last reference always drops on the queue. With the field trial but without
the destructor, the test aborts with the message above in 5 runs of 5; with
both, 5 runs of 5 pass. The stack of the abort goes
`TaskQueueStdlib` task → `RefCountedObject<RTPSenderVideoFrameTransformerDelegate>::Release`
→ `TaskQueueStdlib::Delete` → `pthread_join`.

---

### 0013 — no WebRTC.framework bundle on tvOS

`0013-tvos-skip-objc-framework-bundle.patch` · touches `BUILD.gn` (+4/-1 lines)

**What.** The `//:webrtc` umbrella depends on `sdk:framework_objc` only when
`target_platform != "tvos"`. iOS, and every other platform, is unchanged.

**Why.** `build.sh tvos` is gn's iOS toolchain with `target_platform="tvos"`, so
`is_ios` is true and the umbrella pulls in the `WebRTC.framework` bundle. Two of
the targets that bundle links fail to compile against the AppleTVOS SDK:

- `videocapture_objc`: `RTCCameraVideoCapturer.m` follows the device orientation
  (`UIDeviceOrientation`, `-[UIDevice orientation]`,
  `beginGeneratingDeviceOrientationNotifications`), all unavailable on tvOS.
- `metal_objc`: `RTCMTLRenderer.h` declares its view as `UIView` under
  `TARGET_OS_IOS` and `NSView` otherwise, and `TARGET_OS_IOS` is 0 on tvOS.

The bundle is an `apple_framework_bundle_with_umbrella_header`, so it adds no
object files to the `complete_static_lib` (see 0004), and neither target is
reached any other way: `gn path //:webrtc //sdk:videocapture_objc` (and
`//sdk:metal_objc`) only go through `sdk:framework_objc`. Dropping the dep
therefore costs nothing in `libwebrtc.a`, and it also saves linking a tvOS
`WebRTC` dylib nobody ships. Porting the camera capturer and the Metal view to
tvOS would be real work (tvOS has cameras only through Continuity Camera), and
an app that wants a renderer brings its own.

**How it works.** `target_platform` is declared by
`build/config/apple/mobile_config.gni`, which `webrtc.gni` imports for iOS; gn's
`&&` short-circuits, so the condition never reads it on other platforms.

**Verify.** `build.sh tvos arm64 release` archives `libwebrtc.a`; every member
is `platform 3` (TVOS). The archive carries the VideoToolbox H.264 codecs
(`RTCVideoEncoderH264.o`, `RTCVideoDecoderFactoryH264.o`, …), the ObjC↔native
factories, `RTCNetworkMonitor.o` and the audio device (`audio_device_ios.o`,
`voice_processing_audio_unit.o`, `RTCAudioSession.o`). Its object list is the
iOS device build's (same commit, patches and SDK version) minus
`RTCCameraPreviewView.o`, which upstream already leaves out of tvOS, and since
0015 `AVCaptureSession+DevicePosition.o`. With iOS, the patch changes nothing:
the dep is still there.

---

### 0014 — build `rtp_config.cc` with the Visual Studio 18.12 standard library

`0014-rtp-config-emplace-rtx-value.patch` · touches `call/rtp_config.cc`
(+5 lines)

**What.** `RtpConfig::GetStreamConfig` fills `RtpStreamConfig::rtx` with
`emplace(RtpStreamConfig::Rtx())` instead of `emplace()`. The value is the
same: a default `Rtx`.

**Why.** The Windows build stopped compiling when the `windows-2025-vs2026`
runner image went from Visual Studio 18.11 to 18.12 (image 20261103 built,
image 20261116 does not), with no change on our side:

```
call/rtp_config.cc(254,49): error: no matching member function for call to 'emplace'
optional(408,23): note: candidate template ignored: requirement
  'is_constructible_v<webrtc::RtpStreamConfig::Rtx>' was not satisfied [with _Types = <>]
```

`Rtx` is nested in `RtpStreamConfig`, has default member initializers, and is
used as `std::optional<Rtx>` inside `RtpStreamConfig` itself. Asked while the
enclosing struct is still incomplete, "is `Rtx` default-constructible?" is
answered no, because the initializers are not parsed until the enclosing struct
ends, and that answer sticks for the rest of the file. The MSVC 14.52 standard
library constrains `emplace()` on the answer, and the error shows it false.
That it asks while the struct is incomplete is inferred, not read from its
headers: clang gives the same `false` in a small model that asks there. The
libc++ and libstdc++ targets build the original line. Upstream `main` has the
same code.

**How it works.** `emplace(Rtx())` builds the default `Rtx` in the function
body, where the struct is complete, and asks the library only for
move-construction, which does not depend on the initializers.

**Verify.** The `win-x64` job of `webrtc-build.yml` compiles
`obj/call/rtp_interfaces/rtp_config.obj`. Drop this patch once upstream changes
the line or the pinned milestone moves past it.

---

### 0015 — no capture-session helper on tvOS

`0015-tvos-skip-capture-session-helper.patch` · touches `sdk/BUILD.gn`
(+10 lines)

**What.** On tvOS, `sdk:helpers_objc` no longer compiles
`AVCaptureSession+DevicePosition.mm`. iOS, macOS and every other platform are
unchanged.

**Why.** The file is a category on `AVCaptureSession` with one method,
`+devicePositionForSampleBuffer:`. Its only caller is
`RTCCameraVideoCapturer.m`, which a tvOS build does not compile (see 0013).
Upstream already leaves `RTCCameraPreviewView` out of tvOS in the same target
and kept this file.

Unused code in a static library is normally dropped at link. This one is not,
because an app has to link libwebrtc with `-ObjC`: without it the linker drops
libwebrtc's `UIDevice` category and the app crashes on launch. `-ObjC` loads
every archive member that defines a class or a category, this one included, so
the app's binary referenced `AVCaptureSession`. App Store processing refuses a
build whose binary references a camera API and whose Info.plist has no
`NSCameraUsageDescription` (ITMS-90683). A tvOS app that only receives video
was refused for it on 23 November 2026.

**How it works.** The removal is the `else` of upstream's own
`target_platform != "tvos"` test, inside `if (is_ios)`, so `target_platform` is
read only where `mobile_config.gni` declares it. `sources -=` fails `gn gen`
when the file is not in the list, so the patch cannot go stale without the
build saying so.

**Verify.** `build.sh tvos arm64 release`: `libwebrtc.a` has no
`AVCaptureSession+DevicePosition.o`, and the rest of its member list is what it
was before the patch. No member references an `AVCapture*` symbol:
`package.sh` checks that on every tvOS archive (`nm -A -u`) and refuses to
package one that does, because the link test in CI does not look for it.
A tvOS dylib linked against it with `-ObjC` imports no `AVCapture` class; before
the patch it imported `_OBJC_CLASS_$_AVCaptureSession`.

Not verified: that the App Store accepts a tvOS build without the usage
description, which takes a submission. Not covered: the audio device still
reads `AVAudioSession.recordPermission` (`RTCAudioSession.o`), so whether a
tvOS app is asked for `NSMicrophoneUsageDescription` is unknown.

---

## Planned (not yet authored — need their target builds to validate)

- **Symbol isolation** — keep WebRTC's C++ symbols from clashing when a consumer
  also links another libwebrtc in the same address space. The cdylib
  (`reactor-sdk-core`) already exports only `reactor_webrtc_*`; for static-lib
  consumers the plan is hidden visibility + a localize pass over `libwebrtc.a`.
  To author + validate on the Linux/Windows builds.

---

## Not patches (done in the glue or gn args)

These are deliberately **not** upstream patches — recording them here so nobody
goes looking for a patch that doesn't exist:

- **Synthetic / headless ADM** — a custom `AudioDeviceModule` that pushes/pulls
  bit-exact PCM (server forwarding, tests). Implemented in
  `crates/reactor-webrtc-sys/glue/`, selectable at runtime via `AdmMode`.
- **Audio processing chain** — AEC3 + noise suppression + AGC + high-pass filter,
  enabled via a `BuiltinAudioProcessingBuilder` APM for the **platform-ADM**
  factory (real mic). The synthetic ADM stays passthrough (no APM). In the glue.
- **Bandwidth estimation** (GoogCC / send-side BWE) — already compiled into the
  umbrella and active by default; no change needed.
- **Desktop capture disabled** — `rtc_use_x11=false` + `rtc_use_pipewire=false`
  gn args (a calling SDK needs no screen capture, and this drops the libX11
  dependency), not a patch.
- **Engine clock on Apple** — `rtc_exclude_system_time=true` leaves
  `webrtc::SystemTimeNanos()` undefined in the mac, ios and tvos archives, and
  the glue defines it, counting from the process's first reading instead of the
  device's boot. The glue and the archive must agree: an archive built without
  the arg fails to link with a duplicate symbol, and older glue against a newer
  archive fails with an undefined one.
- **Bundled libc++ packaging** (linux/android, ABI namespace `__Cr`) — handled by
  `package.sh` + `build.rs`, see the parent `README.md` → "Bundled libc++".

### linux-musl/0001 — separate Linux musl toolchain

`linux-musl/0001-toolchain.patch`, applied only for `linux-musl`, adds a musl toolchain and an explicit glibc
host toolchain. It chooses the musl target triple and Alpine sysroot only for
target objects, and disables CREL there so the archive is consumable by Alpine's
linker. The bundled libc++ configuration reads the libc headers, so both the
library and downstream C++ glue agree on `_LIBCPP_HAS_MUSL_LIBC`.
Other targets do not apply this patch. Rebuilding another target resets the
modified subrepos and removes the two generated GN files first.

The patch is based on the exact build/buildtools revisions in the pinned
WebRTC `DEPS`; it introduces no dependency on Alpine's Chromium patch series.

### linux-musl/0002 — libc prctl header

`linux-musl/0002-prctl-headers.patch` removes the redundant kernel
`linux/prctl.h` include in the thread naming implementation. Musl's
`sys/prctl.h` already provides the constants and function declaration; including
both headers redefines `prctl_mm_map`.

### Android JAR relocation and JNI registration (p9)

Patch 0002 also sets `dist_jar("libwebrtc").renaming_rules` from the same
`android_jni_package_prefix` argument used by JNI generation. Chromium's pinned
R8 relocator rewrites `org.webrtc` and `org.jni_zero` classes and runtime bytecode
references. Setting the JNI argument alone never renamed the original Java classes;
p6 shipped a JAR that could not satisfy its native class lookups.

The Android build explicitly builds `sdk/android:libwebrtc`. `package.sh` requires
that exact output and validates it against `args.gn` before staging any archive.

Every generated `*Jni` wrapper calls into `GEN_JNI`, which jni_zero emits into
`libjingle_peerconnection_so__jni_registration.srcjar`. No Java target in
`sdk/android/BUILD.gn` consumes that srcjar, so p8's JAR shipped wrappers whose
`GEN_JNI` did not exist. `configure-android-jni-build.py` adds an
`rtc_android_library("reactor_jni_registration_java")` that compiles the srcjar
and is depended on by the dist target, producing the relocated
`inc/reactor/org/jni_zero/GEN_JNI.class`.

That library consumes the srcjar **by path** (`srcjars`), not through
`srcjar_deps`: `android_library()` in `build/config/android/rules.gni` appends
`jar_excluded_patterns = [ "*/*GEN_JNI.class" ]` to any target whose
`srcjar_deps` mention `jni`, and javac itself applies that exclusion — via
`srcjar_deps` the class never reaches even the unprocessed jar, and the dist
JAR merges a hole. The generating action stays in `deps` so ninja still orders
the two.

The validator checks both bootstrap classes, rejects remaining upstream-package
classes and runtime linkage references, and fails on a missing JAR. Debug-only
local-variable type tables and literal log tags are not linkage references.
Run `mise run test:android-jar` for the packaging regression suite, which covers
the validator and the `sdk/android/BUILD.gn` rewrite.

### Android runtime closure (p9)

`libwebrtc` includes transitive Java dependencies, including generated `*Jni`
wrappers. The upstream direct-only dist JAR omitted those wrappers: relocation
passed, but an R8 consumer failed on `JniCommonJni`, `VideoDecoderWrapperJni`,
and other missing types. Package validation now checks that runtime references
within the relocated WebRTC/JNI Zero namespace resolve to classes in the JAR.
The Android native build must produce and validate this JAR before publishing p9.
