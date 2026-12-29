// Pin a freshly built rootfs archive into scripts/rootfs.lock.json.
//
//   node scripts/pin-rootfs.mjs rootfs-arm64.manifest.json
//
// The app embeds scripts/rootfs.lock.json at compile time and verifies the downloaded
// archive against rootfs.sha512 (fail closed). Commit the lock change with the release.
import { readFileSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const lockPath = join(root, 'scripts', 'rootfs.lock.json')
const manifestPath = process.argv[2] || join(root, 'rootfs-arm64.manifest.json')
const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
const lock = JSON.parse(readFileSync(lockPath, 'utf8'))

const sha512 = String(manifest.sha512 || '')
const bytes = Number(manifest.bytes || 0)
if (!/^[0-9a-f]{128}$/.test(sha512)) throw new Error('manifest sha512 must be 128 lowercase hex characters')
if (!Number.isInteger(bytes) || bytes <= 0) throw new Error('manifest bytes must be a positive integer')
if (bytes > lock.rootfs.budgetMaxBytes || bytes > manifest.budget.maxBytes) throw new Error(`archive ${bytes} bytes exceeds the size budget`)

for (const key of ['node', 'pnpm', 'uv', 'dsh', 'esbuild', 'python', 'proot']) {
  if (manifest.pins?.[key] !== lock.pins[key]) throw new Error(`pin drift for ${key}: manifest ${manifest.pins?.[key]} vs lock ${lock.pins[key]}`)
}

lock.rootfs.sha512 = sha512
lock.rootfs.bytes = bytes
lock.rootfs.unpackedBytes = Number(manifest.unpackedBytes || lock.rootfs.unpackedBytes)
lock.rootfs.status = 'pinned'
lock.rootfs.archiveSha256 = String(manifest.sha256 || '')
lock.rootfs.pinnedAt = new Date().toISOString()
writeFileSync(lockPath, JSON.stringify(lock, null, 2) + '\n')
console.log(`pinned ${manifest.archive || 'rootfs-arm64.tar.zst'} (${bytes} bytes) in scripts/rootfs.lock.json`)
console.log('commit scripts/rootfs.lock.json and upload the archive to the release URL in rootfs.urls')
