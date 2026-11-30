// Contract of the PTC engine as the Rust host will use it (PROTOCOL.md): spoken to directly over
// stdio, with sh answered by the host. No model and no network.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import readline from 'node:readline'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ptc-engine-test-'))
const { NODE_TEST_CONTEXT, ...env } = process.env
const engine = spawn(process.execPath, [path.join(import.meta.dirname, 'worker.mjs')], { cwd: dir, env: { ...env, PTC_ENGINE_SHELL_HOST: '1' }, stdio: ['pipe', 'pipe', 'inherit'] })
const lines = readline.createInterface({ input: engine.stdout })
const waiting = []
const shellCalls = []
let replyTo = (call) => ({ callId: call.callId, output: 'ran: ' + call.command })
lines.on('line', (line) => {
  const message = JSON.parse(line)
  if (message.call === 'sh') { shellCalls.push(message); engine.stdin.write(JSON.stringify(replyTo(message)) + '\n'); return }
  waiting.shift()(message)
})
const next = () => new Promise((resolve) => waiting.push(resolve))
let id = 0
const run = async (code, data) => { const reply = next(); engine.stdin.write(JSON.stringify({ id: ++id, code, data }) + '\n'); return reply }
const ready = next()
// The engine's working directory cannot be removed on Windows until it has exited.
test.after(async () => { const exited = new Promise((r) => engine.once('exit', r)); engine.stdin.end(); await exited; fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 }) })

test('starts with version 2', async () => {
  assert.deepEqual(await ready, { ready: true, version: 2 })
})
test('names survive between cells; the reply carries the cell id', async () => {
  await run('const a = 40; function f(x) { return x + 2 }')
  assert.deepEqual(await run('f(a)'), { id: 2, ok: true, output: '42' })
})
test('a thrown error is ok: false and keeps earlier names', async () => {
  const reply = await run('const kept = 1; missing.x')
  assert.equal(reply.ok, false)
  assert.match(reply.output, /^ReferenceError: missing is not defined/)
  assert.equal((await run('kept')).output, '1')
})
test('data arrives without JavaScript quoting', async () => {
  assert.equal((await run('data.t', { t: 'a`${b}\\c' })).output, 'a`${b}\\c')
})
test('sh goes to the host with an absolute cwd, and its reply returns into the running cell', async () => {
  const reply = await run('const r = await sh("git status", { timeout: 9, cwd: "sub" }); r.toUpperCase()')
  assert.equal(reply.output, 'RAN: GIT STATUS')
  const call = shellCalls.at(-1)
  assert.deepEqual({ command: call.command, timeout: call.timeout, cwd: call.cwd }, { command: 'git status', timeout: 9, cwd: path.join(dir, 'sub') })
  assert.equal(call.sandbox_permissions, undefined)
  assert.equal(call.justification, undefined)
})
test('a request for a wider mode carries the mode and its reason as given', async () => {
  replyTo = (call) => ({ callId: call.callId, output: '[not run: refused]' })
  const code = 'await sh("npm install", { sandbox_permissions: "danger-full-access", justification: "cache outside the folder" })'
  assert.equal((await run(code)).output, '[not run: refused]')
  const call = shellCalls.at(-1)
  assert.equal(call.sandbox_permissions, 'danger-full-access')
  assert.equal(call.justification, 'cache outside the folder')
})
test('files written by a cell land in the working directory', async () => {
  await run('await write("out/x.txt", "hi")')
  assert.equal(fs.readFileSync(path.join(dir, 'out', 'x.txt'), 'utf8'), 'hi')
})
