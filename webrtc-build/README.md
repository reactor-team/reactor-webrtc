# webrtc-build — our owned libwebrtc build pipeline

Produces the per-target `libwebrtc` static library (+ public headers, and later
the Android Java companion) that `reactor-webrtc-sys` links, from Google's
upstream WebRTC pinned in `../WEBRTC_VERSION`. Output is published as versioned,
checksummed prebuilt archives (+ SBOM) as GitHub Releases; nothing here is
committed (see `../.gitignore`).

## Pipeline

1. **Fetch** — `build.sh` clones `depot_tools`, `fetch webrtc`, and
   `gclient sync` to the pinned `WEBRTC_BRANCH`/`WEBRTC_COMMIT`. It prints the
   resolved commit so it can be locked in `WEBRTC_VERSION`.
2. **Patch** — applies `patches/*.patch` (`git apply --3way`) deterministically
   after the sync, so they survive minor upstream drift. The full series +
   rationale for each patch is in [`patches/README.md`](patches/README.md).
   On Windows the patch targets are normalized to LF first (the checkout is
   CRLF).
3. **Configure + compile** — `gn gen` with our args (below) + `ninja -C … webrtc`
   → a single static `obj/libwebrtc.a` (`obj/webrtc.lib` on Windows).
4. **Package** — `package.sh` (POSIX) / `build.ps1` (Windows) stages the lib +
   mirrors the public headers, makes a `.tar.zst` + `.sha256`, writes a
   per-target `*.manifest.json`, and generates a CycloneDX `*.sbom.json` (via the
   cross-platform `sbom.py`) of the third_party components actually compiled into
   the lib (∧ `Shipped: yes`) with their versions + licenses. On linux/android it
   also stages the bundled libc++ (see "Bundled libc++" below).
5. **Publish** — `publish.sh` cuts a **GitHub Release** (tag
   `webrtc-<milestone>-<commit>-p<patch>`) and uploads every per-target asset.
   Consumers pin an asset by its sha256, so the script fails if an asset the
   release already had differs after the upload.
   `reactor-webrtc-sys` (build.rs mode 2) consumes them via their stable
   release-download URLs:
   `…/releases/download/<tag>/reactor-webrtc-<os>-<arch>-<profile>.tar.zst`
   (+ the matching `.sha256`). The current tag is derived from
   [`WEBRTC_VERSION`](../WEBRTC_VERSION) — see the
   [Releases page](https://github.com/reactor-team/reactor-webrtc/releases)
   for the exact artifact.

## Audio/network processing in the pipeline

- **Bandwidth estimation** (GoogCC / send-side BWE) is compiled into the
  umbrella and active for media by default.
- **AEC3 + noise suppression + AGC + high-pass filter** are enabled (via a
  `BuiltinAudioProcessingBuilder` APM) for the **platform-ADM** factory
  (`with_platform_adm`, real mic). The **synthetic** ADM stays passthrough
  (bit-exact PCM push, e.g. server forwarding) — no APM.

## gn args (implemented in `build.sh::gn_args`, mirrored in `build.ps1`)

Base (all targets): `is_debug=<profile>`, `is_component_build=false` (one static
lib), `rtc_include_tests/examples/tools=false`, `rtc_enable_protobuf=true`,
`use_rtti=true`, `rtc_libvpx_build_vp9=true`, `rtc_use_h265=true`,
`treat_warnings_as_errors=false`, `target_os`/`target_cpu`.

`rtc_use_h265=true` builds H.265's RTP packetizer and depacketizer (RFC 7798)
and its SDP negotiation (profile, tier, level, `tx-mode`). It brings no H.265
encoder or decoder. Outside Chromium it defaults to `proprietary_codecs`, which
is `false`: without it, a sender packetizes H.265 frames generically, which no
other endpoint reads, and a receiver has no depacketizer for them.

`rtc_exclude_system_time=true` (macOS, iOS, tvOS) leaves
`webrtc::SystemTimeNanos()` to the embedder. The glue defines it, counting from
the process's first reading: upstream's is the device's uptime, and libwebrtc
puts values derived from it on the wire.

The **C++ standard library** choice (`use_custom_libcxx`) is per-OS, because the
"platform" stdlib and how a modern one is reached differ by target — and it must
match the stdlib the consumer's glue is compiled/linked with:

| OS | `use_custom_libcxx` | stdlib the glue links | key extra args |
|----|--------------------|-----------------------|----------------|
| macOS | `false` | platform libc++ (Xcode) | `rtc_use_h264=false` (VideoToolbox HW is the intended path; not yet wired into the glue — see `crates/reactor-webrtc/README.md` → "Target support"), `rtc_exclude_system_time=true` |
| iOS | `false` | platform libc++ | `ios_enable_code_signing=false`, `target_environment=device\|simulator`, `rtc_use_h264=false`, `rtc_exclude_system_time=true` |
| tvOS | `false` | platform libc++ | the iOS args + `target_platform="tvos"`, `use_blink=true`, `ios_deployment_target="17.0"`, `libyuv_disable_jpeg=true` (see "tvOS" below) |
| Linux | **`true`** | **bundled libc++ (`__Cr`)** | bundled clang, `use_sysroot=true`, `rtc_use_x11=false`, `rtc_use_pipewire=false` |
| Android | **`true`** | **bundled libc++ (`__Cr`)** | NDK, `android_static_analysis=off`, `rtc_use_h264=false` |
| Windows | `false` | MSVC STL | (`build.ps1`, native depot_tools) |

Why the Linux/Android exceptions:

- **Linux** must use WebRTC's *bundled* clang (a Chromium fork with flags stock
  clang lacks — `--crel`, `-fno-lifetime-dse`, …) and its *bundled* libc++ (the
  pinned debian sysroot's libstdc++ is too old for WebRTC's C++20). The bundled
  clang is published for x86_64 hosts only, so **linux/arm64 is cross-compiled
  from x86_64** against the arm64 sysroot. **Desktop capture is disabled**
  (`rtc_use_x11=false` + `rtc_use_pipewire=false`) so there's no libX11/PipeWire
  link dependency.
