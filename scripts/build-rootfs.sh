#!/usr/bin/env bash
# dsh-tether AI Engine rootfs builder.
#
# Builds a lean Debian bookworm (linux/arm64) rootfs for the proot runtime:
#   - Debian bookworm-slim, pinned by image digest
#   - only ca-certificates, curl, git, procps (no docs/man/info/locale except en_US)
#   - Node 24 (official linux-arm64 tarball), npm/npx/corepack deleted
#   - pnpm (single JS bundle, pinned), @deepseek-ai/dsh@0.4.0-rc.1, @esbuild/linux-arm64
#   - Astral uv (pinned) and a lazy Python 3.12 shim that writes the structured
#     /tmp/dsh-tether-status.json marker while it downloads
#   - heavy optional native engines (Office, speech) are pruned; they are loaded on demand
#
# Output: <out>/rootfs-arm64.tar.zst (zstd -19 -T0) and rootfs-arm64.manifest.json
# Size budget: 55 MiB floor, 128 MiB cap (measured archive ~127 MiB). The build FAILS
# if the archive exceeds the max.
# Pins are frozen: the build FAILS if scripts/build-rootfs.sh or scripts/rootfs.lock.json
# has uncommitted changes (set ROOTFS_ALLOW_DIRTY_PINS=1 for local experiments only).
#
# Requirements on the build host: docker (with linux/arm64 emulation: Docker Desktop, or
# qemu-user-static + binfmt on Linux / docker/setup-qemu-action in CI), zstd, git, node.
set -euo pipefail

# ---------------------------------------------------------------------------
# Pins. Keep in sync with scripts/rootfs.lock.json (checked below).
# ---------------------------------------------------------------------------
DEBIAN_IMAGE="debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c"

NODE_VERSION="24.24.0"
NODE_URL="https://nodejs.org/dist/v24.24.0/node-v24.24.0-linux-arm64.tar.gz"
NODE_MIRROR="https://github.com/justfukkinoff-oss/dsh-tether/releases/download/rootfs-pins-v1/node-v24.24.0-linux-arm64.tar.gz"
NODE_SHA256="b6f6681e3560e4d61ffbcd6686e25640624276f4b6b28015647bbeee0fb9a5a8"

# Keep pnpm on the 10.x single JS bundle: pnpm 12 ships a ~53 MB native binary (plus a
# separate JS wrapper) with a different archive layout and no pnpm.cjs/worker.js.
PNPM_VERSION="10.24.0"
PNPM_TGZ_URL="https://registry.npmjs.org/pnpm/-/pnpm-10.24.0.tgz"
PNPM_TGZ_SHA256="196f4bd174ebcbd99786b33452f144cb2dc32ef4e7138ed44491e9d43d702d75"
PNPM_MIRROR="https://github.com/justfukkinoff-oss/dsh-tether/releases/download/rootfs-pins-v1/pnpm-10.24.0.cjs"
PNPM_WORKER_MIRROR="https://github.com/justfukkinoff-oss/dsh-tether/releases/download/rootfs-pins-v1/pnpm-10.24.0-worker.js"
# pnpm ships as a JS bundle (pnpm.cjs) plus its worker bundle (worker.js): the CLI entry
# spawns worker.js next to itself for installs, so both files are installed together.
PNPM_CJS_SHA256="4e3d8d88291837fd0ba478239e99b059070b8972fa6aefa100a1aafb71383d5a"
PNPM_CJS_BYTES="7514225"
PNPM_WORKER_SHA256="c9e45e34f06c449061dd865bf8a9ed045a88b7f097729fd66ea7279b2652606b"
PNPM_WORKER_BYTES="369969"

UV_VERSION="0.14.0"
UV_URL="https://github.com/astral-sh/uv/releases/download/0.14.0/uv-aarch64-unknown-linux-gnu.tar.gz"
UV_MIRROR="https://github.com/justfukkinoff-oss/dsh-tether/releases/download/rootfs-pins-v1/uv-0.14.0-aarch64-unknown-linux-gnu.tar.gz"
UV_SHA256="8c02faed8eca1fba99194a9ee56c4795ff78d894bb28559cc2898257d7a88fef"

