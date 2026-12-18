#!/usr/bin/env bash
#
# Build our libwebrtc for one target: fetch (depot_tools) → patch → gn gen →
# ninja → assemble the static lib. See ./README.md.
#
# Usage: build.sh <os> <arch> [debug|release]
#   os:   mac | ios | tvos | android | linux | linux-musl | win | visionos
#   arch: arm64 | x64 | arm | x86
#
# Env:
#   IOS_ENV=device|simulator   (ios/tvos; default device)
#   NINJA_TARGET=webrtc        (override the ninja target if needed)
#   NINJA_JOBS=<count>          (limit parallel compiler processes)
#   MAC_SDK_PATH=<dir>          (mac and tvos: build against this macOS SDK
#                                instead of Xcode's; e.g. the Command Line
#                                Tools' MacOSX26.5.sdk when Xcode's SDK is newer
#                                than the bundled lld understands. For tvos it
#                                applies to the host tools only.)
set -euo pipefail

OS="${1:?usage: build.sh <os> <arch> [profile]}"
ARCH="${2:?usage: build.sh <os> <arch> [profile]}"
PROFILE="${3:-release}"

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
# shellcheck disable=SC1090
source "$ROOT/WEBRTC_VERSION"

DEPOT="$HERE/depot_tools"
SRC="$HERE/src"                       # gclient root (.gclient + src/)
# iOS/tvOS/visionOS device and simulator share os+arch but differ by target
# environment, so fold IOS_ENV into the target slug to keep their outputs apart.
VARIANT=""
case "$OS" in ios|visionos|tvos) VARIANT="-${IOS_ENV:-device}" ;; esac
OUT="$HERE/out/$OS-$ARCH$VARIANT-$PROFILE"
# Keep the array nonempty for Bash 3.2's `set -u` behavior on macOS.
NINJA_ARGS=(-C "$OUT")
if [ -n "${NINJA_JOBS:-}" ]; then
  [[ "$NINJA_JOBS" =~ ^[1-9][0-9]*$ ]] || { echo "NINJA_JOBS must be a positive integer" >&2; exit 2; }
  NINJA_ARGS+=(-j "$NINJA_JOBS")
fi

# ── arch → gn target_cpu ──────────────────────────────────────────────────────
case "$ARCH" in
  x64|x86_64)     CPU=x64 ;;
  arm64|aarch64)  CPU=arm64 ;;
  arm|armv7)      CPU=arm ;;
  x86|i686)       CPU=x86 ;;
  *) echo "build.sh: unknown arch '$ARCH'" >&2; exit 2 ;;
esac

# ── os → gn target_os ─────────────────────────────────────────────────────────
case "$OS" in
  mac|macos)  GN_OS=mac ;;
  ios)        GN_OS=ios ;;
  tvos)       GN_OS=ios ;;    # gn: target_os="ios" + target_platform="tvos"
  android)    GN_OS=android ;;
  linux|linux-musl) GN_OS=linux ;;
  win|windows) GN_OS=win ;;
  visionos)   GN_OS=ios ;;    # toolchain-dependent; treated as an iOS variant for now
  *) echo "build.sh: unknown os '$OS'" >&2; exit 2 ;;
esac

if [ "$OS" = linux-musl ]; then
  if [ "$(uname -s)" != Linux ] || [ "$(uname -m)" != x86_64 ]; then
    echo "linux-musl builds require an x86_64 Linux host for Chromium's compiler" >&2
    exit 2
  fi
  case "$CPU" in x64|arm64) ;; *) echo "musl supports x64 and arm64" >&2; exit 2 ;; esac
  : "${REACTOR_MUSL_SYSROOT:?Run prepare-musl-sysroot.sh and set REACTOR_MUSL_SYSROOT}"
  REACTOR_MUSL_SYSROOT="$(cd "$REACTOR_MUSL_SYSROOT" && pwd)"
  [ -f "$REACTOR_MUSL_SYSROOT/usr/include/features.h" ] || { echo "missing musl sysroot headers" >&2; exit 1; }
fi

# MAC_SDK_PATH is the macOS SDK of a mac build, and of a tvos build's host tools
# (protoc and the protobuf plugins are built and linked for macOS whatever the
# target, so they hit the same lld/SDK mismatch).
mac_sdk_honoured() { [ "$GN_OS" = mac ] || [ "$OS" = tvos ]; }
# Resolved here, before the sync, so a relative or mistyped path fails now
# rather than as a dangling SDK link that gn/ninja trip over much later.
if [ -n "${MAC_SDK_PATH:-}" ] && ! mac_sdk_honoured; then
  echo "warning: MAC_SDK_PATH is only honoured for mac and tvos builds; ignoring it for $OS" >&2