- **Android** uses the bundled libc++ because it ships the libunwind that
  Chromium's `--unwindlib=none` link otherwise omits (undefined `_Unwind_*`);
  `android_static_analysis=off` avoids the Java validate-deps step that needs
  `autoninja`.

`symbol_level=1` everywhere. See `build.sh` for the exact list — that is where
target tuning lives.

## Bundled libc++ (linux/android)

Those targets link WebRTC's bundled libc++, whose ABI namespace is **`__Cr`**
(not the platform libc++'s `__1`), and it is a *separate* static lib (not folded
into `libwebrtc.a`). So a consumer's C++ glue must be compiled against those
exact headers and linked against those archives. `package.sh` therefore ships,
under `include/` + `lib/`:

- the bundled `libc++`/`libc++abi` headers (extensionless — `<vector>`,
  `__config`, …) + the generated `__config_site` (pins `__Cr`);
- `libc++.a` / `libc++abi.a`, **repacked fat** (ninja emits them as thin
  archives that reference `.o` paths, unusable off-host).

`reactor-webrtc-sys`'s `build.rs` compiles the glue with
`clang -nostdinc++ -isystem <bundled libc++>` (+ `-D_LIBCPP_HARDENING_MODE=…`,
`-DNDEBUG` to match the release lib) and links the fat `libc++.a`/`libc++abi.a`.
**Consumer requirement on linux**: a recent **clang (≥ 21)** — the bundled libc++
headers (from Chromium's llvm-23 clang) use builtins (`__builtin_popcountg`, …)
absent from older clang.

## Run locally (macOS arm64)

```bash
# Prereqs: Xcode + command-line tools, ~40 GB free disk, good bandwidth.
./webrtc-build/build.sh mac arm64 release      # fetch + patch + gn + ninja
brew install zstd
./webrtc-build/package.sh mac arm64 release     # → dist/reactor-webrtc-mac-arm64-release.tar.zst (+ .sha256)
```

The first `fetch` downloads tens of GB and the compile takes a while.

With Xcode 27, the host tools (`protoc`, the protobuf plugins) fail to link:
this milestone's lld can't read the MacOSX27.0 SDK's stubs, so every system
symbol comes up undefined. Build against the Command Line Tools' SDK instead:

```bash
MAC_SDK_PATH=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  ./webrtc-build/build.sh mac arm64 release
```

Any SDK below 27 works: `ls /Library/Developer/CommandLineTools/SDKs/` lists
the ones installed, and a Command Line Tools update can replace 26.5 with
another. The variable applies to mac builds, and to the host tools of tvos
builds.

### tvOS (device and simulator)

```bash
DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer \
MAC_SDK_PATH=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  ./webrtc-build/build.sh tvos arm64 release    # → out/tvos-arm64-device-release
./webrtc-build/package.sh tvos arm64 release
```

`IOS_ENV=simulator` on both commands builds and packages the simulator slice
instead (`out/tvos-arm64-simulator-release`). It is arm64 only, for the
simulator on an Apple Silicon Mac: there is no archive for an Intel one.

- gn has no tvOS `target_os`: it is `target_os="ios"` with
  `target_platform="tvos"`, which selects the AppleTVOS SDK and the
  `arm64-apple-tvos` triple, or with `target_environment="simulator"` the
  AppleTVSimulator SDK and `arm64-apple-tvos-simulator`. The library is
  compiled against Xcode's SDK (27.x is fine: a static library is never linked
  here).