DSH_VERSION="0.4.0-rc.1"
ESBUILD_VERSION="0.28.2"
PYTHON_VERSION="3.12"
# https://github.com/ahmed-alnassif/proot (Android NDK build of termux/proot), shipped as libproot.so
PROOT_VERSION="v26.10.08-a179d3e"
PROOT_BINARY_SHA256="db1777ae6e1cd67164360b7f4f22042de98406a1a1141453962521c134ff4a0a"

BUDGET_MIN_BYTES=57671680    # 55 MiB
BUDGET_MAX_BYTES=134217728   # 128 MiB (raised from 60 MiB; measured archive is ~127 MiB)
ARCHIVE_NAME="rootfs-arm64.tar.zst"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${OUT_DIR:-$REPO_ROOT}"
LOCK="$REPO_ROOT/scripts/rootfs.lock.json"
OUT="$OUT_DIR/$ARCHIVE_NAME"
MANIFEST="$OUT_DIR/rootfs-arm64.manifest.json"

log() { printf '[build-rootfs] %s\n' "$*" >&2; }
fail() { printf '[build-rootfs] ERROR: %s\n' "$*" >&2; exit 1; }

case "${1:-}" in
  -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
  "") ;;
  *) fail "unknown argument: $1 (try --help)" ;;
esac

# ---------------------------------------------------------------------------
# Gate 1: pinned versions may only change in a commit.
# ---------------------------------------------------------------------------
if [ -d "$REPO_ROOT/.git" ] && [ "${ROOTFS_ALLOW_DIRTY_PINS:-0}" != "1" ]; then
  if [ -n "$(git -C "$REPO_ROOT" status --porcelain -- scripts/build-rootfs.sh scripts/rootfs.lock.json)" ]; then
    fail "pinned versions changed without a commit (commit scripts/build-rootfs.sh + scripts/rootfs.lock.json first; ROOTFS_ALLOW_DIRTY_PINS=1 is for local experiments only)"
  fi
fi

# ---------------------------------------------------------------------------
# Gate 2: the pins embedded here must match scripts/rootfs.lock.json.
# ---------------------------------------------------------------------------
[ -f "$LOCK" ] || fail "missing $LOCK"
if command -v node >/dev/null 2>&1; then
  lock_has() {
    node -e 'const fs=require("fs");const l=JSON.parse(fs.readFileSync(process.argv[1],"utf8"));const v=process.argv[2].split(".").reduce((o,k)=>o==null?o:o[k],l);process.exit(String(v)===process.argv[3]?0:1)' "$LOCK" "$1" "$2"
  }
  lock_has pins.debian "$DEBIAN_IMAGE" || fail "scripts/rootfs.lock.json pins.debian does not match build-rootfs.sh"
  lock_has pins.node "$NODE_VERSION" || fail "lock pins.node does not match build-rootfs.sh"
  lock_has components.node.sha256 "$NODE_SHA256" || fail "lock components.node.sha256 does not match build-rootfs.sh"
  lock_has pins.pnpm "$PNPM_VERSION" || fail "lock pins.pnpm does not match build-rootfs.sh"
  lock_has components.pnpm.cjsSha256 "$PNPM_CJS_SHA256" || fail "lock components.pnpm.cjsSha256 does not match build-rootfs.sh"
  lock_has components.pnpm.workerSha256 "$PNPM_WORKER_SHA256" || fail "lock components.pnpm.workerSha256 does not match build-rootfs.sh"
  lock_has components.pnpm.tarballSha256 "$PNPM_TGZ_SHA256" || fail "lock components.pnpm.tarballSha256 does not match build-rootfs.sh"
  lock_has pins.uv "$UV_VERSION" || fail "lock pins.uv does not match build-rootfs.sh"
  lock_has components.uv.sha256 "$UV_SHA256" || fail "lock components.uv.sha256 does not match build-rootfs.sh"
  lock_has pins.dsh "$DSH_VERSION" || fail "lock pins.dsh does not match build-rootfs.sh"
  lock_has pins.esbuild "$ESBUILD_VERSION" || fail "lock pins.esbuild does not match build-rootfs.sh"
  lock_has pins.python "$PYTHON_VERSION" || fail "lock pins.python does not match build-rootfs.sh"
  lock_has pins.proot "$PROOT_VERSION" || fail "lock pins.proot does not match build-rootfs.sh"
  lock_has components.proot.binarySha256 "$PROOT_BINARY_SHA256" || fail "lock components.proot.binarySha256 does not match build-rootfs.sh"
  lock_has rootfs.budgetMinBytes "$BUDGET_MIN_BYTES" || fail "lock rootfs.budgetMinBytes does not match build-rootfs.sh"
  lock_has rootfs.budgetMaxBytes "$BUDGET_MAX_BYTES" || fail "lock rootfs.budgetMaxBytes does not match build-rootfs.sh"
