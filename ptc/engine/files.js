// The file and shell helpers a cell sees as globals.
import { isUtf8 } from 'node:buffer'
import fsp from 'node:fs/promises'
import path from 'node:path'
import { spawn } from 'node:child_process'
import util from 'node:util'
import { killTree } from './proctree.js'

const SHELL = process.env.PTC_ZERO_SHELL ?? (process.platform === 'win32' ? 'C:/Program Files/Git/bin/bash.exe' : '/bin/bash')

export /** Runs a shell command; never throws. Resolves to the combined output, with the exit code when it is not 0. */
function sh(command, { timeout = 300, cwd } = {}) {
  return new Promise((resolve) => {
    const child = spawn(SHELL, ['-c', command], { cwd: cwd ?? process.cwd(), windowsHide: true, env: process.env })
    let out = '', timedOut = false
    child.stdout.on('data', (d) => { out += d }); child.stderr.on('data', (d) => { out += d })
    const timer = setTimeout(() => { timedOut = true; killTree(child.pid) }, timeout * 1000)
    child.on('error', (e) => { clearTimeout(timer); resolve('[spawn failed: ' + e.message + ']') })
    child.on('close', (code) => {
      clearTimeout(timer)
      out = out.replace(/\r\n/g, '\n')
      if (timedOut) out += '\n[timed out after ' + timeout + ' s; process tree ended]'
      else if (code) out += (out.endsWith('\n') || !out ? '' : '\n') + '[exit ' + code + ']'
      resolve(out)
    })
  })
}

// A file counts as \r\n when at least half its line breaks are \r\n: a \n file with one \r\n inside a
// string literal was rewritten whole as \r\n by write, edit and editLines (review of a5cb350).
export function usesCrlf(text) {
  const crlf = text.split('\r\n').length - 1
  return crlf > 0 && crlf * 2 >= text.split('\n').length - 1
}

export async function read(file, from, count) {
  const text = (await fsp.readFile(file, 'utf8')).replace(/\r\n/g, '\n')
  // Array.map passes (file, index, array): its index is not a line number.
  if (Array.isArray(count) || !(Number.isInteger(from) && from >= 1)) return text
  return text.split('\n').slice(from - 1, Number.isInteger(count) ? from - 1 + count : undefined).join('\n')
}
function dataHint(...values) {
  if (!values.some((v) => v === undefined)) return ''
  const d = globalThis.data
  if (d === undefined) return '; data is undefined'
  if (Array.isArray(d)) return `; data is an array of length ${d.length}`
  if (d && typeof d === 'object') {
    const keys = Object.keys(d)
    if (!keys.length) return '; data is an empty object'
    const shown = keys.slice(0, 30).join(', ') + (keys.length > 30 ? `, ... (${keys.length} total)` : '')
    return `; data keys: ${shown}`
  }
  return `; data is ${d === null ? 'null' : typeof d}`
}

export async function write(file, text) {
  if (typeof file !== 'string') throw new Error(`write: file must be a string (got ${typeof file}${dataHint(file)})`)
  if (typeof text !== 'string') throw new Error(`write: text must be a string (got ${typeof text}${dataHint(text)})`)
  await fsp.mkdir(path.dirname(path.resolve(file)), { recursive: true })
  // A file with \r\n line endings keeps them when the new text has \n alone, as read and view give
  // it, the way edit and editLines keep them; a model that wrote read()'s text back turned every line
  // of the file into a change.
  const before = await fsp.readFile(file, 'utf8').catch(() => null)
  const crlf = typeof before === 'string' && usesCrlf(before) && text.includes('\n') && !text.includes('\r\n')
  await fsp.writeFile(file, crlf ? text.replace(/\n/g, '\r\n') : text)
  return 'wrote ' + file + ' (' + text.split('\n').length + ' lines' + (crlf ? ', \\r\\n kept' : '') + ')'
}

// Both edits rewrite the entire file. Decoding invalid bytes as U+FFFD would also corrupt untouched lines.
async function readForEdit(file, operation) {
  const bytes = await fsp.readFile(file)
  if (!isUtf8(bytes)) throw new Error(`${operation}: ${file} is not valid UTF-8; file left unchanged`)
  return bytes.toString('utf8')
}

