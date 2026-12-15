#!/usr/bin/env bash
#
# Publish the built prebuilts as a GitHub Release on this repo. Idempotent:
# creates the release for the pinned WebRTC version+patch level if missing, then
# uploads (clobbering) every per-target asset found in dist/ — the archive,
# its .sha256, the manifest, and the CycloneDX SBOM.
#
# Consumers pin a published asset by its sha256, so an upload may add to a
# release and must leave what was there as it was. The script records the
# digest of every asset before the upload and fails if one of them differs
# after it. Uploading the same bytes again passes.
#
# `reactor-webrtc-sys`'s build.rs (mode 2) consumes the assets by their stable
# release-download URLs:
#   https://github.com/<repo>/releases/download/<tag>/reactor-webrtc-<os>-<arch>-<profile>.tar.zst
#
# Usage: publish.sh [dist_dir]
# Env:
#   PUBLISH_REPO=owner/name   (default: reactor-team/reactor-webrtc)
#   PUBLISH_DRAFT=1           (create as a draft)
#   PUBLISH_LATEST=1          (mark as the 'latest' release; default: prerelease)
#   GH_TOKEN / GITHUB_TOKEN   (auth for gh)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
# shellcheck disable=SC1090
source "$ROOT/WEBRTC_VERSION"

REPO="${PUBLISH_REPO:-reactor-team/reactor-webrtc}"
DIST="${1:-$HERE/dist}"

command -v gh >/dev/null || { echo "publish.sh: gh CLI not found" >&2; exit 1; }

# ── Release tag derived from the pinned upstream version + our patch level ────
MNUM="$(printf '%s' "${WEBRTC_MILESTONE:-}" | tr -dc '0-9')"
[ -n "$MNUM" ] || MNUM="unknown"
COMMIT_SHORT="${WEBRTC_COMMIT:0:8}"
[ -n "$COMMIT_SHORT" ] || COMMIT_SHORT="nocommit"
TAG="webrtc-${MNUM}-${COMMIT_SHORT}-p${REACTOR_PATCH_LEVEL:-0}"

# ── Collect assets ────────────────────────────────────────────────────────────
shopt -s nullglob
assets=("$DIST"/*.tar.zst "$DIST"/*.tar.zst.sha256 "$DIST"/*.manifest.json "$DIST"/*.sbom.json)
shopt -u nullglob
[ ${#assets[@]} -gt 0 ] || { echo "publish.sh: no artifacts in $DIST (build + package first)" >&2; exit 1; }

ARCHIVES="$(printf '%s\n' "$DIST"/*.tar.zst 2>/dev/null | grep -c . || true)"
echo "==> publishing $ARCHIVES target archive(s) (${#assets[@]} assets) to $REPO @ $TAG"

NOTES="Prebuilt \`libwebrtc\` for Reactor's owned build.

- WebRTC milestone: \`${WEBRTC_MILESTONE:-unknown}\`
- WebRTC commit: \`${WEBRTC_COMMIT:-unknown}\`
- Reactor patch level: \`${REACTOR_PATCH_LEVEL:-0}\`

Each target ships \`reactor-webrtc-<os>-<arch>-<profile>.tar.zst\` (lib +
headers) with a matching \`.sha256\`, \`.manifest.json\`, and CycloneDX
\`.sbom.json\`. Consumed by \`reactor-webrtc-sys\` via
\`REACTOR_WEBRTC_PREBUILT_URL\`+\`_SHA256\`."

# One line an asset, sorted: <name><TAB><digest>. GitHub gives each asset's
# sha256 as its digest. An asset it holds none for is told apart by its id,
# which a replacement changes.
release_assets() {
  local api
  api="$(gh release view "$TAG" --repo "$REPO" --json apiUrl --jq .apiUrl)"
  gh api --paginate "$api/assets?per_page=100" \
    --jq '.[] | [.name, (.digest // "id:\(.id)")] | @tsv' | LC_ALL=C sort
}

# ── Create (if missing) then upload ───────────────────────────────────────────
BEFORE=""
if gh release view "$TAG" --repo "$REPO" >/dev/null 2>&1; then
  echo "    release $TAG exists — updating assets"
  BEFORE="$(release_assets)"
else
  flags=(--title "libwebrtc $TAG" --notes "$NOTES")
  [ "${PUBLISH_DRAFT:-0}" = 1 ] && flags+=(--draft)
  if [ "${PUBLISH_LATEST:-0}" = 1 ]; then flags+=(--latest); else flags+=(--prerelease); fi
  echo "    creating release $TAG"
  gh release create "$TAG" --repo "$REPO" "${flags[@]}"
fi

gh release upload "$TAG" --repo "$REPO" --clobber "${assets[@]}"

# ── Nothing that was already published has changed ────────────────────────────
if [ -n "$BEFORE" ]; then
  AFTER="$(release_assets)"
  # A line of BEFORE that AFTER lacks is an asset whose digest changed, or that is gone.
  CHANGED="$(LC_ALL=C comm -23 <(printf '%s\n' "$BEFORE") <(printf '%s\n' "$AFTER") | cut -f1)"
  if [ -n "$CHANGED" ]; then
    echo "publish.sh: $TAG no longer has these assets as it published them, and consumers pin them by sha256:" >&2
    printf '%s\n' "$CHANGED" | sed 's/^/  /' >&2
    exit 1
  fi
  HAD="$(printf '%s\n' "$BEFORE" | grep -c .)"
  HAS="$(printf '%s\n' "$AFTER" | grep -c .)"
  echo "    the $HAD asset(s) $TAG already had are unchanged; $((HAS - HAD)) added"
fi

echo "✅ published to https://github.com/$REPO/releases/tag/$TAG"
echo "   asset URL base: https://github.com/$REPO/releases/download/$TAG/"
