#!/usr/bin/env bash
# Mirror every pinned download as a GitHub release asset so upstream removals cannot
# break CI or device provisioning. RequIRES: gh CLI authenticated with repo write access.
#
#   scripts/mirror-artifacts.sh            mirror rootfs-pins-v1 assets only
#   scripts/mirror-artifacts.sh --rootfs   also mirror rootfs-v1 (archive + manifest)
#
# Every file is sha256-verified against scripts/rootfs.lock.json before upload.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LOCK="$REPO_ROOT/scripts/rootfs.lock.json"
TAG="rootfs-pins-v1"
ROOTFS_TAG="rootfs-v1"
GH_REPO="${GH_REPO:-justfukkinoff-oss/dsh-tether}"
WITH_ROOTFS=0
[ "${1:-}" = "--rootfs" ] && WITH_ROOTFS=1

fail() { printf '[mirror] ERROR: %s\n' "$*" >&2; exit 1; }
log() { printf '[mirror] %s\n' "$*" >&2; }
command -v gh >/dev/null 2>&1 || fail "gh CLI is required"
command -v curl >/dev/null 2>&1 || fail "curl is required"
[ -f "$LOCK" ] || fail "missing $LOCK"

lock() { node -e 'const l=JSON.parse(require("fs").readFileSync(process.argv[1],"utf8"));const v=process.argv[2].split(".").reduce((o,k)=>o==null?o:o[k],l);process.stdout.write(String(v??""))' "$LOCK" "$1"; }
command -v node >/dev/null 2>&1 || fail "node is required"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

ensure_release() { # tag
  gh release view "$1" --repo "$GH_REPO" >/dev/null 2>&1 || gh release create "$1" --repo "$GH_REPO" --title "Pinned artifacts ($1)" --notes "Pinned downloads mirrored for fail-closed builds. See scripts/rootfs.lock.json." >/dev/null
}

fetch_verify() { # url dest sha256
  curl -fsSL --retry 3 --connect-timeout 20 -o "$2" "$1" || return 1
  printf '%s  %s\n' "$3" "$2" | sha256sum -c - >/dev/null 2>&1
}

upload() { # file name tag
  log "uploading $2 -> $3"
  gh release upload "$3" "$1#$2" --repo "$GH_REPO" --clobber >/dev/null
}

ensure_release "$TAG"

NODE_UP="$(lock components.node.upstream)"; NODE_SHA="$(lock components.node.sha256)"; NODE_MIRROR="$(lock components.node.mirror)"
fetch_verify "$NODE_UP" "$WORK/node.tar.gz" "$NODE_SHA" || fail "node upstream sha256 mismatch"
upload "$WORK/node.tar.gz" "$(basename "$NODE_MIRROR")" "$TAG"

UV_UP="$(lock components.uv.upstream)"; UV_SHA="$(lock components.uv.sha256)"; UV_MIRROR="$(lock components.uv.mirror)"
fetch_verify "$UV_UP" "$WORK/uv.tar.gz" "$UV_SHA" || fail "uv upstream sha256 mismatch"
upload "$WORK/uv.tar.gz" "$(basename "$UV_MIRROR")" "$TAG"

PROOT_UP="$(lock components.proot.upstream)"; PROOT_SHA="$(lock components.proot.sha256)"; PROOT_MIRROR="$(lock components.proot.mirror)"
fetch_verify "$PROOT_UP" "$WORK/proot.zip" "$PROOT_SHA" || fail "proot upstream sha256 mismatch"
upload "$WORK/proot.zip" "$(basename "$PROOT_MIRROR")" "$TAG"

PNPM_UP="$(lock components.pnpm.upstream)"; PNPM_TGZ_SHA="$(lock components.pnpm.tarballSha256)"
PNPM_CJS_SHA="$(lock components.pnpm.cjsSha256)"; PNPM_WORKER_SHA="$(lock components.pnpm.workerSha256)"
fetch_verify "$PNPM_UP" "$WORK/pnpm.tgz" "$PNPM_TGZ_SHA" || fail "pnpm tarball upstream sha256 mismatch"
mkdir -p "$WORK/pnpm"
tar -xzf "$WORK/pnpm.tgz" -C "$WORK/pnpm" package/dist/pnpm.cjs package/dist/worker.js
printf '%s  %s\n' "$PNPM_CJS_SHA" "$WORK/pnpm/package/dist/pnpm.cjs" | sha256sum -c - >/dev/null || fail "pnpm.cjs sha256 mismatch"
printf '%s  %s\n' "$PNPM_WORKER_SHA" "$WORK/pnpm/package/dist/worker.js" | sha256sum -c - >/dev/null || fail "pnpm worker.js sha256 mismatch"
upload "$WORK/pnpm/package/dist/pnpm.cjs" "$(basename "$(lock components.pnpm.mirror)")" "$TAG"
upload "$WORK/pnpm/package/dist/worker.js" "$(basename "$(lock components.pnpm.workerMirror)")" "$TAG"

if [ "$WITH_ROOTFS" = "1" ]; then
  ensure_release "$ROOTFS_TAG"
  [ -f "$REPO_ROOT/rootfs-arm64.tar.zst" ] || fail "rootfs-arm64.tar.zst not found in repo root (run scripts/build-rootfs.sh first)"
  [ -f "$REPO_ROOT/rootfs-arm64.manifest.json" ] || fail "rootfs-arm64.manifest.json not found in repo root"
  upload "$REPO_ROOT/rootfs-arm64.tar.zst" "rootfs-arm64.tar.zst" "$ROOTFS_TAG"
  upload "$REPO_ROOT/rootfs-arm64.manifest.json" "rootfs-arm64.manifest.json" "$ROOTFS_TAG"
fi

log "all pinned artifacts mirrored"