// Exact match first. Failing that, a unique match of whole lines that differ only in surrounding
// whitespace, as Codex's apply_patch also allows; a miss returns the closest lines with numbers,
// which saves the round trip of reading the file again (most failed rota calls were such misses).
function lineMatch(lines, want, norm) {
  const w = want.map(norm), hits = []
  for (let i = 0; i + w.length <= lines.length; i++) if (w.every((l, k) => norm(lines[i + k]) === l)) hits.push(i)
  return hits
}
function closest(lines, want) {
  const first = want.find((l) => l.trim())?.trim() ?? ''
  let best = -1, score = 0
  const grams = (s) => { const g = new Set(); for (let i = 0; i < s.length - 2; i++) g.add(s.slice(i, i + 3)); return g }
  const target = grams(first)
  lines.forEach((l, i) => { const g = grams(l.trim()); let n = 0; for (const x of g) if (target.has(x)) n++; const s = n / Math.max(1, Math.max(g.size, target.size)); if (s > score) { score = s; best = i } })
  if (best < 0 || score < 0.3) return ''
  const from = Math.max(0, best - 2), to = Math.min(lines.length, best + Math.max(want.length, 1) + 3)
  return lines.slice(from, to).map((l, k) => (from + k + 1) + ': ' + l).join('\n')
}
export async function edit(file, oldText, newText, { all = false } = {}) {
  if (typeof file !== 'string') throw new Error(`edit: file must be a string (got ${typeof file}${dataHint(file)})`)
  if (typeof oldText !== 'string' || typeof newText !== 'string') throw new Error(`edit: oldText and newText must be strings (got ${typeof oldText}, ${typeof newText}${dataHint(oldText, newText)})`)
  // An empty oldText matched blank lines in the whitespace-tolerant pass below and rewrote them.
  if (!oldText) throw new Error('edit: oldText is empty; to add text, include the lines next to where it goes, or use write')
  const text = await readForEdit(file, 'edit')
  const crlf = usesCrlf(text)
  const body = crlf ? text.replace(/\r\n/g, '\n') : text
  oldText = oldText.replace(/\r\n/g, '\n'); newText = newText.replace(/\r\n/g, '\n')
  const save = (next) => fsp.writeFile(file, crlf ? next.replace(/\n/g, '\r\n') : next)
  const count = oldText ? body.split(oldText).length - 1 : 0
  if (count > 1 && !all) throw new Error('edit: text found ' + count + ' times in ' + file + '; pass more context or {all: true}')
  if (count >= 1) {
    await save(all ? body.split(oldText).join(newText) : body.replace(oldText, () => newText))
    return 'edited ' + file + (count > 1 ? ' (' + count + ' places)' : '')
  }
  if (process.env.PTC_ZERO_STRICT_EDIT === '1') throw new Error('edit: text not found in ' + file)
  const lines = body.split('\n')
  const want = oldText.replace(/\n$/, '').split('\n')
  // Whitespace alone would match any blank lines once whitespace is ignored.
  for (const [how, norm] of want.some((l) => l.trim()) ? [['trailing spaces', (l) => l.trimEnd()], ['indentation', (l) => l.trim()]] : []) {
    const hits = lineMatch(lines, want, norm)
    if (hits.length === 1) {
      // Re-indent the new lines by the difference between the file's indentation and the model's.
      const k = Math.max(0, want.findIndex((l) => l.trim()))
      const fileIndent = /^\s*/.exec(lines[hits[0] + k])[0], wantIndent = /^\s*/.exec(want[k])[0]
      // These passes replace whole lines, so an empty newText removes them rather than leaving a blank one.
      const replacement = newText === '' ? [] : newText.replace(/\n$/, '').split('\n').map((l) => !l.trim() ? l : l.startsWith(wantIndent) ? fileIndent + l.slice(wantIndent.length) : fileIndent + l.trimStart())
      lines.splice(hits[0], want.length, ...replacement)
      await save(lines.join('\n'))
      return 'edited ' + file + ' (matched lines ' + (hits[0] + 1) + '-' + (hits[0] + want.length) + ' ignoring ' + how + ')'
    }
    if (hits.length > 1) throw new Error('edit: text found ' + hits.length + ' times in ' + file + ' (ignoring ' + how + '); pass more context')
  }
  const near = closest(lines, want)
  throw new Error('edit: text not found in ' + file + (near ? '; closest lines:\n' + near : ''))
}

