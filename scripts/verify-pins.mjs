// Verify every pinned artifact against scripts/rootfs.lock.json.
//
//   node scripts/verify-pins.mjs            offline: committed binaries + script pins
//   node scripts/verify-pins.mjs --fetch    also download each component and check sha256
//   node scripts/verify-pins.mjs --rootfs rootfs-arm64.tar.zst [--manifest m.json]
//                                           check a built archive + manifest against the lock
//
// Fails closed: any mismatch exits non-zero. CI runs the offline check on every push and
// the --fetch check in the rootfs job.
import { createHash } from 'node:crypto'
import { createWriteStream, existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const lock = JSON.parse(readFileSync(join(root, 'scripts', 'rootfs.lock.json'), 'utf8'))
const fetchMode = process.argv.includes('--fetch')
let failed = 0

const ok = (msg) => console.log(`ok   ${msg}`)
const bad = (msg) => { console.error(`FAIL ${msg}`); failed++ }
const sha256 = (buf) => createHash('sha256').update(buf).digest('hex')
const must = (cond, msg) => (cond ? ok(msg) : bad(msg))

// 1. Committed binaries.
const prootPath = join(root, lock.components.proot.jniLib)
if (!existsSync(prootPath)) bad(`missing ${lock.components.proot.jniLib}`)
else {
  const got = sha256(readFileSync(prootPath))
  must(got === lock.components.proot.binarySha256, `libproot.so sha256 ${got}`)
  must(readFileSync(prootPath).length === lock.components.proot.binaryBytes, `libproot.so size ${lock.components.proot.binaryBytes}`)
}
const fixturePath = join(root, lock.components.spikeFixture.path)
if (!existsSync(fixturePath)) bad(`missing ${lock.components.spikeFixture.path}`)
else {
  const buf = readFileSync(fixturePath)
  must(sha256(buf) === lock.components.spikeFixture.sha256, `spike fixture sha256 (${buf.length} bytes)`)
}

// 2. build-rootfs.sh embeds the same pins and checksums (match whole assignments, not
//    substrings, so a version bump without matching hashes/URLs is caught).
const builder = readFileSync(join(root, 'scripts', 'build-rootfs.sh'), 'utf8')
const expects = [
  ['pins.debian', 'DEBIAN_IMAGE', lock.pins.debian],
  ['pins.node', 'NODE_VERSION', lock.pins.node],
  ['pins.pnpm', 'PNPM_VERSION', lock.pins.pnpm],
  ['pins.uv', 'UV_VERSION', lock.pins.uv],
  ['pins.dsh', 'DSH_VERSION', lock.pins.dsh],
  ['pins.esbuild', 'ESBUILD_VERSION', lock.pins.esbuild],
  ['pins.python', 'PYTHON_VERSION', lock.pins.python],
  ['pins.proot', 'PROOT_VERSION', lock.pins.proot],
  ['node sha256', 'NODE_SHA256', lock.components.node.sha256],
  ['node mirror', 'NODE_MIRROR', lock.components.node.mirror],
  ['pnpm tarball sha256', 'PNPM_TGZ_SHA256', lock.components.pnpm.tarballSha256],
  ['pnpm mirror', 'PNPM_MIRROR', lock.components.pnpm.mirror],
  ['pnpm worker mirror', 'PNPM_WORKER_MIRROR', lock.components.pnpm.workerMirror],
  ['pnpm cjs sha256', 'PNPM_CJS_SHA256', lock.components.pnpm.cjsSha256],
  ['pnpm worker sha256', 'PNPM_WORKER_SHA256', lock.components.pnpm.workerSha256],
  ['uv sha256', 'UV_SHA256', lock.components.uv.sha256],
  ['proot binary sha256', 'PROOT_BINARY_SHA256', lock.components.proot.binarySha256],
]
for (const [name, key, value] of expects) {
  must(builder.includes(`${key}="${value}"`), `build-rootfs.sh ${key} matches lock ${name}`)
}
must(builder.includes(`BUDGET_MIN_BYTES=${lock.rootfs.budgetMinBytes} `), `build-rootfs.sh BUDGET_MIN_BYTES matches lock (${lock.rootfs.budgetMinBytes})`)
must(builder.includes(`BUDGET_MAX_BYTES=${lock.rootfs.budgetMaxBytes} `), `build-rootfs.sh BUDGET_MAX_BYTES matches lock (${lock.rootfs.budgetMaxBytes})`)

// 3. Budget sanity and the APK bundle asset path (self-contained APK).
must(lock.rootfs.budgetMinBytes === 55 * 1024 * 1024 && lock.rootfs.budgetMaxBytes > lock.rootfs.budgetMinBytes, `rootfs size budget is sane (${lock.rootfs.budgetMinBytes} floor, ${lock.rootfs.budgetMaxBytes} cap)`)
must(/^assets\/dsh-engine\/[A-Za-z0-9._-]+$/.test(String(lock.rootfs.bundleAsset || '')), `rootfs bundle asset path is valid (${lock.rootfs.bundleAsset})`)
must(String(lock.rootfs.bundleAsset || '').endsWith('/' + lock.rootfs.name), `rootfs bundle asset carries ${lock.rootfs.name}`)
if (lock.rootfs.status === 'pinned') {
  must(/^[0-9a-f]{128}$/.test(lock.rootfs.sha512) && lock.rootfs.bytes > 0, 'rootfs archive sha512 + size are pinned')
  must(lock.rootfs.bytes <= lock.rootfs.budgetMaxBytes, `pinned rootfs ${lock.rootfs.bytes} bytes is within budget`)
} else {
  console.log('note rootfs archive is not pinned yet (status: pending-build); the app fails closed until it is')
}

// 3b. Optional: verify a freshly built rootfs archive + manifest against the lock.
const rootfsArg = process.argv.includes('--rootfs') ? process.argv[process.argv.indexOf('--rootfs') + 1] : null
if (rootfsArg) {
  const archivePath = resolve(rootfsArg)
  const manifestArg = process.argv.includes('--manifest') ? process.argv[process.argv.indexOf('--manifest') + 1] : null
  const manifestPath = manifestArg ? resolve(manifestArg) : archivePath.replace(/rootfs-arm64\.tar\.zst$/, 'rootfs-arm64.manifest.json')
  if (!existsSync(archivePath)) bad(`rootfs archive missing: ${rootfsArg}`)
  else if (!existsSync(manifestPath)) bad(`rootfs manifest missing: ${manifestPath}`)
  else {
    const buf = readFileSync(archivePath)
    const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
    const sha512 = createHash('sha512').update(buf).digest('hex')
    must(manifest.sha512 === sha512, 'rootfs manifest sha512 matches archive')
    must(manifest.sha256 === sha256(buf), 'rootfs manifest sha256 matches archive')
    must(Number(manifest.bytes) === buf.length, `rootfs manifest bytes match archive (${buf.length})`)
    must(buf.length <= lock.rootfs.budgetMaxBytes, `rootfs archive ${buf.length} bytes is within the ${lock.rootfs.budgetMaxBytes} byte budget`)
    for (const key of ['debian', 'node', 'pnpm', 'uv', 'dsh', 'esbuild', 'python', 'proot']) {
      must(manifest.pins?.[key] === lock.pins[key], `rootfs manifest pin ${key} matches lock`)
    }
    must(manifest.components?.node?.sha256 === lock.components.node.sha256, 'rootfs manifest node sha256 matches lock')
    must(manifest.components?.uv?.sha256 === lock.components.uv.sha256, 'rootfs manifest uv sha256 matches lock')
    must(manifest.components?.pnpm_cjs?.sha256 === lock.components.pnpm.cjsSha256, 'rootfs manifest pnpm.cjs sha256 matches lock')
    must(manifest.components?.pnpm_cjs?.workerSha256 === lock.components.pnpm.workerSha256, 'rootfs manifest pnpm worker.js sha256 matches lock')
    must(manifest.components?.proot?.binarySha256 === lock.components.proot.binarySha256, 'rootfs manifest proot binary sha256 matches lock')
    if (lock.rootfs.status === 'pinned') {
      must(manifest.sha512 === lock.rootfs.sha512 && buf.length === lock.rootfs.bytes, 'built rootfs matches the pinned lock (sha512 + bytes)')
    } else {
      console.log('note lock rootfs is pending-build; run node scripts/pin-rootfs.mjs ' + manifestPath + ' and commit the lock change')
    }
  }
}

// 4. Optional network verification of upstream components.
async function download(url, dest) {
  const r = await fetch(url, { redirect: 'follow' })
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`)
  await pipeline(Readable.fromWeb(r.body), createWriteStream(dest))
}
if (fetchMode) {
  const dir = mkdtempSync(join(tmpdir(), 'dsh-pins-'))
  try {
    const checks = [
      ['node', lock.components.node.mirror, lock.components.node.upstream, lock.components.node.sha256],
      ['pnpm tarball', lock.components.pnpm.upstream, lock.components.pnpm.upstream, lock.components.pnpm.tarballSha256],
      ['uv', lock.components.uv.mirror, lock.components.uv.upstream, lock.components.uv.sha256],
      ['proot zip', lock.components.proot.mirror, lock.components.proot.upstream, lock.components.proot.sha256],
      ['busybox deb', '', lock.components.busybox.upstream, lock.components.busybox.debSha256],
    ]
    for (const [name, mirror, upstream, want] of checks) {
      let done = false
      for (const [url, label] of [[mirror, 'mirror'], [upstream, 'upstream']]) {
        if (!url) continue
        try {
          const dest = join(dir, `${name.replace(/\W+/g, '_')}-${label}`)
          await download(url, dest)
          const got = sha256(readFileSync(dest))
          if (got !== want) { bad(`${name} ${label} sha256 ${got} != ${want}`); done = true; break }
          ok(`${name} ${label} sha256 verified`)
          done = true
          break
        } catch (e) { console.log(`note ${name} ${label}: ${e.message}`) }
      }
      if (!done) bad(`${name}: no source could be verified`)
    }
    // pnpm cjs + worker are extracted from the verified tarball; check the extracted hashes.
    const tgz = join(dir, 'pnpm_tarball-upstream')
    if (existsSync(tgz)) {
      const out = join(dir, 'pnpm-extract')
      execFileSync('mkdir', ['-p', out])
      execFileSync('tar', ['-xzf', tgz, '-C', out, 'package/dist/pnpm.cjs', 'package/dist/worker.js'])
      must(sha256(readFileSync(join(out, 'package/dist/pnpm.cjs'))) === lock.components.pnpm.cjsSha256, 'pnpm.cjs extracted sha256')
      must(sha256(readFileSync(join(out, 'package/dist/worker.js'))) === lock.components.pnpm.workerSha256, 'pnpm worker.js extracted sha256')
    }
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

if (failed) { console.error(`\n${failed} pin check(s) failed`); process.exit(1) }
console.log('\nall pin checks passed')
