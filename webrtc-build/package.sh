#!/usr/bin/env bash
#
# Package a built libwebrtc target into a checksummed prebuilt archive:
# the static lib + the WebRTC public headers (so reactor-webrtc-sys's C++ glue
# can compile against it). See ./README.md.
#
# Usage: package.sh <os> <arch> [debug|release]
set -euo pipefail

OS="${1:?usage: package.sh <os> <arch> [profile]}"
ARCH="${2:?usage: package.sh <os> <arch> [profile]}"
PROFILE="${3:-release}"

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
# shellcheck disable=SC1090
source "$ROOT/WEBRTC_VERSION"

# iOS/tvOS/visionOS: device and simulator differ by target environment (IOS_ENV).
VARIANT=""
case "$OS" in ios|visionos|tvos) VARIANT="-${IOS_ENV:-device}" ;; esac

SRC="$HERE/src/src"
OUT="$HERE/out/$OS-$ARCH$VARIANT-$PROFILE"
DIST="$HERE/dist"
STAGE="$OUT/dist"
NAME="reactor-webrtc-${OS}-${ARCH}${VARIANT}-${PROFILE}"

[ -f "$STAGE/lib/libwebrtc.a" ] || { echo "package.sh: build first (no libwebrtc.a)" >&2; exit 1; }

# ── Android: bundle the generated Java JAR ────────────────────────────────────
# Use the exact dist_jar output; arbitrary find results can select a stale JAR.
# Native JNI prefixing alone does not relocate bytecode.
if [ "$OS" = "android" ]; then
  JAR_PATH="$OUT/lib.java/sdk/android/libwebrtc.jar"
  python3 "$HERE/check-android-jar.py" "$JAR_PATH" "$OUT/args.gn"
  cp "$JAR_PATH" "$STAGE/lib/libwebrtc.jar"
  echo "   JAR: $JAR_PATH → $STAGE/lib/libwebrtc.jar"
fi

# ── tvOS: no camera API in the archive ────────────────────────────────────────
# An app links libwebrtc with -ObjC, which loads every member that defines a
# class or a category. A member that references AVCapture* then puts a camera
# API in the app, and the App Store asks it for NSCameraUsageDescription (patch
# 0015). The link test in CI does not look for the reference, so this is the
# only place it is checked.
if [ "$OS" = "tvos" ]; then
  CAMERA="$(nm -A -u "$STAGE/lib/libwebrtc.a" | awk '$NF ~ /AVCapture/')"
  if [ -n "$CAMERA" ]; then
    echo "package.sh: the tvOS libwebrtc.a references a camera API (patches/README.md, 0015):" >&2
    echo "$CAMERA" >&2
    exit 1
  fi
  echo "   tvOS: no AVCapture reference in libwebrtc.a"
fi

# ── tvOS: every object is built for the slice being packaged ──────────────────
# The device and simulator archives are both arm64, so only each member's
# LC_BUILD_VERSION platform tells them apart, and the linker refuses a member
# built for the other one. Packaging links nothing, so read the platform
# instead: an archive packaged under the wrong name would otherwise fail only
# where it is next linked. Each member is judged on its own, so that one with no
# LC_BUILD_VERSION cannot pass on the others' platform. otool says nothing of a
# member that is not Mach-O, so the members it reported are counted against
# ar's. otool prints the platform as a number or as a name, depending on its
# version.
if [ "$OS" = "tvos" ]; then
  case "${IOS_ENV:-device}" in
    simulator) WANT=tvossimulator ;;
    *)         WANT=tvos ;;
  esac
  LIB="$STAGE/lib/libwebrtc.a"
  MEMBERS="$(ar -t "$LIB" | grep -vc '^__\.SYMDEF' || true)"
  BAD="$(xcrun otool -l "$LIB" | LIB="$LIB" WANT="$WANT" MEMBERS="$MEMBERS" awk '
    function judge() {
      if (member == "") return
      seen++
      if (got == ENVIRON["WANT"]) return
      if (++bad <= 10) print "  " member ": " (got == "" ? "no LC_BUILD_VERSION" : "built for " got)
    }
    # A member starts at "<archive>(<member>):".
    index($0, ENVIRON["LIB"] "(") == 1 && /\):$/ {
      judge()
      member = substr($0, length(ENVIRON["LIB"]) + 2, length($0) - length(ENVIRON["LIB"]) - 3)
      got = ""
      next
    }
    $1 == "cmd" { build = ($2 == "LC_BUILD_VERSION") }
    build && $1 == "platform" {
      p = tolower($2)
      if (p == "3") p = "tvos"
      if (p == "8") p = "tvossimulator"
      if (index(" " got " ", " " p " ") == 0) got = (got == "" ? p : got " " p)
    }
    END {
      judge()
      if (bad > 10) print "  and " bad - 10 " more"
      if (seen != ENVIRON["MEMBERS"]) print "  otool read " seen + 0 " of the " ENVIRON["MEMBERS"] " members: the others are not Mach-O objects"
      if (ENVIRON["MEMBERS"] == 0) print "  the archive has no members"
    }')"
  if [ -n "$BAD" ]; then
    echo "package.sh: tvos ${IOS_ENV:-device} needs every member of libwebrtc.a built for '$WANT':" >&2
    echo "$BAD" >&2
    exit 1
  fi
  echo "   tvOS: all $MEMBERS objects are built for $WANT"