fi
if mac_sdk_honoured && [ -n "${MAC_SDK_PATH:-}" ]; then
  sdk="$(cd "$MAC_SDK_PATH" 2>/dev/null && pwd)" || { echo "MAC_SDK_PATH not found: $MAC_SDK_PATH" >&2; exit 2; }
  [ -f "$sdk/SDKSettings.json" ] || { echo "MAC_SDK_PATH is not a macOS SDK: $sdk" >&2; exit 2; }
  MAC_SDK_PATH="$sdk"
fi
# gn only accepts an SDK under the build dir (Chromium links Xcode's own SDK
# into sdk/xcode_links for the same reason), so link MAC_SDK_PATH there and
# leave the link's path in MAC_SDK_LINK.
link_mac_sdk() {
  MAC_SDK_LINK="$OUT/sdk/local_links/$(basename "$MAC_SDK_PATH")"
  mkdir -p "$(dirname "$MAC_SDK_LINK")" && ln -sfn "$MAC_SDK_PATH" "$MAC_SDK_LINK"
}

# ── gn args (the heart of the build) ──────────────────────────────────────────
# Base args shared by every target, then per-OS additions. Rationale:
#   is_component_build=false   → one static libwebrtc.a (what we ship)
#   use_custom_libcxx=false    → link the *platform* C++ stdlib so the lib
#     (per OS)                    interops with our Rust/cc glue and the consuming
#                                app (mixing WebRTC's bundled libc++ with the
#                                app's is a classic source of crashes). Set
#                                per-OS below, since the "platform" stdlib and
#                                how we reach a modern one differs by target.
#   rtc_include_tests/examples/tools=false → trim the build
#   rtc_libvpx_build_vp9=true  → VP9 software codec
#   rtc_use_h265=true          → H.265 RTP packetization (RFC 7798) and SDP
#                                 negotiation. Outside Chromium it defaults to
#                                 proprietary_codecs (false), which leaves an
#                                 H.265 stream on the generic packetizer when
#                                 sent and without a depacketizer when
#                                 received. No H.265 codec comes with it.
#   treat_warnings_as_errors=false → tolerate upstream warnings across milestones
#   rtc_exclude_system_time=true (mac, ios, tvos) → libwebrtc leaves
#                                 webrtc::SystemTimeNanos() to the embedder. The
#                                 glue defines it, counting from the process's
#                                 first reading: upstream's own is the device's
#                                 uptime, which libwebrtc puts on the wire.
gn_args() {
  local args=(
    "is_debug=$([ "$PROFILE" = debug ] && echo true || echo false)"
    "is_component_build=false"
    "rtc_include_tests=false"
    "rtc_build_examples=false"
    "rtc_build_tools=false"
    "rtc_enable_protobuf=true"
    "treat_warnings_as_errors=false"
    "use_rtti=true"
    "rtc_libvpx_build_vp9=true"
    "rtc_use_h265=true"
    "target_os=\"$GN_OS\""
    "target_cpu=\"$CPU\""
  )
  case "$GN_OS" in
    mac)
      # Hardware H.264 via VideoToolbox; no software OpenH264 needed.
      # Modern Xcode libc++ is the platform stdlib for both lib and glue.
      args+=(
        "rtc_use_h264=false"
        "use_custom_libcxx=false"
        "symbol_level=1"
        "rtc_exclude_system_time=true"
      )
      if [ -n "${MAC_SDK_PATH:-}" ]; then
        # Returned, not left to set -e: this runs inside $(gn_args), where bash
        # clears errexit, so a failure would otherwise hand gn a dangling link.
        link_mac_sdk || return 1
        args+=("mac_sdk_path=\"$MAC_SDK_LINK\"")
      fi
      ;;
    ios)
      args+=(
        "ios_enable_code_signing=false"
        "rtc_enable_symbol_export=true"
        "rtc_use_h264=false"
        "use_custom_libcxx=false"
        "rtc_exclude_system_time=true"
        "target_environment=\"${IOS_ENV:-device}\""
      )
      ;;
    android)
      # Bundled libc++: it ships the libunwind that Chromium's link flags
      # (--unwindlib=none) otherwise leave out, so the NDK link resolves
      # _Unwind_* (undefined with use_custom_libcxx=false).
      # android_static_analysis=off: the default "build_server" needs autoninja
      # (AUTONINJA_BUILD_ID) for the Java validate-deps step; we build with plain
      # ninja and don't need Java lint/errorprone.
      # android_jni_package_prefix: repackages all org.webrtc.* Java classes into
      # inc.reactor.org.webrtc.* so the JAR is namespaced to Reactor, not LiveKit.
      # Patch 0002 wires this arg into jni_zero.gni's generate_jni templates.
      args+=(
        "symbol_level=1"
        "rtc_use_h264=false"
        "use_custom_libcxx=true"
        "android_static_analysis=\"off\""
        "android_jni_package_prefix=\"inc.reactor\""
      )
      ;;
    linux)
      # Always use WebRTC's *bundled* clang + bundled libc++:
      #   • the bundled clang is a Chromium fork with flags no stock clang has
      #     (-fno-lifetime-dse, …), so a host clang can't compile this;
      #   • the pinned debian sysroot's libstdc++ is too old for WebRTC's C++20
      #     (std::make_unique_for_overwrite; ssl_stream_adapter.h's nullptr_t),
      #     so use the bundled (modern) libc++.
      # Self-contained via the sysroot. The bundled clang is published for x86_64
      # hosts only, so arm64 is cross-compiled from x86_64 (see the sysroot fetch
      # above + the CI runner mapping). CREL (-Wa,--crel) is disabled for arm64
      # via patches/0003-disable-crel-for-arm64.patch so the produced libwebrtc.a
      # is compatible with consumer GNU ld on arm64 hosts.
      # No screen/desktop capture in a calling SDK: disable both linux backends
      # (X11 + PipeWire) so the lib carries no libX11 dependency.
      args+=(
        "rtc_use_x11=false"
        "rtc_use_pipewire=false"
        "is_clang=true"
        "use_sysroot=true"
        "use_custom_libcxx=true"
        "symbol_level=1"
      )
      ;;
    win)
      args+=("use_custom_libcxx=false" "symbol_level=1")
      ;;
  esac
  if [ "$OS" = tvos ]; then
    # tvOS is gn's iOS toolchain with target_platform="tvos" (AppleTVOS SDK,
    # arm64-apple-tvos triple); the ios branch above supplies the rest.
    #   use_blink=true  → upstream asserts it for tvOS (Chrome on tvOS is
    #     Blink-only). WebRTC's own code never reads it. What it does change
    #     here: libyuv's JPEG path (undone below) and deprecation warnings
    #     (silenced).
    #   ios_deployment_target="17.0" → the tvOS minimum. WebRTC's .gn gives
    #     every iOS-family build 14.0, which is right for iOS but not tvOS: the
    #     audio device uses tvOS 17.0 APIs unguarded
    #     (AVAudioSessionCategoryOptionAllowBluetooth,
    #     kAUVoiceIOProperty_MutedSpeechActivityEventListener), and Xcode 27's
    #     libc++ no longer supports tvOS below 15. At 17.0 nothing warns.
    #   libyuv_disable_jpeg=true → no HAVE_JPEG / libjpeg references, as on iOS.
    args+=(
      "target_platform=\"tvos\""
      "use_blink=true"
      "ios_deployment_target=\"17.0\""
      "libyuv_disable_jpeg=true"
    )
    # The host tools (protoc, …) are built for macOS: point them at MAC_SDK_PATH.
    if [ -n "${MAC_SDK_PATH:-}" ]; then
      link_mac_sdk || return 1
      args+=("mac_sdk_path=\"$MAC_SDK_LINK\"")
    fi
  fi
  if [ "$OS" = linux-musl ]; then
    args+=(
      "reactor_musl=true"
      "reactor_musl_sysroot=\"$REACTOR_MUSL_SYSROOT\""
      "custom_toolchain=\"//build/toolchain/linux/reactor_musl:clang_$CPU\""
      "host_toolchain=\"//build/toolchain/linux/reactor_musl:host\""
      # Ship native objects readable by the consumer's lld, not LLVM-version-
      # specific ThinLTO bitcode. The host still uses Chromium's bundled clang.
      "use_thin_lto=false"
    )
  fi
  echo "${args[*]}"
}