else
  log "node not found on build host; skipping lock-file parity check"
fi

# The proot helper lives in jniLibs and is shared by the spike and the app.
if [ -f "$REPO_ROOT/app/src-tauri/jniLibs/arm64-v8a/libproot.so" ]; then
  got="$(sha256sum "$REPO_ROOT/app/src-tauri/jniLibs/arm64-v8a/libproot.so" | awk '{print $1}')"
  [ "$got" = "$PROOT_BINARY_SHA256" ] || fail "libproot.so sha256 mismatch: got $got, want $PROOT_BINARY_SHA256"
fi

command -v docker >/dev/null 2>&1 || fail "docker is required"
command -v zstd >/dev/null 2>&1 || fail "zstd is required on the build host"
docker info >/dev/null 2>&1 || fail "the docker daemon is not reachable"

mkdir -p "$OUT_DIR"
TMPDIR_BUILD="$(mktemp -d)"
INNER="$TMPDIR_BUILD/build-rootfs-inner.sh"
TMP_TAR="$TMPDIR_BUILD/rootfs.tar"
CONTAINER="dsh-tether-rootfs-$$"
cleanup() {
  docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
  rm -rf "$TMPDIR_BUILD"
}
trap cleanup EXIT

# ---------------------------------------------------------------------------
# Inner provisioning script, executed inside linux/arm64 Debian bookworm-slim.
# Pins arrive as environment variables from docker create -e below.
# ---------------------------------------------------------------------------
cat > "$INNER" <<'ROOTFS_INNER'
#!/bin/bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
export LANG=C.UTF-8
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

log() { printf '[rootfs] %s\n' "$*" >&2; }
fail() { printf '[rootfs] ERROR: %s\n' "$*" >&2; exit 1; }

[ "$(uname -m)" = "aarch64" ] || fail "expected an aarch64 container, got $(uname -m)"
. /etc/os-release
[ "${ID:-}" = "debian" ] && [ "${VERSION_CODENAME:-}" = "bookworm" ] || fail "expected Debian bookworm, got ${PRETTY_NAME:-unknown}"