// Searching and line-numbered reading. Without them a model navigated with shell listings (PowerShell
// tables) and printed character slices of files, then edited from memory: in a 25-minute run of a
// local 35B model, 139 of 190 calls read files by hand and 13 edits missed (2026-12-07). They return
// plain arrays a cell can keep and compute with; what did not fit (more results, a search cut short)
// is said in the call's output through the note sink, not mixed into the values.
let noteSink = null
export function setNoteSink(fn) { noteSink = fn }
const note = (text) => { noteSink?.(text) }

const SKIP_DIRS = new Set(['node_modules', '.git', 'dist', 'build', 'coverage', '.cache', 'target', '.venv', '__pycache__', '.next', '.turbo'])
// Not read by grep when walking a folder (a file named outright is always read).
const SKIP_EXT = /\.(gguf|safetensors|bin|pt|onnx|zip|7z|tar|gz|exe|dll|pdb|so|dylib|png|jpe?g|gif|webp|ico|mp3|mp4|wav|woff2?|ttf|pdf)$/i
const posix = (p) => p.split(path.sep).join('/').replace(/\\/g, '/')
function globSource(glob) {
  let re = '', i = 0
  while (i < glob.length) {
    const c = glob[i]
    if (c === '*' && glob[i + 1] === '*') { i += 2; if (glob[i] === '/') { i++; re += '(?:.*/)?' } else re += '.*'; continue }
    if (c === '*') re += '[^/]*'
    else if (c === '?') re += '[^/]'
    else if (c === '{') {
      const end = glob.indexOf('}', i)
      if (end > i) { re += '(?:' + glob.slice(i + 1, end).split(',').map(globSource).join('|') + ')'; i = end + 1; continue }
      re += '\\{'
    } else re += c.replace(/[.+^$()|[\]\\]/g, '\\$&')
    i++
  }
  return re
}
const globRegex = (glob) => new RegExp('^' + globSource(glob) + '$', process.platform === 'win32' ? 'i' : '')
// A glob without a slash matches the file name at any depth, as rg -g does; a RegExp is tried on the
// relative path.
function globTest(glob) {
  if (!glob) return () => true
  const globs = Array.isArray(glob) ? glob : [glob]
  const tests = globs.map((g) => {
    if (g instanceof RegExp) return (rel) => g.test(rel)
    const p = posix(String(g)), re = globRegex(p)
    return p.includes('/') ? (rel) => re.test(rel) : (rel) => re.test(rel.slice(rel.lastIndexOf('/') + 1))
  })
  return (rel) => tests.some((t) => t(rel))
}
// grep('x') with no path walked a team folder of frozen work copies and model files for 600 s, and the
// cell timeout restarted the REPL with every name lost; later a depth-first walk spent its whole budget
// inside target/ before reaching the sources (2026-12-07). The walk is breadth-first, checks the
// budget at every entry, and yields files as it goes so that grep searches while it walks.
const BUDGET_MS = Number(process.env.PTC_ENGINE_SEARCH_MS ?? 20_000), BUDGET_ENTRIES = 200_000
async function* walkFiles(root, all, budget) {
  const queue = [root]
  while (queue.length) {
    const dir = queue.shift()
    let entries
    try { entries = await fsp.readdir(dir, { withFileTypes: true }) } catch { continue }
    for (const e of entries) {
      if (++budget.entries > BUDGET_ENTRIES || Date.now() > budget.deadline) { budget.stopped = posix(path.relative(process.cwd(), dir)) || '.'; budget.reason = budget.entries > BUDGET_ENTRIES ? BUDGET_ENTRIES + ' entries' : Math.round(BUDGET_MS / 1000) + ' s'; return }
      // Junctions and symlinks are not followed (a work copy's node_modules is a junction).
      if (e.isSymbolicLink()) continue
      const full = path.join(dir, e.name)
      if (e.isDirectory()) { if (all || !SKIP_DIRS.has(e.name)) queue.push(full) } else if (e.isFile()) yield full
    }
  }
}
const newBudget = () => ({ started: Date.now(), deadline: Date.now() + BUDGET_MS, entries: 0, stopped: null, reason: '' })
const rel = (f) => posix(path.relative(process.cwd(), f)) || posix(f)
// path may come as the second argument itself: grep('x', 'src') and find('*.ts', ['a', 'b']).
function options(second) {
  return typeof second === 'string' || Array.isArray(second) ? { path: second } : (second ?? {})
}
async function* candidates(where, glob, all, budget) {
  const roots = Array.isArray(where) ? where : [where ?? '.']
  const test = globTest(glob)
  for (const given of roots) {
    // path: '' is the task folder, as it is for path.resolve.
    const root = given === '' ? '.' : given
    const stat = await fsp.stat(root).catch(() => null)
    // A search in a place that is not there finds nothing and says so; it used to throw. Models
    // search folders they guess ('tests', 'docs', a file named after a card): 21 of GPT-6 Luna's 51
    // failed calls in 803 were such paths, and GPT-6.2 Sol lost calls of five and six steps to one
    // (2026-12-12). The other steps of the call now run.
    if (!stat) {
      const near = await nearestPaths(root).catch(() => [])
      note('no such file or folder: ' + root + (near.length ? '; did you mean ' + near.join(' or ') + '?' : '') + ' (nothing was searched there; paths are relative to ' + process.cwd() + ')')
      continue
    }
    if (stat.isFile()) { yield { file: rel(root), named: true }; continue }
    for await (const f of walkFiles(root, all, budget)) if (test(posix(path.relative(root, f)))) yield { file: rel(f), named: false }
    if (budget.stopped) return
  }
}
function stoppedNote(budget, what) {
  if (!budget.stopped) return
  note('the search stopped after ' + budget.reason + ' inside ' + budget.stopped + '/ with ' + what + ' so far; pass path (a narrower folder) or glob to search less')
}
function folderCounts(files) {
  const counts = new Map()
  for (const f of files) { const i = f.indexOf('/'); const key = i < 0 ? '(top level)' : f.slice(0, i + 1); counts.set(key, (counts.get(key) ?? 0) + 1) }
  const sorted = [...counts].sort((a, b) => b[1] - a[1])
  return sorted.slice(0, 15).map(([k, n]) => k + ' ' + n).join(', ') + (sorted.length > 15 ? ', ...' : '')
}
const printable = (list, render) => Object.defineProperty(list, util.inspect.custom, { value: () => render(list) })
const hidden = (obj, key, value) => Object.defineProperty(obj, key, { value, enumerable: false })

