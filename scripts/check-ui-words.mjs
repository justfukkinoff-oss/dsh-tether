// Zero-jargon guard for the AI Engine front end.
//
// Scans only user-visible wording:
//   - text nodes and aria-label / title / placeholder / alt attributes inside the
//     `ai-layer` block of app/ui/index.html
//   - string literals in app/ui/engine.js (comments stripped, event names and selectors skipped)
//
// Forbidden (case-insensitive): rootfs, proot, linux, container, daemon, npm, pnpm, localhost,
// stderr, the word "cli", and the substring "port" (so "support", "report", "export",
// "important" are rejected too).
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const WORDS = ['rootfs', 'proot', 'linux', 'container', 'daemon', 'npm', 'pnpm', 'localhost', 'stderr', 'port']
const hits = []

function check(text, where) {
  const lower = String(text).toLowerCase()
  for (const w of WORDS) {
    if (lower.includes(w)) hits.push(`${where}: "${w}" in ${JSON.stringify(String(text).trim().slice(0, 120))}`)
  }
  if (/\bcli\b/.test(lower)) hits.push(`${where}: "cli" in ${JSON.stringify(String(text).trim().slice(0, 120))}`)
}

// 1) HTML layer
const html = readFileSync(join(root, 'app/ui/index.html'), 'utf8')
const start = html.indexOf('<!-- ai-layer:start')
const end = html.indexOf('<!-- ai-layer:end -->')
if (start < 0 || end < 0) {
  console.error('ai-layer markers not found in app/ui/index.html')
  process.exit(1)
}
let layer = html.slice(start, end).replace(/<!--[\s\S]*?-->/g, '')
for (const m of layer.matchAll(/\b(?:aria-label|title|placeholder|alt)="([^"]*)"/g)) check(m[1], 'index.html[attr]')
layer = layer.replace(/<[^>]*>/g, '\n')
for (const chunk of layer.split('\n')) if (chunk.trim()) check(chunk, 'index.html[text]')

// 2) JS string literals
const js = readFileSync(join(root, 'app/ui/engine.js'), 'utf8')
  .replace(/\/\*[\s\S]*?\*\//g, '')
  .replace(/(^|[^:\\])\/\/[^\n]*/g, '$1')
const SKIP = new Set(['click', 'ai-hidden', 'ai-modal'])
for (const m of js.matchAll(/'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|`((?:[^`\\]|\\.)*)`/g)) {
  const literal = (m[1] ?? m[2] ?? m[3] ?? '').trim()
  if (!literal || SKIP.has(literal)) continue
  if (literal.startsWith('#') || literal.startsWith('.') || /^[a-z0-9-]+$/.test(literal) || literal.includes('_')) continue
  check(literal, 'engine.js[string]')
}

if (hits.length) {
  console.error('Forbidden vocabulary found in user-visible AI Engine wording:')
  for (const h of hits) console.error('  - ' + h)
  process.exit(1)
}
console.log('ui wording check: ok (0 forbidden words in the AI Engine layer)')