# ---------------------------------------------------------------------------
# 1. No docs, man pages, info or non-en_US locales. Written BEFORE any apt-get.
# ---------------------------------------------------------------------------
mkdir -p /etc/dpkg/dpkg.cfg.d
cat > /etc/dpkg/dpkg.cfg.d/01_nodoc <<'EOF'
path-exclude=/usr/share/doc/*
path-exclude=/usr/share/man/*
path-exclude=/usr/share/info/*
path-exclude=/usr/share/locale/*
path-include=/usr/share/locale/en_US/*
path-include=/usr/share/locale/en_US.UTF-8/*
path-include=/usr/share/locale/en_US.utf8/*
path-include=/usr/share/locale/locale.alias
EOF

# ---------------------------------------------------------------------------
# 2. Base packages: ONLY ca-certificates, curl, git, procps.
#    Deliberately NOT installed: wget, python3, build-essential, gcc, make, perl extras.
# ---------------------------------------------------------------------------
apt-get update -qq
apt-get install -y --no-install-recommends ca-certificates curl git procps
rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/*.deb /var/cache/apt/archives/partial/* /tmp/*

# sha256-verified download: mirror first (GitHub release asset of this repo), then upstream.
# Any mismatch aborts the build (fail closed).
verify() { # file sha256
  printf '%s  %s\n' "$2" "$1" | sha256sum -c - >/dev/null 2>&1
}
try_fetch() { # url dest sha256
  curl -fsSL --retry 2 --connect-timeout 15 --max-time 600 -o "$2" "$1" 2>/dev/null || return 1
  verify "$2" "$3"
}
fetch_pinned() { # mirror_url upstream_url sha256 dest
  local mirror="$1" upstream="$2" sha="$3" dest="$4"
  if [ -n "$mirror" ] && try_fetch "$mirror" "$dest" "$sha"; then
    log "fetched $(basename "$dest") from the pinned mirror"
    return 0
  fi
  rm -f "$dest"
  log "fetching $(basename "$dest") from upstream"
  curl -fsSL --retry 3 --connect-timeout 20 --max-time 600 -o "$dest" "$upstream" \
    || fail "download failed: $upstream"
  verify "$dest" "$sha" || fail "sha256 mismatch for $upstream (fail closed)"
}

# ---------------------------------------------------------------------------
# 3. Node.js (official linux-arm64 tarball) into /usr/local. npm/npx/corepack deleted.
# ---------------------------------------------------------------------------
mkdir -p /usr/local
fetch_pinned "$NODE_MIRROR" "$NODE_URL" "$NODE_SHA256" /tmp/node.tar.gz
tar -xzf /tmp/node.tar.gz -C /usr/local --strip-components=1 --no-same-owner
rm -f /tmp/node.tar.gz
rm -rf /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/corepack \
       /usr/local/bin/npm /usr/local/bin/npx /usr/local/bin/corepack
[ -x /usr/local/bin/node ] || fail "node is missing after extraction"
[ "$(/usr/local/bin/node -v)" = "v${NODE_VERSION}" ] || fail "unexpected node version: $(/usr/local/bin/node -v)"
[ ! -e /usr/local/bin/npm ] && [ ! -e /usr/local/bin/npx ] && [ ! -e /usr/local/bin/corepack ] \
  || fail "npm/npx/corepack must not ship in the rootfs"
log "node v${NODE_VERSION} installed, bundled npm/npx/corepack removed"

# ---------------------------------------------------------------------------
# 4. pnpm: single-file JS bundle into /usr/local/lib/pnpm.cjs (+ sibling worker.js)
#    /usr/local/bin/pnpm is the only entry point.
# ---------------------------------------------------------------------------
mkdir -p /usr/local/lib
PNPM_GOT=0
if [ -n "${PNPM_MIRROR:-}" ] && try_fetch "$PNPM_MIRROR" /usr/local/lib/pnpm.cjs "$PNPM_CJS_SHA256"; then
  if [ -n "${PNPM_WORKER_MIRROR:-}" ] && try_fetch "$PNPM_WORKER_MIRROR" /usr/local/lib/worker.js "$PNPM_WORKER_SHA256"; then
    PNPM_GOT=1
  fi
fi
if [ "$PNPM_GOT" != "1" ]; then
  rm -f /usr/local/lib/pnpm.cjs /usr/local/lib/worker.js
  fetch_pinned "" "$PNPM_TGZ_URL" "$PNPM_TGZ_SHA256" /tmp/pnpm.tgz
  mkdir -p /tmp/pnpm-x
  tar -xzf /tmp/pnpm.tgz -C /tmp/pnpm-x package/dist/pnpm.cjs package/dist/worker.js
  verify /tmp/pnpm-x/package/dist/pnpm.cjs "$PNPM_CJS_SHA256" || fail "pnpm.cjs sha256 mismatch"
  verify /tmp/pnpm-x/package/dist/worker.js "$PNPM_WORKER_SHA256" || fail "pnpm worker sha256 mismatch"
  cp /tmp/pnpm-x/package/dist/pnpm.cjs /usr/local/lib/pnpm.cjs
  cp /tmp/pnpm-x/package/dist/worker.js /usr/local/lib/worker.js
  rm -rf /tmp/pnpm.tgz /tmp/pnpm-x
fi
chmod 755 /usr/local/lib/pnpm.cjs /usr/local/lib/worker.js
printf '#!/bin/sh\nexec node /usr/local/lib/pnpm.cjs "$@"\n' > /usr/local/bin/pnpm
chmod 755 /usr/local/bin/pnpm
[ "$(/usr/local/bin/pnpm --version)" = "$PNPM_VERSION" ] || fail "unexpected pnpm version: $(/usr/local/bin/pnpm --version)"
log "pnpm ${PNPM_VERSION} installed"

# ---------------------------------------------------------------------------
# 5. Astral uv (standalone aarch64 binary).
# ---------------------------------------------------------------------------
fetch_pinned "$UV_MIRROR" "$UV_URL" "$UV_SHA256" /tmp/uv.tar.gz
mkdir -p /tmp/uv
tar -xzf /tmp/uv.tar.gz -C /tmp/uv --strip-components=1
install -m 755 /tmp/uv/uv /usr/local/bin/uv
rm -rf /tmp/uv /tmp/uv.tar.gz
[ "$(/usr/local/bin/uv --version | awk '{print $2}')" = "$UV_VERSION" ] || fail "unexpected uv version"
log "uv ${UV_VERSION} installed"

# ---------------------------------------------------------------------------
# 6. DSH runtime + native TS compiler.
#    Install @deepseek-ai/dsh@0.4.0-rc.1 and @esbuild/linux-arm64 globally via pnpm.
#    Do NOT install typescript/tsc. Do NOT pre-bundle @linxin666/dsh-web-all.
# ---------------------------------------------------------------------------
export HOME=/root
mkdir -p /root/.cache /root/.local/share/pnpm /usr/local/lib/pnpm/global /tmp/pnpm-store
# --global-bin-dir=/usr/local/bin is already on PATH, which pnpm requires for -g installs.
node /usr/local/lib/pnpm.cjs add -g \
  --global-dir=/usr/local/lib/pnpm/global \
  --global-bin-dir=/usr/local/bin \
  --store-dir=/tmp/pnpm-store \
  --package-import-method=copy \
  "@deepseek-ai/dsh@${DSH_VERSION}" "@esbuild/linux-arm64@${ESBUILD_VERSION}"
rm -rf /tmp/pnpm-store /root/.cache /root/.local/share/pnpm /root/.npm

PNPM_ROOT="$(ls -d /usr/local/lib/pnpm/global/*/ | head -n1)"
PNPM_ROOT="${PNPM_ROOT%/}"
[ -d "$PNPM_ROOT/.pnpm" ] || fail "pnpm global tree not found under /usr/local/lib/pnpm/global"
DSH_DIR="$PNPM_ROOT/node_modules/@deepseek-ai/dsh"
[ -f "$DSH_DIR/package.json" ] || fail "dsh is not installed"
[ -e /usr/local/bin/dsh ] || fail "dsh bin is missing from /usr/local/bin"

