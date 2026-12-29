# Phase 0 — Spike gate report

**Status: PENDING — NOT RUN ON AN ANDROID DEVICE. The gate has NOT passed.**

The build environment for this branch is an x86_64 Linux container with no Android SDK, no
`adb`, no attached device and no arm64 emulator. Phase 0 requires measured results on real
Android devices, so no pass/fail claim is made here. Everything below marked "NOT RUN" must be
filled in by running the spike on each target before the AI Engine runtime is treated as
shipped.

## What the spike does

| Step | Where |
| --- | --- |
| `libproot.so` (aarch64 proot, pinned `v26.10.08-a179d3e`, extracted binary sha256 `db1777ae6e1cd67164360b7f4f22042de98406a1a1141453962521c134ff4a0a`) shipped as `jniLibs/arm64-v8a/libproot.so` | `app/src-tauri/jniLibs/arm64-v8a/libproot.so`; jniLibs source dirs wired in `app/src-tauri/gen/android/app/build.gradle.kts` |
| Exec `libproot.so` from the app's `nativeLibraryDir` (never from app data) with a stub rootfs as `/` | `app/src-tauri/src/plugin_installer.rs` (`native_lib_dir`, `run_engine_blocking`, `spike_phase0_blocking`) |
| Decompress a `tar.zst` fixture with the `zstd` crate into app data and let proot read it | same file; fixture `scripts/spike/fixtures/stub-rootfs-arm64.tar.zst` (sha256 `b8c56ee3a421184f4000aa7f88b4abb45cf72ebe327a93e2ad7f99c256e2a5c2`, 879,990 bytes, busybox `sh`) |
| `sh -c 'echo ok'` inside the stub rootfs | `run_engine_blocking(&paths, "/bin/sh -c 'echo ok'", &[])` |
| Measure first-run (cold) and warm startup latency | `SpikeReport.first_run_ms`, `SpikeReport.warm_run_ms` |
| Sample `pnpm install` time under proot (only if the full rootfs is already unpacked on the device) | `SpikeReport.pnpm_install_ms`, `SpikeReport.engine_ready` |
| Host-side driver: push fixture into app data, invoke `spike_phase0` over WebView DevTools, record device model / Android release / API level, append to `docs/phase0-results.json`, exit non-zero on failure | `scripts/android-device.mjs spike` |

`spike_phase0` returns `{ fixtureOk, fixtureSha256, prootSha256Ok, echoOk, echoStdout,
firstRunMs, warmRunMs, engineReady, pnpmInstallMs, androidRelease, androidSdk, error }` and fails
closed on any checksum mismatch.

## Gate matrix (real devices)

One device per target Android release; the app is `targetSdk 36` and the debug package is
`cc.zexa.dshtether.dev` (override with `PKG=...`). Fill each row from `docs/phase0-results.json`
produced by `node scripts/android-device.mjs spike` on that device.

| Android | API | exec libproot.so from nativeLibraryDir | zstd unpack + proot read | `sh -c 'echo ok'` | first-run ms | warm ms | pnpm install ms | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 10 | 29 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |
| 11 | 30 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |
| 12 | 31 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |
| 13 | 33 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |
| 14 | 34 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |
| 15 | 35 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |
| 16 | 36 | NOT RUN | NOT RUN | NOT RUN | — | — | — | PENDING |

Minimum acceptable coverage for a PASS: Android 10 (API 29, the oldest supported release) and
Android 16 (API 36, the current target), plus every release in between that the app claims to
support. If any tested target fails any step, the gate FAILS.

## Host feasibility sanity check (NOT gate evidence)

A quick check on the x86_64 Linux build host (no Android involved) that the exec-plus-stub-rootfs
approach itself is sound:

- proot: ysdragon proot-x86_64 `v5.5.0` static build (same termux/proot lineage, different
  architecture and maintainer than the shipped `libproot.so`)
- stub root: busybox 1.35.0 (musl static), `/bin/sh` symlink to busybox
- command: `proot -r <stub> /bin/sh -c 'echo ok'`
- result: stdout `ok`, exit 0, **5 ms** wall clock (single sample, host x86_64, date 2026-12-29)

This says nothing about Android 10+ `nativeLibraryDir` exec restrictions, SELinux, seccomp,
or arm64 performance. It is not used to pass the gate.

## How to run the gate

```sh
# 1. Build and install the debug APK (from .github/workflows/android-debug.yml or locally)
# 2. With an arm64 device attached and USB debugging on:
node scripts/android-device.mjs devices
node scripts/android-device.mjs launch
node scripts/android-device.mjs spike            # pushes the fixture, runs the spike, saves docs/phase0-results.json

# Optional: unpack the real rootfs first (after its sha512 is pinned) to get the pnpm sample
node scripts/android-device.mjs bootstrap
node scripts/android-device.mjs spike
```

The `spike` command accepts any arm64 device; repeat it on each row of the matrix. It exits 0
only when `fixtureOk && prootSha256Ok && echoOk && firstRunMs > 0`.

## Decision

- **Gate verdict: PENDING.** No Android device has run the spike yet. The AI Engine runtime must
  not be treated as verified, and this branch must not be released on the strength of the host
  sanity check.
- If every tested Android version passes: record the results in this file and
  `docs/phase0-results.json`, then mark the gate PASS.
- If any tested Android version fails exec from `nativeLibraryDir`: STOP the proot pipeline and
  implement the minimal-roots fallback from the task specification (busybox + bash shipped as
  `lib*.so` in jniLibs, symlinks under `<data>/dsh-runtime/roots/bin`, Termux aarch64 packages
  with rewritten prefixes, on-demand Python stdlib, documented limits). The Phase 2 error
  translator and Phase 4 UX apply unchanged in either runtime.
