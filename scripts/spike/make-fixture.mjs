// Rebuild the Phase 0 stub rootfs fixture (deterministic tar + zstd -19).
//
//   node scripts/spike/make-fixture.mjs
//
// The fixture contains a static aarch64 Debian busybox as /bin/busybox, /bin/sh -> busybox,
// /init and /etc/resolv.conf. It is committed at scripts/spike/fixtures/stub-rootfs-arm64.tar.zst
// and its sha256 is pinned in scripts/rootfs.lock.json. The device spike unpacks it with the
// zstd crate and runs `sh -c 'echo ok'` through libproot.so from nativeLibraryDir.
import { createHash } from 'node:crypto'
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { execFileSync } from 'node:child_process'

const root = join(dirname(fileURLToPath(import.meta.url)), '..', '..')
const lock = JSON.parse(readFileSync(join(root, 'scripts', 'rootfs.lock.json'), 'utf8'))
const { upstream, debSha256, binarySha256 } = lock.components.busybox
const out = join(root, lock.components.spikeFixture.path)

const work = mkdtempSync(join(tmpdir(), 'dsh-fixture-'))
try {
  const deb = join(work, 'busybox.deb')
  const r = await fetch(upstream, { redirect: 'follow' })
  if (!r.ok) throw new Error(`${upstream}: HTTP ${r.status}`)
  writeFileSync(deb, Buffer.from(await r.arrayBuffer()))
  const got = createHash('sha256').update(readFileSync(deb)).digest('hex')
  if (got !== debSha256) throw new Error(`busybox deb sha256 mismatch: ${got} != ${debSha256}`)

  const unpack = join(work, 'deb')
  mkdirSync(unpack)
  execFileSync('ar', ['x', deb], { cwd: unpack })
  execFileSync('tar', ['-xJf', join(unpack, 'data.tar.xz'), './bin/busybox'], { cwd: unpack })
  const busybox = join(unpack, 'bin', 'busybox')
  const bgot = createHash('sha256').update(readFileSync(busybox)).digest('hex')
  if (bgot !== binarySha256) throw new Error(`busybox binary sha256 mismatch: ${bgot} != ${binarySha256}`)

  const stub = join(work, 'stub')
  for (const d of ['bin', 'etc', 'tmp', 'root']) mkdirSync(join(stub, d), { recursive: true })
  copyFileSync(busybox, join(stub, 'bin', 'busybox'))
  chmodSync(join(stub, 'bin', 'busybox'), 0o755)
  symlinkSync('busybox', join(stub, 'bin', 'sh'))
  writeFileSync(join(stub, 'init'), '#!/bin/sh\necho ok\n')
  chmodSync(join(stub, 'init'), 0o755)
  writeFileSync(join(stub, 'etc', 'resolv.conf'), 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n')

  mkdirSync(dirname(out), { recursive: true })
  const tar = execFileSync('tar', ['--sort=name', '--mtime=@0', '--owner=0', '--group=0', '--numeric-owner', '-C', stub, '-cf', '-', '.'], { maxBuffer: 64 * 1024 * 1024 })
  const tarFile = join(work, 'stub.tar')
  writeFileSync(tarFile, tar)
  execFileSync('zstd', ['-19', '-T0', '-q', '-f', '-o', out, tarFile])
  const buf = readFileSync(out)
  const sha = createHash('sha256').update(buf).digest('hex')
  console.log(`wrote ${out} (${buf.length} bytes, sha256 ${sha})`)
  if (sha !== lock.components.spikeFixture.sha256) {
    console.log(`note: fixture bytes differ from the pinned sha256 (${lock.components.spikeFixture.sha256}); tar/zstd versions can change the archive`)
  }
} finally {
  rmSync(work, { recursive: true, force: true })
}