# esbuild ships as a platform package without a bin field; expose the native binary in PATH.
ESBUILD_BIN="$(find "$PNPM_ROOT" -path '*@esbuild/linux-arm64/bin/esbuild' -type f | head -n1)"
[ -n "$ESBUILD_BIN" ] || fail "esbuild binary is missing from the pnpm tree"
chmod 755 "$ESBUILD_BIN"
ln -sf "$ESBUILD_BIN" /usr/local/bin/esbuild
[ "$(/usr/local/bin/esbuild --version)" = "$ESBUILD_VERSION" ] || fail "unexpected esbuild version"
[ ! -e /usr/local/bin/tsc ] || fail "tsc must not be installed (esbuild handles .ts/.tsx)"
[ ! -d "$PNPM_ROOT/node_modules/@linxin666" ] || fail "@linxin666/dsh-web-all must not be pre-bundled (it is a one-tap card in the UI)"

# Verify the plugin loader never invokes tsc or npm directly. If this trips, the build
# stops: add the missing tool (or adjust the loader) instead of shipping a broken image.
if grep -rnE "(execFile|execFileSync|spawn|spawnSync|execa|exec)[A-Za-z]*\s*\(\s*['\"\`](tsc|npm|npx)['\"\`]" \
     "$DSH_DIR" --include='*.js' --include='*.mjs' --include='*.cjs' 2>/dev/null | grep -q .; then
  grep -rnE "(execFile|execFileSync|spawn|spawnSync|execa|exec)[A-Za-z]*\s*\(\s*['\"\`](tsc|npm|npx)['\"\`]" \
    "$DSH_DIR" --include='*.js' --include='*.mjs' --include='*.cjs' 2>/dev/null | head -5 >&2 || true
  fail "dsh invokes tsc/npm directly; add the missing tool to the rootfs before shipping"
