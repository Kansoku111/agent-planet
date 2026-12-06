// The recorded exchanges of web/tests/contracts, which crates/ad-server/tests/contracts.rs replays
// against the server, must fit the UI's shapes in web/src/rpc-methods.ts: tsc rejects missing and
// unknown fields alike.
import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { promisify } from 'node:util'

const root = path.resolve(import.meta.dirname, '..', '..')
const recordings = path.join(root, 'web', 'tests', 'contracts')
const methodsFile = path.join(root, 'web', 'src', 'rpc-methods.ts')

/** The names RpcMethods lists. */
function typedMethods() {
  const text = fs.readFileSync(methodsFile, 'utf8')
  const start = text.indexOf('export type RpcMethods = {')
  assert.ok(start >= 0, 'RpcMethods not found in web/src/rpc-methods.ts')
  const block = text.slice(start, text.indexOf('\n}', start))
  return [...block.matchAll(/^\s+'([\w.]+)':/gm)].map((match) => match[1]).sort()
}

const recorded = fs.readdirSync(recordings).filter((name) => name.endsWith('.json')).map((name) => name.slice(0, -5)).sort()

test('each typed request has a recording, and each recording a type', () => {
  assert.deepEqual(recorded, typedMethods())
})

test('the recorded parameters and replies fit the UI types', async () => {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'planet-contracts-'))
  try {
    const types = path.join(root, 'web', 'src', 'rpc-methods').replaceAll('\\', '/')
    const lines = [`import type { RpcMethods } from '${types}'`]
    recorded.forEach((method, index) => {
      const { params, result } = JSON.parse(fs.readFileSync(path.join(recordings, `${method}.json`), 'utf8'))
      assert.ok(result, `${method}: no reply recorded (UPDATE_CONTRACTS=1 cargo test -p ad-server --test integration contracts::)`)
      lines.push(`export const params${index}: RpcMethods['${method}']['params'] = ${JSON.stringify(params, null, 2)}`)
      lines.push(`export const result${index}: RpcMethods['${method}']['result'] = ${JSON.stringify(result, null, 2)}`)
    })
    fs.writeFileSync(path.join(scratch, 'contracts.ts'), lines.join('\n') + '\n')
    fs.writeFileSync(path.join(scratch, 'tsconfig.json'), JSON.stringify({
      compilerOptions: { strict: true, noEmit: true, target: 'ES2022', module: 'ESNext', moduleResolution: 'Bundler', skipLibCheck: true, types: [] },
      files: ['contracts.ts'],
    }))
    const tsc = path.join(root, 'node_modules', 'typescript', 'bin', 'tsc')
    await promisify(execFile)(process.execPath, [tsc, '-p', path.join(scratch, 'tsconfig.json')])
      .catch((error) => assert.fail(error.stdout || error.message))
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true })
  }
})

/** `request<T>('settings.update', …)` would take the reply type on trust and skip the checks. */
test('no call gives a typed request a type argument', () => {
  const pattern = new RegExp(`>\\(\\s*['"\`](${typedMethods().map((name) => name.replaceAll('.', '\\.')).join('|')})['"\`]`)
  const found = []
  const scan = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const file = path.join(dir, entry.name)
      if (entry.isDirectory()) scan(file)
      else if (/\.tsx?$/.test(entry.name)) {
        fs.readFileSync(file, 'utf8').split('\n').forEach((line, at) => {
          if (pattern.test(line)) found.push(`${path.relative(root, file)}:${at + 1}`)
        })
      }
    }
  }
  scan(path.join(root, 'web', 'src'))
  assert.deepEqual(found, [])
})
