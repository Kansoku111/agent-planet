// The PTC engine: a process whose global scope is the REPL state. Hosts (this repo's agent, or a
// pi extension, or a Rust server) start it with the task folder as its working directory and talk
// JSON lines over stdin/stdout; see PROTOCOL.md. Its own stdout carries only the protocol, so
// anything a cell writes to process.stdout/stderr is captured into the cell's output instead.
import vm from 'node:vm'
// Imported rather than the global, so that a cell's own `process` (const process = ...) cannot break sh.
import process from 'node:process'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import path from 'node:path'
import readline from 'node:readline'
import { createRequire } from 'node:module'
import util from 'node:util'
import { transform } from './transform.js'
import { sh as localSh, read, write, edit, find, grep, view, editLines } from './files.js'

// The import() loader option prints an experimental warning into the first cell's output.
process.removeAllListeners('warning')
// 12k made the model re-read files whose middle was cut (triage smoke); dsh spills at about 49k.
const OUTPUT_LIMIT = Number(process.env.PTC_ENGINE_OUTPUT_LIMIT ?? 30_000)
const protocolWrite = process.stdout.write.bind(process.stdout)
// A lone surrogate (a string cut inside an emoji) becomes a \udXXX escape that strict JSON parsers
// reject, which lost the reply and hung the call; it is sent as U+FFFD instead. The leading newline
// keeps a protocol line whole when something wrote to fd 1 directly (fs.writeSync(1, ...), a child
// with stdio 'inherit'): the host gets that text as a line of its own.
const wellFormed = (_key, value) => typeof value === 'string' ? value.toWellFormed() : value
const send = (message) => protocolWrite('\n' + JSON.stringify(message, wellFormed) + '\n')

let logs = []
const show = (v) => typeof v === 'string' ? v : util.inspect(v, { depth: 6, maxArrayLength: 200, maxStringLength: 20000, breakLength: 120 })
for (const name of ['log', 'info', 'warn', 'error', 'debug']) console[name] = (...args) => { logs.push(args.map(show).join(' ')) }
for (const stream of [process.stdout, process.stderr]) stream.write = (chunk, ...rest) => { logs.push(String(chunk).replace(/\n$/, '')); rest.find((x) => typeof x === 'function')?.(); return true }

export function clip(text, limit = OUTPUT_LIMIT) {
  if (text.length <= limit) return text
  const head = Math.floor(limit * 0.6), tail = limit - head
  return text.slice(0, head) + '\n[... ' + (text.length - limit) + ' characters cut; return or log less ...]\n' + text.slice(-tail)
}

// Inside a sandbox the engine cannot run commands itself (Windows: a confined process cannot open the
// named pipes Node uses for a child's output, and Git Bash does not start at Low integrity), so sh asks
// the host, which runs each command in a sandbox of its own.
let shellCalls = 0
const shellReplies = new Map()
// sandbox_permissions + justification: a wider mode for this one command and the reason shown to the
// user, who must approve it (the escalation arguments of Agent Planet's shell tool). The host checks them.
const hostSh = (command, { timeout = 300, cwd, sandbox_permissions, justification } = {}) => new Promise((resolve) => {
  const callId = ++shellCalls
  shellReplies.set(callId, resolve)
  const escalation = {
    ...(sandbox_permissions !== undefined ? { sandbox_permissions } : {}),
    ...(justification !== undefined ? { justification } : {}),
  }
  send({ call: 'sh', callId, command: String(command), timeout, cwd: path.resolve(cwd ?? process.cwd()), ...escalation })
})
const sh = process.env.PTC_ENGINE_SHELL_HOST === '1' ? hostSh : localSh

// Names a cell declares at top level become properties of globalThis (transform.js). Some globals are
// getters (crypto, navigator), where `crypto = require('node:crypto')` was silently ignored, so they
// are replaced by plain properties before they are assigned. Returns value, for transform.js.
function declare(names, value) {
  for (const name of names) {
    const own = Object.getOwnPropertyDescriptor(globalThis, name)
    if (own && own.configurable && (own.get || own.set || !own.writable)) Object.defineProperty(globalThis, name, { value: undefined, writable: true, enumerable: true, configurable: true })
  }
  return value
}
Object.defineProperty(globalThis, '__ptcDeclare', { value: declare })

let cellWrites = null
const noteWrite = (file) => { if (cellWrites && typeof file === 'string') cellWrites.add(file) }
const trackedWrite = async (file, text) => { const r = await write(file, text); noteWrite(file); return r }
const trackedEdit = async (file, oldText, newText, opts) => { const r = await edit(file, oldText, newText, opts); noteWrite(file); return r }
const trackedEditLines = async (file, from, to, newText) => { const r = await editLines(file, from, to, newText); noteWrite(file); return r }

Object.assign(globalThis, { sh, read, write: trackedWrite, edit: trackedEdit, find, grep, view, editLines: trackedEditLines, fs, fsp, path, require: createRequire(path.join(process.cwd(), 'repl.js')) })

let cell = 0
async function run({ id, code, data }) {
  // Printed between calls (a timer, a rejection noticed after the call returned): shown with this one.
  const late = logs
  logs = late.length ? ['[printed after the previous call returned:]', ...late, '[this call:]'] : []
  // Text passed beside the code reaches the cell without any JavaScript quoting.
  globalThis.data = data
  const written = new Set()
  cellWrites = written
  let value, error
  try {
    const wrapped = transform(code)
    // The loader option makes import() work inside cells (it failed with ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING).
    value = await vm.runInThisContext(wrapped, { filename: 'cell' + (++cell) + '.js', importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER })
  } catch (e) {
    // The whole message (it can span lines), then only the model's own frames; worker internals are noise.
    error = e instanceof Error ? (e.name || 'Error') + ': ' + e.message + '\n' + String(e.stack ?? '').split('\n').filter((l) => /^\s+at .*cell\d+\.js/.test(l)).join('\n') : 'Error: thrown ' + show(e)
  } finally {
    cellWrites = null
  }
  const parts = [...logs]
  if (value !== undefined) parts.push(show(value))
  if (error) {
    parts.push(error)
    if (written.size) {
      const files = [...written]
      const shown = files.slice(0, 50).join(', ') + (files.length > 50 ? `, ... (${files.length} total)` : '')
      parts.push(`[files already modified in this call: ${shown}]`)
    }
  }
  logs = []
  send({ id, ok: !error, output: clip(parts.join('\n') || '(no output)') })
}

process.on('unhandledRejection', (e) => { logs.push('[unhandled rejection] ' + (e?.stack ?? e)) })
// As in Node's own REPL, a throw from a timer or a callback is reported instead of ending the process
// and every name with it.
process.on('uncaughtException', (e) => { logs.push('[uncaught exception] ' + (e?.stack ?? e)) })
// One cell at a time, in arrival order.
let queue = Promise.resolve()
readline.createInterface({ input: process.stdin }).on('line', (line) => {
  let message
  try { message = JSON.parse(line) } catch { return send({ error: 'not JSON' }) }
  // A shell reply arrives while its cell is still running, so it must not wait in the cell queue.
  if (message.callId !== undefined) { shellReplies.get(message.callId)?.(String(message.output)); shellReplies.delete(message.callId); return }
  queue = queue.then(() => run(message))
}).on('close', () => process.exit(0))
send({ ready: true, version: 2 })