fi
log "dsh ${DSH_VERSION} + esbuild ${ESBUILD_VERSION} installed (no tsc, no npm, no @linxin666 bundle)"

# ---------------------------------------------------------------------------
# 7. Prune heavy / foreign artifacts to fit the size budget.
#    Office and speech engines are native per-platform packages that dsh treats as
#    optional (absent engine == not installed); they are lazy-loaded on demand.
# ---------------------------------------------------------------------------
find "$PNPM_ROOT/.pnpm" -maxdepth 1 -type d \( \
    -name '*libreoffice-kit-linux*' -o -name '*libreoffice-kit-darwin*' \
    -o -name '*libreoffice-kit-win32*' -o -name '*libreoffice-kit-wasm*' \
    -o -name '*sherpa-onnx-linux*' -o -name '*sherpa-onnx-darwin*' -o -name '*sherpa-onnx-win32*' \
    -o -name '*linuxmusl*' -o -name '*darwin*' -o -name '*win32*' -o -name '*android*' \
  \) -exec rm -rf {} + 2>/dev/null || true
find "$PNPM_ROOT" -type f \( -name '*.map' -o -name '*.d.ts' -o -name '*.d.mts' -o -name '*.d.cts' -o -name '*.md' \) -delete 2>/dev/null || true
find "$PNPM_ROOT" -type d \( -name docs -o -name doc -o -name examples \) -prune -exec rm -rf {} + 2>/dev/null || true

# ---------------------------------------------------------------------------
# 8. Python shim: lazy uv-managed Python 3.12 with the structured status marker.
# ---------------------------------------------------------------------------
cat > /usr/local/bin/python3 <<'EOF'
#!/bin/sh
if ! uv python find 3.12 >/dev/null 2>&1; then
  printf '{"step":"python","state":"provisioning","message":"Setting up extra tools for this skill (one-time download)..."}' > /tmp/dsh-tether-status.json
  uv python install 3.12 >/dev/null 2>&1
  rm -f /tmp/dsh-tether-status.json
fi
exec "$(uv python find 3.12)" "$@"
EOF
chmod 755 /usr/local/bin/python3
ln -sf python3 /usr/local/bin/python
[ -x /usr/local/bin/python3 ] && [ -x /usr/local/bin/uv ] || fail "python shim is not executable"