fi

# ── Headers: mirror WebRTC's public .h tree (preserving paths) ────────────────
# The static lib has no "install headers" step upstream; our glue needs the
# source headers. Copy *.h/*.inc preserving directory structure.
echo "==> staging headers from $SRC"
mkdir -p "$STAGE/include"
rsync -am \
  --include='*/' \
  --include='*.h' --include='*.inc' \
  --exclude='*' \
  --exclude='out/**' --exclude='.git/**' --exclude='test/**' \
  "$SRC/" "$STAGE/include/"

# ── Bundled libc++ headers (linux/android) ────────────────────────────────────
# Those targets link WebRTC's bundled libc++, whose ABI namespace is __Cr (not
# the platform libc++'s __1). A consumer's C++ glue must therefore compile
# against THESE headers, so ship them in full (they are extensionless — <vector>,
# __config — and skipped by the *.h filter above) plus the generated
# __config_site that pins the ABI namespace.
case "$OS" in
  linux|linux-musl|android)
    echo "==> staging bundled libc++ headers (ABI namespace __Cr)"
    for d in \
      third_party/libc++/src/include \
      third_party/libc++abi/src/include \
      buildtools/third_party/libc++ \
      buildtools/third_party/libc++abi; do
      if [ -d "$SRC/$d" ]; then
        mkdir -p "$STAGE/include/$d"
        rsync -am --exclude='test/**' "$SRC/$d/" "$STAGE/include/$d/"
      fi
    done
    # __config_site is generated (into buildtools/… or the out dir); libc++'s
    # <__config> includes it, so it must sit on the include path.
    CS="$(find "$SRC/buildtools/third_party/libc++" "$OUT" -name '__config_site' 2>/dev/null | head -1)"
    if [ -n "$CS" ]; then
      mkdir -p "$STAGE/include/buildtools/third_party/libc++"
      cp "$CS" "$STAGE/include/buildtools/third_party/libc++/__config_site"
      echo "   __config_site: $CS"
    else
      echo "   WARNING: __config_site not found — libc++ glue ABI may mismatch" >&2
    fi
    # The bundled libc++/libc++abi are *separate* static libs (not folded into
    # libwebrtc.a's complete_static_lib), so libwebrtc.a only *references* the
    # std::__Cr::* symbols. Ship the archives so the consumer can resolve them.
    # ninja emits these as THIN archives (members are .o *paths* relative to the
    # out dir, not embedded); a bare copy is unusable off-host. Repack fat so the
    # shipped .a is self-contained. (libwebrtc.a is complete_static_lib = already
    # fat, hence it worked.)
    FOUND=""
    for name in libc++.a libc++abi.a libunwind.a; do
      f="$(find "$OUT/obj" -name "$name" 2>/dev/null | head -1)"
      [ -n "$f" ] || continue
      # shellcheck disable=SC2046  # `ar t` prints member names; word-splitting is intended (each becomes an arg to `ar qcs`).
      ( cd "$OUT" && ar qcs "$STAGE/lib/$name" $(ar t "$f") )
      FOUND="$FOUND $name($(du -h "$STAGE/lib/$name" | cut -f1))"
    done
    echo "   bundled libc++ static libs (repacked fat):${FOUND:- <none found>}"
    ;;