- The minimum is tvOS **17.0**. WebRTC's `.gn` gives iOS-family builds 14.0,
  but on tvOS the audio device uses two tvOS 17.0 APIs unguarded and Xcode 27's
  libc++ no longer supports tvOS below 15; at 17.0 the build has no
  availability warnings.
- Upstream asserts `use_blink=true` for tvOS. WebRTC never reads it; `build.sh`
  sets `libyuv_disable_jpeg=true` so libyuv matches the iOS build.
- `MAC_SDK_PATH` is needed with Xcode 27 for the same reason as on mac: the
  host tools (`protoc`, …) are macOS binaries.
- Patch 0013 drops the `WebRTC.framework` bundle from the umbrella on iOS and
  tvOS; see
  [`patches/README.md`](patches/README.md). The archive is built from the same
  targets as the iOS one, including the VideoToolbox H.264 codecs and the
  `AVAudioSession`/VoiceProcessingIO audio device; the only differences in
  their sources are `RTCCameraPreviewView`, which upstream already leaves out of
  tvOS builds, and the capture-session helper, which patch 0015 leaves out.
- `package.sh` refuses a tvOS archive in which any member references an
  `AVCapture*` symbol. An app that links it would need a camera usage
  description for the App Store (patch 0015), and the link test in CI does not
  look for the reference, so nothing else checks it.
- `package.sh` also refuses a tvOS archive unless every member is built for
  the slice it is packaged as. Both are arm64, so only each member's
  `LC_BUILD_VERSION` platform (tvOS, or tvOS Simulator) says which one an
  archive is. A member with no `LC_BUILD_VERSION` is refused, and so is one
  that is not a Mach-O object.

### Verify the build actually links (real-link proof)

`reactor-webrtc-sys` compiles a small C++ glue (`crates/reactor-webrtc-sys/glue/`)
against the built lib and exposes a self-test. Point the sys crate at the
staged output and run its test:

```bash
REACTOR_WEBRTC_LIB_DIR=webrtc-build/out/mac-arm64-release/dist \
  cargo test -p reactor-webrtc-sys -- --nocapture
# libwebrtc linked OK — 8 codecs: opus,G722,PCMU,PCMA,VP8,AV1,VP9,VP9
```

This links the Rust test binary against `libwebrtc.a` + the platform
frameworks and runs real WebRTC code (the builtin audio **and video** encoder
factories — VP8/VP9/AV1; H.264 is off via `rtc_use_h264=false`). Notes:

- The glue is compiled as **C++20** (this milestone's public headers use
  `std::span`).
- `libwebrtc.a` is linked **whole-archive** because it is one monolithic
  `complete_static_lib` with back-references between members; `-dead_strip`
  trims what the FFI doesn't use.
- Without `REACTOR_WEBRTC_LIB_DIR`/`_PREBUILT_URL` the test is `cfg`-gated out,
  so a plain `cargo test`/`check` stays green.

## Target matrix

Green today: `macos arm64/x64` · `ios device+sim` · `tvos device+sim` ·
`linux x64/arm64` · `android arm64/x64` · `windows x64`. (`visionos` has no
upstream gn `target_os`.) The post-build tests cover the five host prebuilts.
For tvOS the `tvos-link` job links `reactor-webrtc-sys` and its tests for
`aarch64-apple-tvos` and `aarch64-apple-tvos-sim` against the archives of the
run, and a release waits for it. It runs nothing: no job has a tvOS simulator
or an Apple TV.

**CI split**: the fast public checks (fmt / check / clippy, dev-mode) run on
GitHub Actions (`.github/workflows/ci.yml`). The heavy per-target libwebrtc
builds also run on **GitHub Actions** (`.github/workflows/webrtc-build.yml`): a
`targets`-driven matrix over `macos-15` (mac + iOS and tvOS device/sim; Xcode 16),
`ubuntu-latest` (linux x64 + android + linux/arm64 cross) and `windows-latest`.
The ~30GB+ checkout fits after the workflow's disk-cleanup step. Windows uses a
dedicated PowerShell path (`build.ps1`) — depot_tools' CIPD bootstrap breaks
under Git Bash. `workflow_dispatch` with `publish=true` cuts a Release.