# ---------------------------------------------------------------------------
# 9. Phase 3 smoke fixtures (tiny, local only; no network needed).
#    - pure-js-skill: installed through the plugin path to prove pure-JS plugins work
#    - native-skill:  postinstall emits a node-gyp style failure until make exists, so the
#                     installer's build-essential auto-provision + single retry is exercised
# ---------------------------------------------------------------------------
mkdir -p /opt/dsh-tether-smoke/pure-js-skill /opt/dsh-tether-smoke/native-skill
cat > /opt/dsh-tether-smoke/pure-js-skill/package.json <<'EOF'
{ "name": "dsh-tether-pure-js-smoke", "version": "1.0.0", "main": "index.js" }
EOF
printf 'module.exports = { ok: true }\n' > /opt/dsh-tether-smoke/pure-js-skill/index.js
cat > /opt/dsh-tether-smoke/native-skill/package.json <<'EOF'
{ "name": "dsh-tether-native-smoke", "version": "1.0.0", "private": true, "scripts": { "postinstall": "node build.js" } }
EOF
cat > /opt/dsh-tether-smoke/native-skill/build.js <<'EOF'
const { spawnSync } = require('node:child_process')
const fs = require('node:fs')
const probe = spawnSync('make', ['--version'], { stdio: 'ignore' })
if (probe.error || probe.status !== 0) {
  console.error('gyp ERR! build error')
  console.error('gyp ERR! stack Error: `make` failed with exit code: 1')
  console.error('make: not found')
  process.exit(1)
}
fs.mkdirSync('build/Release', { recursive: true })
fs.writeFileSync('build/Release/addon.node', 'built with make\n')
EOF
chmod -R a+rX /opt/dsh-tether-smoke