echo "==> reactor-webrtc build: os=$GN_OS cpu=$CPU profile=$PROFILE"
echo "    pinned: ${WEBRTC_BRANCH:-?} (${WEBRTC_MILESTONE:-?}) commit='${WEBRTC_COMMIT:-<branch head>}' patch=${REACTOR_PATCH_LEVEL:-?}"

# ── 1. depot_tools ────────────────────────────────────────────────────────────
if [ ! -d "$DEPOT" ]; then
  echo "==> cloning depot_tools"
  git clone --depth 1 https://chromium.googlesource.com/chromium/tools/depot_tools.git "$DEPOT"
fi
export PATH="$DEPOT:$PATH"
export DEPOT_TOOLS_UPDATE="${DEPOT_TOOLS_UPDATE:-1}"
# A fresh depot_tools checkout has no Python bootstrap for `fetch` yet.
"$DEPOT/ensure_bootstrap"

# ── 2. fetch + sync WebRTC at the pinned ref ──────────────────────────────────
mkdir -p "$SRC"
cd "$SRC"
if [ ! -d src ]; then
  echo "==> fetch webrtc (large; first run downloads ~tens of GB)"
  fetch --nohooks --no-history webrtc
fi
if [ "$GN_OS" = "android" ] && ! grep -q "target_os" .gclient 2>/dev/null; then
  echo "target_os=['android','linux']" >> .gclient
