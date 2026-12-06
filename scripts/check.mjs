// Everything a change should pass before it is committed: formatting, the UI's types, clippy and
// the tests, one after another, with a summary at the end. The checks that open the app in a
// browser (ui:smoke, e2e:*) are not here: they take minutes and need Edge.
//
//   npm run check                        the whole workspace
//   npm run check -- -p ad-server -j 4   Rust only for the named crates, on 4 build jobs
//
// It never builds web/dist, which the running app serves. It drops the AGENT_PLANET_* and
// AGENT_DESK_* variables that a terminal inside the app passes on: a test that followed them
// once replaced the running app's UI, and the terminal's ones reach the running app itself.
import { spawnSync } from 'node:child_process'
import path from 'node:path'
import { pruneTarget } from './prune-target.mjs'

const root = path.resolve(import.meta.dirname, '..')
const usage = 'usage: npm run check -- [-p <crate>]... [-j <jobs>]'

const crates = []
let jobs = []
const args = process.argv.slice(2)
for (let at = 0; at < args.length; at++) {
  const [flag, value] = [args[at], args[at + 1]]
  if (flag === '-p' && value) crates.push(args[++at])
  else if (flag === '-j' && value) jobs = ['-j', args[++at]]
  else {
    console.error(`unknown option: ${flag}\n${usage}`)
    process.exit(2)
  }
}

const scope = crates.length ? crates.flatMap((name) => ['-p', name]) : ['--workspace']
// Windows names variables without regard to case.
const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !/^AGENT_(PLANET|DESK)_/i.test(name)))
const tsc = path.join(root, 'node_modules', 'typescript', 'bin', 'tsc')

const steps = [
  ['fmt', 'cargo', ['fmt', '--check', ...(crates.length ? scope : ['--all'])]],
  ['tsc', process.execPath, [tsc, '-p', 'web/tsconfig.json']],
  ['node tests', process.execPath, ['--test', 'web/tests/*.test.mjs', 'ptc/engine/*.test.mjs']],
  ['clippy', 'cargo', ['clippy', ...scope, ...jobs, '--all-targets', '--', '-D', 'warnings']],
  ['cargo test', 'cargo', ['test', ...scope, ...jobs]],
]

for (const line of pruneTarget(root)) console.log(`target: ${line}`)

const results = []
for (const [name, program, programArgs] of steps) {
  console.log(`\n=== ${name}: ${[path.basename(program), ...programArgs].join(' ')}`)
  const started = Date.now()
  const run = spawnSync(program, programArgs, { cwd: root, env, stdio: 'inherit' })
  const seconds = Math.round((Date.now() - started) / 1000)
  results.push({ name, ok: run.status === 0, seconds, error: run.error?.message })
}

console.log('\n=== summary')
for (const { name, ok, seconds, error } of results) {
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${name.padEnd(10)} ${String(seconds).padStart(4)} s${error ? `  (${error})` : ''}`)
}
process.exit(results.every((result) => result.ok) ? 0 : 1)