export async function find(glob, second) {
  let opts = options(second)
  if (glob && typeof glob === 'object' && !Array.isArray(glob) && !(glob instanceof RegExp)) { opts = glob; glob = glob.glob }
  const { path: where, all = false, max = 150 } = opts
  // find('src') with no glob: a folder name given where the glob goes.
  if (typeof glob === 'string' && !/[*?{]/.test(glob) && where === undefined) {
    const stat = await fsp.stat(glob).catch(() => null)
    if (stat?.isDirectory()) { note(glob + ' is a folder, so it was listed; find(glob, {path}) lists files matching a glob under a folder'); return find(undefined, { ...opts, path: glob }) }
  }
  const budget = newBudget(), files = []
  for await (const c of candidates(where, glob, all, budget)) files.push(c.file)
  files.sort()
  const shown = files.slice(0, max)
  hidden(shown, 'total', files.length)
  if (files.length > max) note((files.length - max) + ' more files matched than the ' + max + ' returned (.total is ' + files.length + '); by folder: ' + folderCounts(files))
  stoppedNote(budget, files.length + ' files listed')
  return printable(shown, (l) => [...l, '(' + files.length + (files.length === 1 ? ' file)' : ' files)')].join('\n'))
}

// A pattern written as a string loses its backslashes to JavaScript first: grep('applyWill\\(|getTargets\\(')
// arrives as "applyWill(|getTargets(" and does not compile. 59 calls of GPT-6.3 Astra and GPT-6 Luna ended
// so (2026-12-12), each losing the reads that shared the call. Such a pattern is searched with its
// parentheses as plain characters, which is what every one of those calls meant; if that does not
// compile either, as plain text. The note says which, and how to write it.
function searchRegex(pattern, flags) {
  if (pattern instanceof RegExp) return new RegExp(pattern.source, flags)
  const source = String(pattern)
  try { return new RegExp(source, flags) } catch (e) {
    const why = String(e.message).replace(/^Invalid regular expression: \/.*\/[a-z]*: /s, '')
    const how = "in a JavaScript string a backslash must be doubled ('foo\\\\('), or pass a RegExp (/foo\\(/)"
    try {
      const re = new RegExp(source.replace(/\\.|[()]/g, (m) => m.length === 2 ? m : '\\' + m), flags)
      note('the pattern is not a regular expression (' + why + '), so ( and ) were searched as plain characters; ' + how)
      return re
    } catch {
      note('the pattern is not a regular expression (' + why + '), so it was searched as plain text; ' + how)
      return new RegExp(source.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), flags)
    }
  }
}