fi
REF="${WEBRTC_COMMIT:-}"
[ -z "$REF" ] && REF="$WEBRTC_BRANCH"
# Release builds live on branch-heads/*, which a default checkout does not
# fetch — add the refspec and sync --with_branch_heads.
if ! git -C src config --get-all remote.origin.fetch | grep -q branch-heads; then
  git -C src config --add remote.origin.fetch '+refs/branch-heads/*:refs/remotes/branch-heads/*'
fi
# A previous build leaves our patch series applied (modified tracked files);
# gclient sync refuses a dirty tree, so reset it first. Step 3 re-applies the
# patches after the sync.
if [ -d src/.git ]; then git -C src reset --hard >/dev/null 2>&1 || true; fi
# Restore the subrepos touched by the musl patch before switching targets or
# syncing a new revision. Remove only the two files that patch introduces.
for repo in build buildtools; do
  if [ -d "src/$repo/.git" ]; then
    git -C "src/$repo" reset --hard >/dev/null
  fi
done
# In this pinned revision jni_zero is tracked by the parent third_party repo,
# not a separate checkout. Restore exactly the files changed by patch 0002.
if [ -d src/third_party/.git ]; then
  git -C src/third_party restore --source=HEAD --staged --worktree -- \
    jni_zero/codegen/header_common.py jni_zero/jni_zero.gni
fi
rm -f src/build/config/reactor_musl.gni src/build/toolchain/linux/reactor_musl/BUILD.gn
echo "==> gclient sync -> src@$REF (--with_branch_heads)"
sync_ok=false
for attempt in 1 2 3; do
  if gclient sync --with_branch_heads --no-history --shallow -r "src@$REF" -D; then
    sync_ok=true
    break
  fi
  if [ "$attempt" -lt 3 ]; then
    delay=$((attempt * 20))
    echo "==> gclient sync failed (attempt $attempt/3); retrying in ${delay}s" >&2
    sleep "$delay"
  fi
done
$sync_ok || { echo "gclient sync failed after 3 attempts" >&2; exit 1; }
RESOLVED="$(git -C src rev-parse HEAD)"
echo "==> resolved WebRTC commit: $RESOLVED  (lock this in WEBRTC_VERSION:WEBRTC_COMMIT)"

