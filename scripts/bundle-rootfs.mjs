// Bundle the built AI Engine rootfs INSIDE the APK (self-contained arm64 APK).
//
//   node scripts/bundle-rootfs.mjs [rootfs-arm64.tar.zst] [rootfs-arm64.manifest.json]
//
// 1. verifies the archive against its manifest (sha512, sha256, bytes) - fail closed
// 2. pins the archive sha512/bytes into scripts/rootfs.lock.json FOR THIS BUILD: the Rust
//    engine embeds the lock at compile time (include_str!) and verifies the bundled archive
//    against it fail-closed before unpacking. CI runs this in the build workspace only;
//    the committed lock keeps its own (release) pin.
// 3. copies the archive to app/src-tauri/engine-assets/<bundleAsset minus assets/> so
//    Gradle packs it into the APK as assets/dsh-engine/rootfs-arm64.tar.zst, next to
//    libproot.so in jniLibs. The APK then needs no network download to start the engine.
import { createHash } from 'node:crypto'
import { copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, statSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const log = (...a) => console.log('[bundle-rootfs]', ...a)
const fail = (msg) => { console.error('[bundle-rootfs] ERROR: ' + msg); process.exit(1) }

const archive = resolve(process.argv[2] || join(root, 'rootfs-arm64.tar.zst'))
const manifestPath = resolve(process.argv[3] || join(root, 'rootfs-arm64.manifest.json'))
const lockPath = join(root, 'scripts', 'rootfs.lock.json')
if (!existsSync(archive)) fail(`archive not found: ${archive}`)
if (!existsSync(manifestPath)) fail(`manifest not found: ${manifestPath}`)

const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
const buf = readFileSync(archive)
const sha512 = createHash('sha512').update(buf).digest('hex')
const sha256 = createHash('sha256').update(buf).digest('hex')
if (String(manifest.sha512) !== sha512) fail('archive sha512 does not match its manifest')
if (String(manifest.sha256) !== sha256) fail('archive sha256 does not match its manifest')
if (Number(manifest.bytes) !== buf.length) fail(`archive size ${buf.length} does not match its manifest (${manifest.bytes})`)

// Validates manifest pins, component checksums and the size budget against the lock, then
// writes the archive pin into the lock (same script as the release pin flow).
execFileSync(process.execPath, [join(root, 'scripts', 'pin-rootfs.mjs'), manifestPath], { stdio: 'inherit' })

const lock = JSON.parse(readFileSync(lockPath, 'utf8'))
const asset = String(lock.rootfs.bundleAsset || '')
if (!/^assets\/dsh-engine\/[A-Za-z0-9._-]+$/.test(asset)) fail(`lock rootfs.bundleAsset is invalid: ${asset}`)
if (!asset.endsWith('/' + lock.rootfs.name)) fail(`bundle asset ${asset} does not carry ${lock.rootfs.name}`)
const dest = join(root, 'app', 'src-tauri', 'engine-assets', asset.replace(/^assets\//, ''))
rmSync(dirname(dest), { recursive: true, force: true })
mkdirSync(dirname(dest), { recursive: true })
copyFileSync(archive, dest)
if (statSync(dest).size !== buf.length) fail('copied archive size mismatch')
log(`bundled ${asset} (${buf.length} bytes, sha512 ${sha512.slice(0, 16)}...)`)
log('the APK is self-contained: scripts/rootfs.lock.json now pins this archive for the build')
