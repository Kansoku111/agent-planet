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
import { fileURLToPath } from 'node:url'
import util from 'node:util'
import { createHash } from 'node:crypto'
import { transform } from './transform.js'
import { sh as localSh, read, write, edit, find, grep, view, editLines, setNoteSink, nearestPaths, usesCrlf } from './files.js'
import { cellChanges } from './changes.js'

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
  const dir = path.resolve(cwd ?? process.cwd())
  const trace = traceShell(command, dir)
  shellReplies.set(callId, (reply) => {
    const out = String(reply.output)
    if (trace && Number.isInteger(reply.exitCode)) {
      trace.item.exit = reply.exitCode
      if (trace.target && out.includes(trace.target)) trace.item.target = trace.target
    }
    resolve(out)
  })
  const escalation = {
    ...(sandbox_permissions !== undefined ? { sandbox_permissions } : {}),
    ...(justification !== undefined ? { justification } : {}),
  }
  send({ call: 'sh', callId, command: String(command), timeout, cwd: dir, ...escalation })
})
const rawSh = process.env.PTC_ENGINE_SHELL_HOST === '1' ? hostSh : localSh
// A local 35B model given find/grep/view in the description still searched and read through
// PowerShell (Get-ChildItem -Recurse | Select-String, Get-Content): 37 of 96 calls, and the padded
// tables filled 186k tokens in 8 minutes (2026-12-07). Saying so beside the output of such a command,
// where the model is looking, informs without prescribing; a few times per engine is enough.
// Only commands that search or dump files; cat/type count only as the command itself (rg --type,
// git commit -m "type ..." are not searches). The note goes to the call's output, not into the value sh
// returns, so JSON.parse(await sh(...)) and line splitting see only the command's output.
// Select-String or findstr after a pipe filters the output of another command (npm test | Select-String fail),
// so only a command that starts with one counts as a search.
const SEARCHING = /\b(Get-ChildItem|gci)\b[^|;]*-Recurse|(^|[;&(]\s*)(Select-String|sls|findstr)\b|\bgrep\s+-\w*r|\b(ls|dir)\b[^|;]*(-R\b|\/s\b)|(^|[;|&(]\s*)find\s+\.|\bGet-Content\b|(^|[;|&(]\s*)(cat|type)\s+[^-\s]/i
let hintsLeft = 3
const sh = async (command, options) => {
  const out = await rawSh(command, options)
  const hint = 'find(glob, {path}) and grep(pattern, {path, glob}) search files from JavaScript and return arrays; view(file, from, count) shows numbered lines that editLines can replace'
  if (hintsLeft > 0 && cellNotes && !cellNotes.has(hint) && SEARCHING.test(String(command))) {
    hintsLeft--
    cellNotes.add(hint)
  }
  return out
}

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
// How often the running cell called each helper, for the UI (the reply's ops, PROTOCOL.md). Counted
// as each call starts, also when it throws: a native agent would have spent a tool call on it too.
// A helper calls the others through their imports, never through these names, so nothing is counted
// twice. A call that starts after the cell returned (from a timer) is not counted.
let cellOps = null
const countOp = (name) => { if (cellOps) cellOps[name] = (cellOps[name] ?? 0) + 1 }
const counted = (name, fn) => (...args) => { countOp(name); return fn(...args) }
// Record inputs, not a mapping from the displayed text back to files: a cell may transform or
// combine them. One extra slot lets the host signal that a list of three is incomplete.
const workspace = process.cwd()
let cellTrace = null
function indirect(value) {
  return cellTrace && cellTrace.sources.length < 4 && typeof value === 'string' && value.length <= 512 && !cellTrace.code.includes(value)
}
// Reserve in call order, before awaiting: Promise.all may finish out of order, or even in
// another cell. Only completed slots are sent with the reply.
function traceInput(op, file, dir) {
  const absolute = dir ? path.resolve(dir, file) : path.resolve(file)
  const name = path.relative(workspace, absolute).split(path.sep).join('/')
  if (!name || name.length > 120 || path.isAbsolute(name) || name.startsWith('../') || name === '..') return
  if (!dir && cellTrace.code.includes(name)) return
  const item = { op, path: name }
  cellTrace.sources.push(item)
  return item
}
function traceLines(item, from, count, text) {
  if (!item || !text) return
  const start = Number.isSafeInteger(from) && from > 0 && !(item.op === 'read' && Array.isArray(count)) ? from : 1
  // view has a header; read may have a final newline. Don't split a large string into lines.
  let lines = item.op === 'view' || text.endsWith('\n') ? 0 : 1
  for (let i = text.indexOf('\n'); i !== -1; i = text.indexOf('\n', i + 1)) lines++
  if (lines) { item.from = start; item.to = start + lines - 1 }
}
function traceShell(command, dir) {
  if (!indirect(command)) return
  // No shell parsing, options, environment values or arbitrary command lines. An optional
  // target must be a short identifier already in the output, not a new command argument.
  const match = /^(node|bun|python3?) +((?!-)[\w./\\-]+\.(?:[cm]?js|ts|py))(?: +([a-zA-Z][\w-]{0,39}))?$/.exec(command)
  if (!match) return
  const [, op, script, target] = match
  const item = traceInput(op, script, dir)
  if (item) return { item, target }
}
// A cell can read and then write before its first result reaches the model.
// Discover scopes synchronously (including fs.writeFileSync), but leave the
// contents, budget and deduplication to the host. Never scan the project tree.
let checkScope
function scopeCheck({ names, seen, maxBytes }, pending) {
  const root = process.cwd()
  const known = new Set(seen.map(readKey))
  const checked = new Map()
  return (file, writing = false) => {
    const name = fileArg(file)
    if (!name) return
    const relative = path.relative(root, path.dirname(path.resolve(name)))
    if (!relative || relative === '..' || relative.startsWith('..' + path.sep) || path.isAbsolute(relative)) return
    let folder = '', wait = false
    for (const component of relative.split(path.sep)) {
      folder = path.join(folder, component)
      if (!checked.has(folder)) {
        let fresh = false
        try {
          const dir = path.join(root, folder)
          if (!fs.lstatSync(dir).isDirectory()) break
          for (const base of names) {
            const target = path.join(dir, base)
            if (known.has(readKey(target))) continue
            const stat = fs.lstatSync(target, { throwIfNoEntry: false })
            if (stat?.isFile() && stat.size > 0 && stat.size <= maxBytes) {
              pending.add(path.join(folder, base))
              fresh = true
              break
            }
          }
        } catch { break }
        checked.set(folder, fresh)
      }
      if (checked.get(folder)) wait = true
    }
    if (writing && wait) throw new Error('File unchanged. Review the new folder instructions below before retrying this write in another cell.')
  }
}
// The text each file had before the cell's first write to it, for the changes in the reply.
let changes = null
const noteWrite = (file) => { if (cellWrites && typeof file === 'string') cellWrites.add(file) }
const keepBefore = async (file) => { checkScope?.(file, true); await changes?.keep(file) }
const trackedWrite = async (file, text) => { await keepBefore(file); const r = await write(file, text); noteWrite(file); return r }
const trackedEdit = async (file, oldText, newText, opts) => { await keepBefore(file); const r = await edit(file, oldText, newText, opts); noteWrite(file); return r }
// The same unchanged file was read whole three or four times in twelve minutes, each print adding
// 10-18k characters, while the REPL could have kept it (2026-12-07). A whole read of a file that has
// not changed since the last whole read says so in the call's output; it does not refuse.
const lastReads = new Map()
let cellNotes = null
setNoteSink((text) => cellNotes?.add(text))
const readKey = (file) => { const key = path.resolve(file); return process.platform === 'win32' ? key.toLowerCase() : key }
function noteReread(file, text) {
  if (typeof file !== 'string' || !cellNotes) return
  const key = readKey(file), hash = createHash('sha1').update(text).digest('hex'), prev = lastReads.get(key)
  if (prev && prev.hash === hash && prev.cell < cell) cellNotes.add(file + ' has not changed since you read it ' + (cell - prev.cell) + (cell - prev.cell === 1 ? ' call ago' : ' calls ago'))
  lastReads.set(key, { hash, cell })
}
// A read from line 1 with no count is the whole file too; Array.map passes (file, index, array).
const wholeRead = (from, count) => Array.isArray(count) || (count === undefined && !(Number.isInteger(from) && from > 1))
const trackedRead = async (file, from, count) => {
  const trace = indirect(file) && traceInput('read', file)
  const text = await read(file, from, count)
  checkScope?.(file)
  traceLines(trace, from, count, text)
  if (wholeRead(from, count)) noteReread(file, text)
  return text
}
const trackedView = async (file, from, count) => {
  const trace = indirect(file) && traceInput('view', file)
  const shown = await view(file, from, count)
  checkScope?.(file)
  traceLines(trace, from, count, shown)
  if (wholeRead(from, count)) noteReread(file, await read(file))
  return shown
}
const trackedEditLines = async (file, from, to, newText) => { await keepBefore(file); const r = await editLines(file, from, to, newText); noteWrite(file); return r }

// The fs and fs/promises a cell sees, also through require. qwen4 read and wrote files through
// fsp.readFile and fsp.writeFile in 420 and 53 of 547 calls, numbering lines by hand and carrying \r\n
// through replace functions of its own, while view, edit and editLines did both (Q24, 2026-12-08).
// The calls work as before. A read of a source file says what the helpers give, a few times per
// engine; a write that leaves lines ending in \n alone in a \r\n file says so; and the writes show in
// the reply's changes like the helpers' own.
const SOURCE_FILE = /\.(m?[jt]sx?|c[jt]s|md|txt|html?|css|scss|less|py|rs|go|java|kt|cs|cpp|cc|c|h|hpp|sh|ps1|vue|svelte)$/i
let readNotesLeft = 3, endingNotesLeft = 5
const fileArg = (file) => typeof file === 'string' ? file : file instanceof URL ? fileURLToPath(file) : null
// Notes count against their budget only when new to the call: three reads in one Promise.all show one.
function addNote(text) {
  if (!cellNotes || cellNotes.has(text)) return false
  cellNotes.add(text)
  return true
}
function noteFsRead(file, text) {
  checkScope?.(file)
  const name = fileArg(file)
  if (!cellNotes || !name || !SOURCE_FILE.test(name) || readNotesLeft <= 0) return
  const crlf = usesCrlf(String(text))
  if (addNote((crlf ? name + ' has \\r\\n line endings: read(file) gives its text with \\n alone, ' : '') + 'view(file, fromLine, lineCount) gives numbered lines, and edit(file, oldText, newText) and editLines(file, fromLine, toLine, newText) change a file in place, keeping its line endings')) readNotesLeft--
}
function noteEndings(name, crlf, data) {
  if (!crlf || !cellNotes || typeof data !== 'string') return
  const bare = (data.match(/(?<!\r)\n/g) ?? []).length
  if (bare && addNote(name + ' had \\r\\n line endings; the text written ends ' + bare + (bare === 1 ? ' line' : ' lines') + ' with \\n alone (write, edit and editLines keep \\r\\n)')) endingNotesLeft--
}
// Before a write of text: whether the file used \r\n, while notes are left. A large file is not read
// (a 600 MB file made a small write take 3.5 s); Buffers are not looked at.
const ENDINGS_MAX = 8_000_000
const wantsEndings = (name, data) => name && cellNotes && endingNotesLeft > 0 && typeof data === 'string'
async function endingsBefore(name, data) {
  if (!wantsEndings(name, data)) return false
  try { return (await fsp.stat(name)).size <= ENDINGS_MAX && usesCrlf(await fsp.readFile(name, 'utf8')) } catch { return false }
}
function endingsBeforeSync(name, data) {
  if (!wantsEndings(name, data)) return false
  try { return fs.statSync(name).size <= ENDINGS_MAX && usesCrlf(fs.readFileSync(name, 'utf8')) } catch { return false }
}
const cellFsp = {
  ...fsp,
  async readFile(file, options) { countOp('fsRead'); const out = await fsp.readFile(file, options); noteFsRead(file, out); return out },
  async writeFile(file, data, options) {
    countOp('fsWrite')
    const name = fileArg(file), crlf = await endingsBefore(name, data)
    if (name) await keepBefore(name)
    await fsp.writeFile(file, data, options)
    if (name) { noteWrite(name); noteEndings(name, crlf, data) }
  },
}
const cellFs = {
  ...fs,
  promises: cellFsp,
  readFileSync(file, options) { countOp('fsRead'); const out = fs.readFileSync(file, options); noteFsRead(file, out); return out },
  writeFileSync(file, data, options) {
    countOp('fsWrite')
    const name = fileArg(file), crlf = endingsBeforeSync(name, data)
    checkScope?.(file, true)
    if (name) changes?.keep(name, true)
    fs.writeFileSync(file, data, options)
    if (name) { noteWrite(name); noteEndings(name, crlf, data) }
  },
}
const nodeRequire = createRequire(path.join(process.cwd(), 'repl.js'))
const cellRequire = Object.assign((id) => id === 'fs' || id === 'node:fs' ? cellFs : id === 'fs/promises' || id === 'node:fs/promises' ? cellFsp : nodeRequire(id), { resolve: nodeRequire.resolve, cache: nodeRequire.cache, main: nodeRequire.main })

// recall: the host's store of earlier tool results (PROTOCOL.md). Offered only to a cell the host marked
// with recall: true, so that a host without a store keeps every name free, and each function asks the
// host, which answers with text or with a failure (the promise rejects). An image is never sent here:
// the host adds it to the cell's result itself, and recall.image resolves to a line saying so.
let recallOn = false
const recallInt = (name, value, min) => {
  if (!Number.isInteger(value) || value < min) throw new TypeError('recall: ' + name + ' must be an integer of ' + min + ' or more, got ' + show(value))
  return value
}
const recallText = (name, value) => {
  if (typeof value !== 'string') throw new TypeError('recall: ' + name + ' must be a string, got ' + show(value))
  return value
}
const askRecall = (action, fields) => new Promise((resolve, reject) => {
  if (!recallOn) return reject(new Error('recall is not available in this call'))
  const callId = ++shellCalls
  shellReplies.set(callId, (reply) => reply.ok === false ? reject(new Error(String(reply.output))) : resolve(String(reply.output ?? '')))
  send({ call: 'recall', callId, action, ...fields })
})
const recallApi = {
  search: counted('recall', async (query = '', offset = 0) => askRecall('search', { query: recallText('query', query), offset: recallInt('offset', offset, 0) })),
  errors: counted('recall', async (offset = 0) => askRecall('errors', { offset: recallInt('offset', offset, 0) })),
  read: counted('recall', async (id, from = 1, count, offset = 0) => askRecall('read', {
    id: recallText('id', id), from: recallInt('from', from, 1), ...(count !== undefined ? { count: recallInt('count', count, 1) } : {}), offset: recallInt('offset', offset, 0),
  })),
  image: counted('recall', async (id, index = 1) => askRecall('image', { id: recallText('id', id), index: recallInt('index', index, 1) })),
}

const helpers = {
  sh: counted('sh', sh), read: counted('read', trackedRead), write: counted('write', trackedWrite), edit: counted('edit', trackedEdit),
  find: counted('find', find), grep: counted('grep', grep), view: counted('view', trackedView), editLines: counted('editLines', trackedEditLines),
  fs: cellFs, fsp: cellFsp, path, require: cellRequire,
}
Object.assign(globalThis, helpers)
// A cell that declared a helper's name (const view = await fsp.readFile(...), function read(p) {...})
// replaced the helper for every later call: qwen4 did so with view in its 15th call of Q24 and had no
// view after it (2026-12-08). The name is the helper again once the call ends; the cell's own value
// lasted for that call. fs, path and require given again as the modules themselves are no news; any
// other value is (const path = require('path').posix, const fs = require('fs-extra')).
const modules = new Set([fs, fsp, path, nodeRequire])
const sameModule = (value) => modules.has(value) || (value && typeof value === 'object' && modules.has(value.default))
const stuckSaid = new Set()
function restoreHelpers(notes) {
  const taken = [], stuck = []
  for (const [name, value] of Object.entries(helpers)) {
    const mine = globalThis[name]
    if (mine === value) continue
    // A cell can make a name impossible to set again (defineProperty with configurable: false).
    // Said once: such a name stays as the cell left it.
    try { Object.defineProperty(globalThis, name, { value, writable: true, enumerable: true, configurable: true }) } catch { if (!stuckSaid.has(name)) { stuckSaid.add(name); stuck.push(name) } continue }
    if (!sameModule(mine)) taken.push(name)
  }
  if (taken.length) notes.add(taken.join(', ') + (taken.length === 1 ? ' is a helper, so it is' : ' are helpers, so they are') + " the helper again from the next call, also inside functions this call defined; keep this call's value under another name")
  if (stuck.length) notes.add(stuck.join(', ') + ' could not be set back to the helper')
}

let cell = 0
// The most of a cell's unclipped output that is sent beside the clipped one (UTF-8 bytes).
const FULL_OUTPUT_LIMIT = 1024 * 1024
async function run({ id, code, data, recall, instructionWatch }) {
  const pending = new Set()
  if (instructionWatch) checkScope = scopeCheck(instructionWatch, pending)
  // Printed between calls (a timer, a rejection noticed after the call returned): shown with this one.
  const late = logs
  logs = late.length ? ['[printed after the previous call returned:]', ...late, '[this call:]'] : []
  // recall: true is the host saying it keeps earlier results: recall is a helper from this call on, and
  // a clipped output also goes back whole. Without it nothing is added or defined.
  const wantsFull = recall === true
  recallOn = wantsFull
  if (wantsFull && !helpers.recall) { helpers.recall = recallApi; globalThis.recall = recallApi }
  // Text passed beside the code reaches the cell without any JavaScript quoting.
  globalThis.data = data
  const written = new Set()
  cellWrites = written
  const changed = cellChanges()
  changes = changed
  const notes = new Set()
  cellNotes = notes
  const ops = {}
  cellOps = ops
  const inputs = []
  if (wantsFull) cellTrace = { code, sources: inputs }
  let value, error
  try {
    const wrapped = transform(code)
    // The loader option makes import() work inside cells (it failed with ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING).
    value = await vm.runInThisContext(wrapped, { filename: 'cell' + (++cell) + '.js', importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER })
  } catch (e) {
    // The whole message (it can span lines), then only the model's own frames; worker internals are noise.
    error = e instanceof Error ? (e.name || 'Error') + ': ' + e.message + '\n' + String(e.stack ?? '').split('\n').filter((l) => /^\s+at .*cell\d+\.js/.test(l)).join('\n') : 'Error: thrown ' + show(e)
    // Not for a program that could not start (spawn's ENOENT carries the program's name as path).
    if (e?.code === 'ENOENT' && typeof e.path === 'string' && !/^spawn/.test(e.syscall ?? '')) {
      const near = await nearestPaths(e.path).catch(() => [])
      if (near.length) notes.add('did you mean ' + near.join(' or ') + '?')
    }
    // Two failures GPT-6 Luna repeated with the same code (2026-12-12): Python's triple quotes around
    // the old and new text of an edit (6 of its 7 syntax errors), and data.x in a call sent without data.
    if (e?.name === 'SyntaxError' && /'''|"""/.test(code)) notes.add("JavaScript has no ''' or \"\"\" strings: pass multi-line text in the data argument (data.old), or write it between backticks")
    if (data === undefined && e instanceof TypeError && /\bdata\b/.test(code) && /undefined/.test(e.message)) notes.add('this call was sent without a data argument, so data is undefined: send the texts as data beside code')
  } finally {
    restoreHelpers(notes)
    checkScope = null
    cellWrites = null
    changes = null
    cellNotes = null
    cellOps = null
    cellTrace = null
    recallOn = false
  }
  const sources = inputs.filter(s => s.to !== undefined || s.exit !== undefined)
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
  for (const note of notes) parts.push('[note: ' + note + ']')
  logs = []
  // Only for the UI (the host does not give it to the model); a host that does not know the field
  // ignores it. A failure here must not cost the reply.
  const files = await changed.collect().catch(() => [])
  const full = parts.join('\n') || '(no output)'
  // Only for a clipped output, to the host that asked (recall: true); an output that was not clipped is
  // already whole. Never an unbounded line: past the limit the host is told the text is incomplete
  // instead (a string over the limit in characters is over it in bytes).
  let archive = {}
  if (wantsFull && full.length > OUTPUT_LIMIT) {
    archive = full.length <= FULL_OUTPUT_LIMIT && Buffer.byteLength(full, 'utf8') <= FULL_OUTPUT_LIMIT ? { fullOutput: full } : { fullOutputIncomplete: true }
  }
  // ops is always there, {} for a cell that called nothing: a reply without it is one the host could not count.
  const scopes = pending.size ? { instructionFiles: [...pending] } : {}
  send({ id, ok: !error, output: clip(full), ...scopes, ...archive, ...(sources.length ? { sources } : {}), ...(files.length ? { changes: files } : {}), ops })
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
  if (message.callId !== undefined) { shellReplies.get(message.callId)?.(message); shellReplies.delete(message.callId); return }
  // A cell whose run fails past its own catch still gets a reply, and the cells after it still run.
  queue = queue.then(() => run(message)).catch((e) => send({ id: message.id, ok: false, output: 'engine error: ' + (e?.stack ?? e) }))
}).on('close', () => process.exit(0))
send({ ready: true, version: 2 })