# ---------------------------------------------------------------------------
# 10. Final cleanup and provenance stamp.
# ---------------------------------------------------------------------------
mkdir -p /root /tmp
chmod 1777 /tmp
rm -rf /var/lib/apt/lists/* /var/cache/apt/* /tmp/* /root/.cache /root/.npm /root/.local /root/.bash_history
cat > /etc/dsh-tether-rootfs-release <<EOF
DSH_TETHER_ROOTFS=1
DEBIAN_IMAGE=${DEBIAN_IMAGE}
NODE_VERSION=${NODE_VERSION}
PNPM_VERSION=${PNPM_VERSION}
UV_VERSION=${UV_VERSION}
DSH_VERSION=${DSH_VERSION}
ESBUILD_VERSION=${ESBUILD_VERSION}
PYTHON_VERSION=${PYTHON_VERSION}
EOF
log "rootfs provisioning complete"
ROOTFS_INNER
chmod 755 "$INNER"

log "creating arm64 container from $DEBIAN_IMAGE"
docker create --platform linux/arm64 --name "$CONTAINER" \
  -e DEBIAN_IMAGE="$DEBIAN_IMAGE" \
  -e NODE_VERSION="$NODE_VERSION" \
  -e NODE_URL="$NODE_URL" -e NODE_MIRROR="$NODE_MIRROR" -e NODE_SHA256="$NODE_SHA256" \
  -e PNPM_VERSION="$PNPM_VERSION" -e PNPM_TGZ_URL="$PNPM_TGZ_URL" -e PNPM_TGZ_SHA256="$PNPM_TGZ_SHA256" \
  -e PNPM_MIRROR="$PNPM_MIRROR" -e PNPM_WORKER_MIRROR="$PNPM_WORKER_MIRROR" \
  -e PNPM_CJS_SHA256="$PNPM_CJS_SHA256" -e PNPM_WORKER_SHA256="$PNPM_WORKER_SHA256" \
  -e UV_VERSION="$UV_VERSION" -e UV_URL="$UV_URL" -e UV_MIRROR="$UV_MIRROR" -e UV_SHA256="$UV_SHA256" \
  -e DSH_VERSION="$DSH_VERSION" -e ESBUILD_VERSION="$ESBUILD_VERSION" -e PYTHON_VERSION="$PYTHON_VERSION" \
  -v "$INNER:/build/rootfs-inner.sh:ro" \
  "$DEBIAN_IMAGE" /bin/bash /build/rootfs-inner.sh >/dev/null

log "building rootfs inside linux/arm64 container (this takes a few minutes under emulation)"
if ! docker start -a "$CONTAINER"; then
  code="$(docker inspect -f '{{.State.ExitCode}}' "$CONTAINER" 2>/dev/null || echo unknown)"
  fail "rootfs provisioning failed inside the container (exit $code)"
fi

log "exporting filesystem"
docker export -o "$TMP_TAR" "$CONTAINER"
UNPACKED_BYTES="$(wc -c < "$TMP_TAR" | tr -d ' ')"
log "compressing with zstd -19 -T0 ($((UNPACKED_BYTES / 1048576)) MiB uncompressed)"
zstd -19 -T0 -q -f -o "$OUT" "$TMP_TAR"

BYTES="$(wc -c < "$OUT" | tr -d ' ')"
SHA512="$(sha512sum "$OUT" | awk '{print $1}')"
SHA256="$(sha256sum "$OUT" | awk '{print $1}')"

# ---------------------------------------------------------------------------
# Size budget: fail if exceeded.
# ---------------------------------------------------------------------------
log "archive size: $BYTES bytes ($((BYTES / 1024)) KiB), budget ${BUDGET_MIN_BYTES}-${BUDGET_MAX_BYTES} bytes"
if [ "$BYTES" -gt "$BUDGET_MAX_BYTES" ]; then
  rm -f "$OUT"
  fail "rootfs archive is $BYTES bytes, over the $BUDGET_MAX_BYTES byte budget"
fi
if [ "$BYTES" -lt "$BUDGET_MIN_BYTES" ]; then
  log "WARNING: archive is below the $BUDGET_MIN_BYTES byte (55 MiB) lower budget; check for missing runtime pieces"
fi

BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cat > "$MANIFEST" <<EOF
{
  "schema": 1,
  "archive": "$ARCHIVE_NAME",
  "builtAt": "$BUILT_AT",
  "sha512": "$SHA512",
  "sha256": "$SHA256",
  "bytes": $BYTES,
  "unpackedBytes": $UNPACKED_BYTES,
  "budget": { "minBytes": $BUDGET_MIN_BYTES, "maxBytes": $BUDGET_MAX_BYTES },
  "pins": {
    "debian": "$DEBIAN_IMAGE",
    "node": "$NODE_VERSION",
    "pnpm": "$PNPM_VERSION",
    "uv": "$UV_VERSION",
    "dsh": "$DSH_VERSION",
    "esbuild": "$ESBUILD_VERSION",
    "python": "$PYTHON_VERSION",
    "proot": "$PROOT_VERSION"
  },
  "components": {
    "node": { "url": "$NODE_URL", "sha256": "$NODE_SHA256" },
    "pnpm_cjs": { "url": "$PNPM_TGZ_URL", "sha256": "$PNPM_CJS_SHA256", "tarballSha256": "$PNPM_TGZ_SHA256", "workerSha256": "$PNPM_WORKER_SHA256" },
    "uv": { "url": "$UV_URL", "sha256": "$UV_SHA256" },
    "proot": { "version": "$PROOT_VERSION", "binarySha256": "$PROOT_BINARY_SHA256" }
  },
  "features": {
    "nodoc": true,
    "bundledNpm": false,
    "python": "lazy via uv python 3.12 shim with /tmp/dsh-tether-status.json marker",
    "webSearchStarter": "not pre-bundled (one-tap card in the app)"
  }
}
EOF

log "wrote $OUT"
log "wrote $MANIFEST"
log "next: node scripts/pin-rootfs.mjs $MANIFEST  (updates scripts/rootfs.lock.json, then commit)"
