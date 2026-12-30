// Real-device helper (adb + WebView CDP):
//   node scripts/android-device.mjs <command>
//
//   devices                 list attached devices
//   launch | stop | ps | avc | logcat [n] | clear | size | shot [out.png] | tap x y | text ...
//   eval '<js>'             evaluate JS in the app WebView (e.g. __TAURI__ calls)
//   bootstrap               unpack the AI Engine bundled in the APK (download fallback), print engine status
//   spike [fixture]         Phase 0 gate: unpack stub rootfs, run sh -c 'echo ok' through
//                           libproot.so from nativeLibraryDir, measure latency, save results
//   smoke                   Phase 3 smoke tests through engine_smoke (rootfs, node, pnpm,
//                           esbuild, python ssl, pure pip, pure-JS plugin, native retry)
//
// Env: PKG (default cc.zexa.dshtether.dev, the debug package), ADB (path to adb),
//      ANDROID_HOME (used to find adb when ADB is unset).
import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { platform } from 'node:os'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const ADB = process.env.ADB || (process.env.ANDROID_HOME
  ? join(process.env.ANDROID_HOME.replace(/\\/g, '/'), 'platform-tools', platform() === 'win32' ? 'adb.exe' : 'adb')
  : 'adb')
const PKG = process.env.PKG || 'cc.zexa.dshtether.dev'
const sh = (cmd) => spawnSync(ADB, ['shell', cmd], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
const prop = (name) => sh(`getprop ${name}`).stdout.trim()

function deviceInfo() {
  return {
    release: prop('ro.build.version.release'),
    sdk: Number(prop('ro.build.version.sdk')),
    abi: prop('ro.product.cpu.abi'),
    model: prop('ro.product.model'),
  }
}

function pushFixture(fixturePath) {
  const data = readFileSync(fixturePath).toString('base64')
  const remote = 'files/spike/stub-rootfs-arm64.tar.zst'
  const r = spawnSync(ADB, ['shell', `run-as ${PKG} sh -c 'mkdir -p files/spike && base64 -d > ${remote}'`], {
    input: data, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024,
  })
  if (r.status !== 0 || r.error) throw new Error(`run-as push failed: ${r.error?.message || r.stderr || r.stdout}`)
  const size = Number(sh(`run-as ${PKG} sh -c 'wc -c < ${remote}'`).stdout.trim())
  if (size !== readFileSync(fixturePath).length) throw new Error(`fixture push size mismatch: ${size}`)
  return size
}

/** Evaluate an expression in the debug app's WebView over the DevTools socket. */
async function cdpEval(expression, timeoutMs = 600000) {
  const pid = sh(`pidof ${PKG}`).stdout.trim()
  if (!pid) throw new Error(`app is not running: ${PKG} (run: node scripts/android-device.mjs launch)`)
  const socks = sh('cat /proc/net/unix').stdout.split('\n').filter((l) => l.includes(`webview_devtools_remote_${pid}`))
  if (!socks.length) throw new Error('WebView debug socket not found (debug build required)')
  spawnSync(ADB, ['forward', 'tcp:9229', `localabstract:webview_devtools_remote_${pid}`])
  try {
    const pages = await (await fetch('http://127.0.0.1:9229/json')).json()
    const page = pages.find((p) => p.type === 'page' && p.url.includes('tauri.localhost')) || pages.find((p) => p.type === 'page')
    if (!page) throw new Error('no WebView page found')
    const ws = new WebSocket(page.webSocketDebuggerUrl)
    await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = reject })
    let id = 0
    const pending = new Map()
    ws.onmessage = (e) => {
      const m = JSON.parse(e.data)
      if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id) }
    }
    const send = (method, params = {}) => new Promise((resolve) => {
      const i = ++id
      pending.set(i, resolve)
      ws.send(JSON.stringify({ id: i, method, params }))
    })
    await send('Runtime.enable')
    const timer = setTimeout(() => { console.error('watchdog timeout'); process.exit(2) }, timeoutMs)
    const r = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })
    clearTimeout(timer)
    ws.close()
    if (r.result?.exceptionDetails) {
      throw new Error(r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text)
    }
    return r.result?.result?.value
  } finally {
    spawnSync(ADB, ['forward', '--remove', 'tcp:9229'])
  }
}