export async function grep(pattern, second) {
  const { path: where, glob, ignoreCase = false, context = 0, max = 100, all = false } = options(second)
  const flags = (pattern instanceof RegExp ? pattern.flags.replace(/[gy]/g, '') : '') + (ignoreCase && !(pattern instanceof RegExp && pattern.flags.includes('i')) ? 'i' : '')
  const re = searchRegex(pattern, flags)
  const cut = (l) => l.length > 400 ? l.slice(0, 400) + ' …' : l
  const matches = [], perFile = new Map(), budget = newBudget()
  let total = 0, scanned = 0
  for await (const { file, named } of candidates(where, glob, all, budget)) {
    if (!named && SKIP_EXT.test(file)) continue
    const stat = await fsp.stat(file).catch(() => null)
    if (!stat || stat.size > 4_000_000) continue
    const text = await fsp.readFile(file, 'utf8').catch(() => null)
    if (text === null || text.includes('\u0000')) continue
    scanned++
    const lines = text.replace(/\r\n/g, '\n').split('\n')
    lines.forEach((l, i) => {
      if (!re.test(l)) return
      total++; perFile.set(file, (perFile.get(file) ?? 0) + 1)
      if (matches.length >= max) return
      const m = { file, line: i + 1, text: cut(l) }
      // Joined or concatenated, a match reads as it prints.
      hidden(m, 'toString', () => m.file + ':' + m.line + ': ' + m.text)
      if (context > 0) { m.before = lines.slice(Math.max(0, i - context), i).map(cut); m.after = lines.slice(i + 1, i + 1 + context).map(cut) }
      matches.push(m)
    })
    if (Date.now() > budget.deadline) { budget.stopped = budget.stopped ?? (posix(path.dirname(file)) || '.'); budget.reason = budget.reason || Math.round(BUDGET_MS / 1000) + ' s'; break }
  }
  hidden(matches, 'total', total)
  if (total > matches.length) note((total - matches.length) + ' more matches than the ' + max + ' returned (.total is ' + total + '); per file: ' + [...perFile].sort((a, b) => b[1] - a[1]).slice(0, 15).map(([f, n]) => f + ' ' + n).join(', ') + (perFile.size > 15 ? ', ...' : ''))
  stoppedNote(budget, scanned + ' files searched')
  return printable(matches, (l) => {
    const rows = []
    for (const m of l) {
      if (context > 0 && rows.length) rows.push('--')
      ;(m.before ?? []).forEach((t, k) => rows.push(m.file + '-' + (m.line - m.before.length + k) + '- ' + t))
      rows.push(String(m))
      ;(m.after ?? []).forEach((t, k) => rows.push(m.file + '-' + (m.line + 1 + k) + '- ' + t))
    }
    return [...rows, '(' + total + (total === 1 ? ' match' : ' matches') + ' in ' + perFile.size + (perFile.size === 1 ? ' file)' : ' files)')].join('\n')
  })
}

// Lines as a person counts them: a final newline ends the last line rather than starting an empty one.
function splitLines(text) {
  const lines = text.replace(/\r\n/g, '\n').split('\n')
  const endsWithNewline = lines.length > 1 && lines[lines.length - 1] === ''
  if (endsWithNewline) lines.pop()
  return { lines, endsWithNewline }
}

export async function view(file, from = 1, count) {
  const { lines } = splitLines(await fsp.readFile(file, 'utf8'))
  const start = Math.max(1, Number.isInteger(from) ? from : 1)
  const end = Math.min(lines.length, Number.isInteger(count) ? start + Math.max(0, count) - 1 : lines.length)
  if (start > end) return file + ' has ' + lines.length + ' lines; nothing in lines ' + start + (Number.isInteger(count) ? '-' + (start + count - 1) : '+')
  return file + ' (lines ' + start + '-' + end + ' of ' + lines.length + ')\n' + lines.slice(start - 1, end).map((l, k) => (start + k) + ': ' + l).join('\n')
}