Per-target toolchain notes (why each differs) live at the top of `build.sh`
(POSIX) and `build.ps1` (Windows).

## Status

- ✅ Full pipeline: `build.sh`/`build.ps1` (fetch→patch→gn→ninja→assemble),
  `package.sh`, `sbom.py`, `publish.sh`.
- ✅ CI on GitHub Actions: fast checks (`ci.yml`) + heavy per-target builds
  (`webrtc-build.yml`). **All matrix targets build + package + upload green**
  for the milestone/commit pinned in `WEBRTC_VERSION`, and are **published**
  as a [GitHub Release](https://github.com/reactor-team/reactor-webrtc/releases)
  tagged from that same file.
- ✅ `build.rs` mode 2 (prebuilt download + sha256 verify + extract) implemented
  and consumed from the published release.
- ✅ Real-link proof: `reactor-webrtc-sys` glue links + runs against the lib on
  **macOS arm64 and linux x64** (native lib-link test in the build workflow;
  `lib-link-test.yml` iterates it against a prebuilt without a rebuild).
- ✅ Linux/Android bundled-libc++ glue interop (see "Bundled libc++" above);
  SBOM on all targets incl. Windows (`sbom.py`).
- ⏳ Follow-ups:
  - **Android/Windows lib-link test** — android uses the bundled libc++ (via the
    NDK clang) and windows the MSVC STL; neither is run in CI yet. linux/arm64 is
    cross-built so it isn't lib-link tested either (its interop mirrors x64).
  - **Patch series** — symbol isolation + Android Java-namespace repackaging (see
    [`patches/README.md`](patches/README.md)).

> Upstream WebRTC build docs inform this recipe.

## Linux musl (Alpine)

The `linux-musl` target uses the pinned Chromium compiler on an x86_64 Linux
host and an Alpine 3.22 sysroot for the target. It supports x64 and arm64.
Host generators use a separate glibc toolchain even when compiling x64; only
the libraries being shipped use musl. No glibc compatibility package is needed
on the consuming Alpine system.

```bash
./webrtc-build/prepare-musl-sysroot.sh arm64 "$PWD/musl-sysroot"
NINJA_JOBS=2 REACTOR_MUSL_SYSROOT="$PWD/musl-sysroot" ./webrtc-build/build.sh linux-musl arm64 release
./webrtc-build/package.sh linux-musl arm64 release
```

`NINJA_JOBS` limits compiler parallelism on memory-constrained hosts.
The sysroot helper requires Docker and installs target packages without running
package scripts, so preparing an arm64 sysroot on x64 needs no emulator.
The workflow runs unit tests and real audio/video/data-channel loopbacks on
musl, using QEMU for arm64 after building the binaries. Those tests
and the SDK wheel builder install Clang 22.1.8.1 through PyPA's checksum-verified
`manylinux-install-clang` helper; Alpine 3.22's distro Clang is too old for the
bundled libc++ headers.

Archives are named `reactor-webrtc-linux-musl-<x64|arm64>-<profile>.tar.zst`.
They contain `lib/linux_libc` set to `musl`; new glibc archives use `gnu`.
`reactor-webrtc-sys` requires a matching marker for musl targets, including
locally supplied archives. Historical archives without the marker are treated
as glibc. For a shared library loaded by Python, use
`RUSTFLAGS="-C target-feature=-crt-static -C linker=clang -C link-arg=-fuse-ld=lld"` and a native
musl Rust target.

Publish the **release** p6 prebuilts before merging the companion Python SDK
wheel change. The SDK can consume these archives with its existing 0.15 crate
using `REACTOR_WEBRTC_LIB_DIR`, so a new crate release is not required for that
wheel pipeline. A later crate release will include automatic musl selection.

The optional Cisco OpenH264 download is unchanged; this change covers the
built-in codecs used by the client SDK, which does not enable that feature.

### Android Java/native namespace validation

Android archives require a `libwebrtc.jar` whose `org.webrtc` and `org.jni_zero`
classes are relocated to the configured `android_jni_package_prefix` (currently
`inc.reactor`). The build uses Chromium's pinned R8 relocation support; packaging
fails before creating the archive if the exact JAR is absent or incompatible.
`mise run test:android-jar` runs the fast regression tests without a WebRTC checkout.
A corrected p7 prebuilt must be built and published through the normal release
workflow before Kotlin consumers can update their dependency; this source change
does not repair already-published p6 archives.