# ── 3. apply our patch series ─────────────────────────────────────────────────
cd "$SRC/src"
git reset --hard "$RESOLVED" >/dev/null
# Also reset sub-repos that our patches touch (gclient sync already pinned
# them; reset makes repeated builds idempotent).
[ -d build/.git ]              && git -C build              reset --hard >/dev/null 2>&1 || true
[ -d third_party/jni_zero/.git ] && git -C third_party/jni_zero reset --hard >/dev/null 2>&1 || true
shopt -s nullglob
patches=("$HERE"/patches/*.patch)
if [ "$OS" = linux-musl ]; then
  patches+=("$HERE"/patches/linux-musl/*.patch)
fi
for p in "${patches[@]}"; do
  echo "==> applying patch $(basename "$p")"
  # Try git apply (works for files tracked by the main WebRTC repo); fall back
  # to patch(1) for files in third_party sub-repos (e.g. jni_zero).
  git apply --3way "$p" 2>/dev/null || patch -p1 < "$p"
done
shopt -u nullglob

# sdk/android/BUILD.gn is edited structurally rather than by context diff: it
# churns upstream every milestone. See configure-android-jni-build.py.
if [ "$OS" = android ]; then
  echo "==> configuring sdk/android/BUILD.gn for the Reactor JNI package prefix"
  python3 "$HERE/configure-android-jni-build.py" sdk/android/BUILD.gn
fi

# Cross-compiling linux/arm64 from an x86_64 host needs the arm64 sysroot, which
# the default sync (host arch only) does not fetch.
if [ "$OS" = linux ] && [ "$CPU" != "$(uname -m | sed 's/x86_64/x64/;s/aarch64/arm64/')" ]; then
  echo "==> installing linux sysroot for $CPU (cross)"
  python3 build/linux/sysroot_scripts/install-sysroot.py --arch="$CPU" \
    || python3 build/linux/sysroot_scripts/install_sysroot.py --arch="$CPU"
fi

# ── 4. gn gen ─────────────────────────────────────────────────────────────────
ARGS="$(gn_args)"
echo "==> gn gen $OUT"
echo "    args: $ARGS"
gn gen "$OUT" --args="$ARGS"

# ── 5. build the monolithic static lib ────────────────────────────────────────
echo "==> ninja -C $OUT ${NINJA_TARGET:-webrtc}"
ninja "${NINJA_ARGS[@]}" "${NINJA_TARGET:-webrtc}"
# The static archive target does not guarantee the distributable Java target.
if [ "$OS" = android ]; then
  ninja "${NINJA_ARGS[@]}" sdk/android:libwebrtc
fi

# ── 5a. Android JNI-registration investigation (temporary diagnostic) ────────
# On-device testing of android-h264 (PRs #59-61) found that a real app crashes
# at startup inside webrtc::InitAndroid() -> jni_zero::InitVM(): it looks up a
# generated Java "registration" class (jni_zero's GEN_JNI equivalent) that our
# build never produces. Confirmed by grepping the full ninja build log from the
# run that published webrtc-7907-a5ddff60-p4/android-arm64: zero mentions of
# "registration" anywhere in ~4400 build steps. That codegen is normally
# triggered by Chromium's own APK-assembly GN templates (android_apk /
# instrumentation_test_apk), which this build never invokes — we only ask ninja
# for the plain "webrtc" / libjingle_peerconnection_so targets directly.
#
# This step doesn't fix anything yet. It lists whatever *jni_registration*
# targets GN's dependency graph actually knows about for this target set (if
# any exist standalone, independent of an apk wrapper), then tries to build the
# most likely candidate by name directly, to see what ninja actually says.
# Remove once we've used the CI log to figure out the real fix.
if [ "$GN_OS" = "android" ]; then
  echo "==> [investigation] listing *jni_registration* targets known to GN"
  ninja -C "$OUT" -t targets all 2>/dev/null | grep -i jni_registration || echo "   (none found)"

  echo "==> [investigation] attempting to build sdk/android:libjingle_peerconnection_so__jni_registration directly"
  ninja -C "$OUT" "sdk/android:libjingle_peerconnection_so__jni_registration" 2>&1 | tail -40 || true
fi

# For linux/arm64 cross-compile: explicitly build the arm64 libc++ / libc++abi
# static libs.  Chromium's GN only adds common_deps (which contains libc++) as
# an implicit dep of executable/shared_library targets — not static_library
# targets.  In a cross-compile the arm64 default toolchain only builds the
# webrtc static library (no arm64 executables), so libc++.a is never scheduled
# for the arm64 toolchain.  For a native x64 build the host tools (executables)
# share the default toolchain, which is why x64 libc++.a appears in obj/ as a
# side-effect.  Build them explicitly here so package.sh can find and repack
# them into the self-contained prebuilt.
if [ "$GN_OS" = "linux" ] && \
   { [ "$OS" = linux-musl ] || [ "$CPU" != "$(uname -m | sed 's/x86_64/x64/;s/aarch64/arm64/')" ]; }; then
  echo "==> building target bundled libc++/libc++abi (cross-compile: not built automatically)"
  ninja "${NINJA_ARGS[@]}" \
    "obj/buildtools/third_party/libc++/libc++.a" \
    "obj/buildtools/third_party/libc++abi/libc++abi.a"
fi

# ── 6. assemble: copy the static lib next to the build dir ────────────────────
LIB="$OUT/obj/libwebrtc.a"
[ -f "$LIB" ] || { echo "build.sh: expected $LIB not found" >&2; exit 1; }
mkdir -p "$OUT/dist/lib"
cp "$LIB" "$OUT/dist/lib/libwebrtc.a"
echo "✅ built $OUT/dist/lib/libwebrtc.a ($(du -h "$LIB" | cut -f1))"
echo "   next: ./package.sh $OS $ARCH $PROFILE  (archives lib + headers, checksums)"