export async function editLines(file, from, to, newText) {
  if (typeof file !== 'string') throw new Error(`editLines: file must be a string (got ${typeof file}${dataHint(file)})`)
  if (typeof newText !== 'string') throw new Error(`editLines: newText must be a string (got ${typeof newText}${dataHint(newText)})`)
  const text = await readForEdit(file, 'editLines')
  const crlf = usesCrlf(text)
  const { lines, endsWithNewline } = splitLines(text)
  if (!Number.isInteger(from) || !Number.isInteger(to) || from < 1 || to < from - 1 || to > lines.length) throw new Error('editLines: lines ' + from + '-' + to + ' are not in ' + file + ' (' + lines.length + ' lines; toLine = fromLine - 1 inserts before fromLine, so ' + (lines.length + 1) + ', ' + lines.length + ' appends)')
  const removed = to - from + 1
  const added = newText === '' ? [] : newText.replace(/\r\n/g, '\n').replace(/\n$/, '').split('\n')
  lines.splice(from - 1, removed, ...added)
  const next = lines.join('\n') + (endsWithNewline && lines.length ? '\n' : '')
  await fsp.writeFile(file, crlf ? next.replace(/\n/g, '\r\n') : next)
  return 'edited ' + file + ': ' + (removed ? 'lines ' + from + '-' + to + ' replaced by ' : 'inserted before line ' + from + ': ') + added.length + ' lines; the file now has ' + lines.length + ' lines'
}

// A path that does not exist: the same path with each missing part replaced by the closest name in
// its folder, or else files of the same name near it. Of 22 missing paths in qwen4's PTC runs, 8 typed
// 作業场 for 作業場 and most of the rest guessed a file's folder (2026-12-08).
function distance(a, b) {
  if (Math.abs(a.length - b.length) > 2) return 3
  let row = Array.from({ length: b.length + 1 }, (_, j) => j)
  for (let i = 1; i <= a.length; i++) {
    const next = [i]
    for (let j = 1; j <= b.length; j++) next[j] = Math.min(row[j] + 1, next[j - 1] + 1, row[j - 1] + (a[i - 1] === b[j - 1] ? 0 : 1))
    row = next
  }
  return row[b.length]
}
const exists = (p) => fsp.stat(p).then(() => true, () => false)
export async function nearestPaths(missing, limit = 3) {
  const abs = path.resolve(String(missing))
  const { root } = path.parse(abs)
  const parts = abs.slice(root.length).split(/[\\/]+/).filter(Boolean)
  let dir = root, at = 0, fixed = false
  for (; at < parts.length; at++) {
    const next = path.join(dir, parts[at])
    if (await exists(next)) { dir = next; continue }
    const names = await fsp.readdir(dir).catch(() => [])
    const want = parts[at].toLowerCase(), allowed = want.length > 5 ? 2 : 1
    let best = null, score = allowed + 1
    // v1.md is not a typo of v2.md: names that differ only in their numbers are other files.
    const numbers = (s) => s.replace(/\d+/g, '#')
    for (const name of names) {
      const lower = name.toLowerCase()
      if (/\d/.test(want) && numbers(lower) === numbers(want)) continue
      const d = distance(lower, want)
      if (d < score) { score = d; best = name }
    }
    if (best === null) break
    dir = path.join(dir, best); fixed = true
  }
  if (at === parts.length) return fixed ? [rel(dir)] : []
  // A file name (with an extension) under the deepest folder that exists, then up to two folders
  // above it, but not past the task folder, a project's root (package.json, .git) or a folder less
  // than two levels deep, so that a guess comes from the same project.
  const name = parts[parts.length - 1]
  if (!/\.\w+$/.test(name)) return []
  const depth = (p) => p.slice(path.parse(p).root.length).split(/[\\/]+/).filter(Boolean).length
  const key = (p) => process.platform === 'win32' ? p.toLowerCase() : p
  const cwd = key(process.cwd())
  const inTask = (p) => { const r = path.relative(cwd, key(p)); return !r.startsWith('..') && !path.isAbsolute(r) }
  const budget = { deadline: Date.now() + 3000, entries: 0, stopped: null, reason: '' }
  const found = []
  for (let up = 0, base = dir; up <= 2 && (depth(base) >= 2 || inTask(base)); up++, base = path.dirname(base)) {
    for await (const f of walkFiles(base, false, budget)) {
      if (path.basename(f).toLowerCase() === name.toLowerCase()) { found.push(rel(f)); if (found.length >= limit) break }
    }
    if (found.length || budget.stopped) break
    if (key(base) === cwd || await exists(path.join(base, 'package.json')) || await exists(path.join(base, '.git'))) break
  }
  return found
}
