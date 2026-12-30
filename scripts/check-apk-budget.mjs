// Size-budget gate for CI (explicit failure):
//
//   node scripts/check-apk-budget.mjs --rootfs rootfs-arm64.tar.zst
//       fails unless the compressed rootfs is inside the size budget pinned in
//       scripts/rootfs.lock.json (same numbers scripts/build-rootfs.sh enforces)
//
//   node scripts/check-apk-budget.mjs --apk app-debug.apk [--baseline old.apk]
//       reads the APK zip directory (no external tools) and fails when the payload the
//       AI Engine adds to the APK (libproot.so + the bundled rootfs archive under
//       assets/dsh-engine/ + any engine lib) is over the budget in scripts/size-budget.json,
//       when a required engine entry is missing (the APK must be self-contained), or when
//       the retired Termux runtime (libnode.so / dsh-runtime.tar) is still shipped. With
//       --baseline it also fails when the whole APK grew more than maxDeltaOverBaselineBytes.
//       The budget is the rootfs cap (128 MiB) + 2 MiB for libproot.so and engine helpers.
//
// Both flags can be given together. Exit code 1 on any breach.
import { existsSync, readFileSync, statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const lock = JSON.parse(readFileSync(join(root, 'scripts/rootfs.lock.json'), 'utf8'))
const budget = JSON.parse(readFileSync(join(root, 'scripts/size-budget.json'), 'utf8'))

const args = process.argv.slice(2)
function opt(name) {
  const i = args.indexOf(name)
  return i >= 0 ? args[i + 1] : null
}
const fmt = (n) => `${(n / 1048576).toFixed(2)} MiB (${n} bytes)`
const failures = []
const checks = []

function readZipEntries(buf) {
  let eocd = -1
  for (let i = buf.length - 22; i >= Math.max(0, buf.length - 65557); i--) {
    if (buf.readUInt32LE(i) === 0x06054b50) { eocd = i; break }
  }
  if (eocd < 0) throw new Error('not a zip/apk (no end of central directory record)')
  let count = buf.readUInt16LE(eocd + 10)
  let cdSize = buf.readUInt32LE(eocd + 12)
  let cdOffset = buf.readUInt32LE(eocd + 16)
  if (cdOffset === 0xffffffff || count === 0xffff || cdSize === 0xffffffff) {
    const loc = eocd - 20
    if (loc >= 0 && buf.readUInt32LE(loc) === 0x07064b50) {
      const z64 = Number(buf.readBigUInt64LE(loc + 8))
      count = Number(buf.readBigUInt64LE(z64 + 32))
      cdSize = Number(buf.readBigUInt64LE(z64 + 40))
      cdOffset = Number(buf.readBigUInt64LE(z64 + 48))
    }
  }
  const entries = []
  let p = cdOffset
  for (let i = 0; i < count && p + 46 <= buf.length; i++) {
    if (buf.readUInt32LE(p) !== 0x02014b50) throw new Error('bad zip central directory entry')
    const comp = buf.readUInt32LE(p + 20)
    const uncomp = buf.readUInt32LE(p + 24)
    const nameLen = buf.readUInt16LE(p + 28)
    const extraLen = buf.readUInt16LE(p + 30)
    const commentLen = buf.readUInt16LE(p + 32)
    const name = buf.toString('utf8', p + 46, p + 46 + nameLen)
    entries.push({ name, comp, uncomp })
    p += 46 + nameLen + extraLen + commentLen
  }
  return entries
}

const rootfs = opt('--rootfs')
if (rootfs) {
  const path = resolve(rootfs)
  if (!existsSync(path)) {
    failures.push(`rootfs archive not found: ${rootfs}`)
  } else {
    const bytes = statSync(path).size
    const min = lock.rootfs.budgetMinBytes
    const max = lock.rootfs.budgetMaxBytes
    checks.push(`rootfs archive ${rootfs}: ${fmt(bytes)} (budget ${fmt(min)} - ${fmt(max)})`)
    if (bytes > max) failures.push(`rootfs archive is ${fmt(bytes)}, over the ${fmt(max)} budget`)
    if (bytes < min) failures.push(`rootfs archive is ${fmt(bytes)}, under the ${fmt(min)} floor (build likely incomplete)`)
  }
}

const apk = opt('--apk')
if (apk) {
  const path = resolve(apk)
  if (!existsSync(path)) {
    failures.push(`apk not found: ${apk}`)
  } else {
    const buf = readFileSync(path)
    const entries = readZipEntries(buf)
    const cfg = budget.apk
    const isEngineEntry = (name) =>
      cfg.engineEntries.includes(name) || cfg.engineEntryPrefixes.some((pre) => name.startsWith(pre))
    const engineEntries = entries.filter((e) => isEngineEntry(e.name))
    const payload = engineEntries.reduce((sum, e) => sum + e.comp, 0)
    checks.push(`apk ${apk}: ${fmt(buf.length)}, engine payload ${fmt(payload)} across ${engineEntries.length} entr${engineEntries.length === 1 ? 'y' : 'ies'}`)
    for (const e of engineEntries) checks.push(`  ${e.name}: ${fmt(e.comp)} compressed (${fmt(e.uncomp)} raw)`)
    if (!engineEntries.some((e) => e.name === 'lib/arm64-v8a/libproot.so')) {
      failures.push('apk has no lib/arm64-v8a/libproot.so (exec helper missing from jniLibs)')
    }
    if (payload > cfg.maxEnginePayloadBytes) {
      failures.push(`apk engine payload is ${fmt(payload)}, over the ${fmt(cfg.maxEnginePayloadBytes)} budget`)
    }
    for (const name of cfg.requiredEntries || []) {
      if (!entries.some((e) => e.name === name)) failures.push(`apk is not self-contained: missing ${name}`)
    }
    for (const name of cfg.forbiddenEntries || []) {
      if (entries.some((e) => e.name === name)) failures.push(`apk still ships the retired old runtime (${name}); one runtime only`)
    }
    if (lock.rootfs.bundleAsset) {
      const bundled = entries.find((e) => e.name === lock.rootfs.bundleAsset)
      if (bundled) {
        checks.push(`bundled rootfs ${lock.rootfs.bundleAsset}: ${fmt(bundled.uncomp)} (${fmt(bundled.comp)} compressed in apk)`)
        if (lock.rootfs.status === 'pinned' && bundled.uncomp !== lock.rootfs.bytes) {
          failures.push(`bundled rootfs is ${bundled.uncomp} bytes but the pinned lock says ${lock.rootfs.bytes}`)
        }
      }
    }
    const baseline = opt('--baseline')
    if (baseline) {
      const basePath = resolve(baseline)
      if (!existsSync(basePath)) {
        failures.push(`baseline apk not found: ${baseline}`)
      } else {
        const delta = buf.length - statSync(basePath).size
        checks.push(`apk delta over baseline ${baseline}: ${delta >= 0 ? '+' : ''}${fmt(delta)} (budget ${fmt(cfg.maxDeltaOverBaselineBytes)})`)
        if (delta > cfg.maxDeltaOverBaselineBytes) {
          failures.push(`apk grew by ${fmt(delta)} over the baseline, over the ${fmt(cfg.maxDeltaOverBaselineBytes)} budget`)
        }
      }
    }
  }
}

if (!rootfs && !apk) {
  console.error('usage: node scripts/check-apk-budget.mjs --rootfs <rootfs-arm64.tar.zst> | --apk <app.apk> [--baseline <old.apk>]')
  process.exit(2)
}

for (const line of checks) console.log(line)
if (failures.length) {
  for (const f of failures) console.error('SIZE BUDGET FAIL: ' + f)
  process.exit(1)
}
console.log('size budget: PASS')
