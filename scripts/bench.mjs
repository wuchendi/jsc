// Benchmark the jsc binary on tests/bench/*.js: build time, module size, run
// time, and how run time grows when the input doubles.
//
//   node scripts/bench.mjs [--check] [path/to/jsc]
//
// Every program starts with `const N = <size>`; it is run at N and 2N. Run
// time is the median of several runs with the native code already cached, less
// the start-up time of `startup.js`. `--check` fails on a value above LIMITS:
// they catch lost caching and quadratic behaviour, not small slowdowns, so
// they hold on a slow machine.

import { execFileSync } from 'node:child_process'
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const LIMITS = { buildMs: 250, moduleKb: 1600, growth: 3 }
/** Quadratic today: an object finds a property by a linear search. */
const KNOWN_QUADRATIC = ['dictionary']
/** Growth of a run this short is timer noise. */
const MIN_RUN_MS = 10
const RUNS = 5

const args = process.argv.slice(2)
const check = args.includes('--check')
const jsc = args.find((arg) => !arg.startsWith('--')) ?? 'target/release/jsc'
const programs = join(import.meta.dirname, '../tests/bench')
const dir = mkdtempSync(join(tmpdir(), 'jsc-bench-'))
const { JSC_NO_CACHE: _, ...inherited } = process.env
const env = { ...inherited, XDG_CACHE_HOME: dir }

/** The median wall time in ms of `RUNS` runs of `jsc args`. */
function time(...args) {
  const times = Array.from({ length: RUNS }, () => {
    const start = performance.now()
    execFileSync(jsc, args, { env })
    return performance.now() - start
  })
  return times.sort((a, b) => a - b)[RUNS >> 1]
}

const failures = []
function measure(name, startup) {
  const source = readFileSync(join(programs, `${name}.js`), 'utf8')
  const size = Number(/^const N = (\d+)\n/.exec(source)?.[1])
  if (!size) throw new Error(`${name}.js must start with "const N = <size>"`)
  const write = (n) => {
    const path = join(dir, `${name}-${n}.js`)
    writeFileSync(path, source.replace(/\d+/, String(n)))
    return path
  }
  const [once, twice] = [write(size), write(2 * size)]
  const wasm = join(dir, 'out.wasm')
  const row = { buildMs: time('build', once, '-o', wasm) }
  row.moduleKb = statSync(wasm).size / 1024
  row.runMs = time(once) - startup
  row.growth = row.runMs < MIN_RUN_MS ? 0 : (time(twice) - startup) / row.runMs
  for (const [key, limit] of Object.entries(LIMITS)) {
    if (key === 'growth' && KNOWN_QUADRATIC.includes(name)) continue
    if (row[key] > limit) failures.push(`${name}: ${key} ${row[key].toFixed(1)} > ${limit}`)
  }
  const cells = [row.buildMs.toFixed(0), row.moduleKb.toFixed(0), row.runMs.toFixed(0)]
  console.log([name, ...cells, row.growth ? row.growth.toFixed(2) : '-'].join('\t'))
  return row.runMs
}

try {
  console.log('program\tbuild_ms\tmodule_kb\trun_ms\tgrowth')
  const names = readdirSync(programs).map((file) => file.replace(/\.js$/, ''))
  const startup = measure('startup', 0)
  for (const name of names.sort()) if (name !== 'startup') measure(name, startup)
} finally {
  rmSync(dir, { recursive: true, force: true })
}
for (const failure of failures) console.error(failure)
if (check && failures.length > 0) process.exit(1)