const [cmd, ...args] = process.argv.slice(2)
switch (cmd) {
  case 'devices': console.log(spawnSync(ADB, ['devices', '-l'], { encoding: 'utf8' }).stdout.trim()); break
  case 'shot': {
    const out = args[0] || 'tmp_device.png'
    const png = spawnSync(ADB, ['exec-out', 'screencap', '-p'], { maxBuffer: 64 * 1024 * 1024 }).stdout
    writeFileSync(out, png)
    console.log('saved', out, png.length, 'bytes')
    break
  }
  case 'tap': console.log(sh(`input tap ${args[0]} ${args[1]}`).stdout); break
  case 'text': console.log(sh(`input text '${args.join(' ')}'`).stdout); break
  case 'launch': console.log(sh(`am start -n ${PKG}/cc.zexa.dshtether.MainActivity`).stdout); break
  case 'stop': console.log(sh(`am force-stop ${PKG}`).stdout); break
  case 'ps': console.log(sh("ps -A -o PID,PPID,RSS,NAME,ARGS | grep -E 'dshtether|libnode|libproot|proot' | grep -v grep").stdout); break
  case 'avc': console.log(sh("logcat -d -b all | grep -E 'avc: *denied' | grep -E 'dshtether|libnode|libproot|proot|node' | tail -20").stdout); break
  case 'logcat': console.log(sh(`logcat -d -v time | grep -E 'dshtether|Tauri|RustStdout|RustStderr|tether|engine' | tail -${args[0] || 60}`).stdout); break
  case 'clear': console.log(sh('logcat -c').stdout, 'cleared'); break
  case 'size': console.log(sh(`du -sh /data/data/${PKG}/ 2>/dev/null; ls /data/data/${PKG}/files 2>/dev/null`).stdout); break
  case 'eval': {
    const value = await cdpEval(args.join(' '))
    console.log(typeof value === 'object' ? JSON.stringify(value, null, 2) : String(value))
    break
  }
  case 'bootstrap': {
    const info = await cdpEval("window.__TAURI__.core.invoke('engine_bootstrap')", 900000)
    console.log(JSON.stringify(info, null, 2))
    break
  }
  case 'spike': {
    const fixturePath = args[0] || join(root, 'scripts/spike/fixtures/stub-rootfs-arm64.tar.zst')
    if (!existsSync(fixturePath)) { console.error('fixture not found:', fixturePath); process.exit(1) }
    const info = deviceInfo()
    console.log(`device: ${info.model}  Android ${info.release} (API ${info.sdk})  ${info.abi}`)
    if (!info.abi.includes('arm64')) { console.error('the Phase 0 gate needs an arm64-v8a device'); process.exit(1) }
    const bytes = pushFixture(fixturePath)
    console.log(`fixture pushed: ${bytes} bytes -> app files/spike/`)
    const report = await cdpEval("window.__TAURI__.core.invoke('spike_phase0', { fixture: null })", 300000)
    console.log(JSON.stringify(report, null, 2))
    const pass = !!(report && report.fixtureOk && report.prootSha256Ok && report.echoOk && report.firstRunMs > 0)
    const row = { ...info, ...report, pass, ranAt: new Date().toISOString() }
    const resultsPath = join(root, 'docs', 'phase0-results.json')
    let rows = []
    if (existsSync(resultsPath)) {
      try { rows = JSON.parse(readFileSync(resultsPath, 'utf8')) } catch { rows = [] }
    }
    rows = rows.filter((r) => !(r.release === info.release && r.sdk === info.sdk))
    rows.push(row)
    rows.sort((a, b) => a.sdk - b.sdk)
    mkdirSync(dirname(resultsPath), { recursive: true })
    writeFileSync(resultsPath, JSON.stringify(rows, null, 2) + '\n')
    console.log(pass ? 'PHASE 0 SPIKE: PASS' : 'PHASE 0 SPIKE: FAIL')
    console.log('saved', resultsPath)
    process.exit(pass ? 0 : 1)
  }
  case 'smoke': {
    console.log('running Phase 3 smoke tests inside the app (first Python run downloads it; this can take minutes)...')
    const report = await cdpEval("window.__TAURI__.core.invoke('engine_smoke')", 900000)
    if (!report || !Array.isArray(report.checks)) { console.error('unexpected smoke report:', report); process.exit(1) }
    for (const c of report.checks) console.log(`${c.ok ? 'PASS' : 'FAIL'}  ${c.name}  ${c.detail}`)
    console.log('build tools provisioned during smoke:', report.provisionedBuildTools)
    const resultsPath = join(root, 'docs', 'smoke-results.json')
    mkdirSync(dirname(resultsPath), { recursive: true })
    writeFileSync(resultsPath, JSON.stringify({ ...deviceInfo(), ...report, ranAt: new Date().toISOString() }, null, 2) + '\n')
    console.log(report.ok ? 'PHASE 3 SMOKE: PASS' : 'PHASE 3 SMOKE: FAIL')
    process.exit(report.ok ? 0 : 1)
  }
  default:
    console.log('usage: devices|launch|stop|shot [out.png]|tap x y|text ...|ps|avc|logcat [n]|clear|size|eval <js>|bootstrap|spike [fixture]|smoke')
    if (cmd) process.exit(1)
}