esac

# ── Build profile marker (read by reactor-webrtc-sys/build.rs) ───────────────
# Lets build.rs match NDEBUG to the prebuilt's own DCHECK config: debug archives
# compile WebRTC without NDEBUG (RTC_DCHECK_IS_ON=1), which adds SequenceChecker
# members to base classes. Mismatching causes silent heap corruption (glibc aborts
# with "malloc(): invalid size (unsorted)"). Included in the archive below.
echo "$PROFILE" > "$STAGE/lib/build_profile"

# Record the libc ABI so consumers reject an archive for the wrong Linux target.
case "$OS" in
  linux) echo gnu > "$STAGE/lib/linux_libc" ;;
  linux-musl) echo musl > "$STAGE/lib/linux_libc" ;;
esac

# Record the C++ vtable ABI the archive was compiled with. Chromium picks it per
# target (relative on arm64 Android, absolute elsewhere), and the consumer's glue
# must match it: a mismatch links but crashes on the first virtual call from
# libwebrtc into the glue. Read it from gn so build.rs never has to guess.
if [ "$OS" = "android" ]; then
  VT="$(cd "$SRC" && PATH="$HERE/depot_tools:$PATH" gn args "$OUT" --list=use_relative_vtables_abi --short)"
  case "$VT" in
    "use_relative_vtables_abi = true") echo relative > "$STAGE/lib/cxx_vtables" ;;
    "use_relative_vtables_abi = false") echo absolute > "$STAGE/lib/cxx_vtables" ;;
    *) echo "package.sh: unexpected use_relative_vtables_abi: '$VT'" >&2; exit 1 ;;
  esac
  echo "   vtables: $(cat "$STAGE/lib/cxx_vtables")"
fi

# ── Archive + checksum ────────────────────────────────────────────────────────
mkdir -p "$DIST"
ARCHIVE="$DIST/$NAME.tar.zst"
echo "==> archiving $ARCHIVE"
tar --use-compress-program "zstd -19 -T0" \
    -cf "$ARCHIVE" -C "$STAGE" lib include

# shellcheck disable=SC2015  # intentional: prefer shasum, fall back to sha256sum when absent.
SHA="$( (command -v shasum >/dev/null && shasum -a 256 "$ARCHIVE" || sha256sum "$ARCHIVE") | awk '{print $1}')"
echo "$SHA  $NAME.tar.zst" > "$ARCHIVE.sha256"
echo "✅ $ARCHIVE"
echo "   sha256: $SHA"

# ── Manifest entry (consumed via REACTOR_WEBRTC_PREBUILT_URL) ─────────────────
# One JSON line per target; the publish step merges these into the index that
# reactor-webrtc-sys's build.rs reads.
RESOLVED="$(git -C "$SRC" rev-parse HEAD 2>/dev/null || echo "${WEBRTC_COMMIT:-unknown}")"
cat > "$DIST/$NAME.manifest.json" <<EOF
{
  "name": "$NAME",
  "os": "$OS",
  "arch": "$ARCH",
  "profile": "$PROFILE",
  "archive": "$NAME.tar.zst",
  "sha256": "$SHA",
  "webrtc_milestone": "${WEBRTC_MILESTONE:-unknown}",
  "webrtc_commit": "$RESOLVED",
  "reactor_patch_level": "${REACTOR_PATCH_LEVEL:-0}"
}
EOF
echo "   manifest: $DIST/$NAME.manifest.json"

# ── SBOM (CycloneDX) ──────────────────────────────────────────────────────────
"$HERE/sbom.sh" "$OS" "$ARCH" "$PROFILE" || echo "package.sh: SBOM generation skipped"
