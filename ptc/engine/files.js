// The file and shell helpers a cell sees as globals.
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
  await fsp.writeFile(file, text)
  return 'wrote ' + file + ' (' + text.split('\n').length + ' lines)'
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
  const text = await fsp.readFile(file, 'utf8')
  const crlf = text.includes('\r\n')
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
// arrays a cell can keep and compute with, and print compactly when shown.
const SKIP_DIRS = new Set(['node_modules', '.git', 'dist', 'build', 'coverage', '.cache'])
const posix = (p) => p.split(path.sep).join('/')
function globRegex(glob) {
  let re = '', i = 0
  while (i < glob.length) {
    const c = glob[i]
    if (c === '*' && glob[i + 1] === '*') { i += 2; if (glob[i] === '/') { i++; re += '(?:.*/)?' } else re += '.*'; continue }
    if (c === '*') re += '[^/]*'
    else if (c === '?') re += '[^/]'
    else if (c === '{') { const end = glob.indexOf('}', i); if (end > i) { re += '(?:' + glob.slice(i + 1, end).split(',').map((s) => s.replace(/[.+^$()|[\]\\]/g, '\\$&').replace(/\*/g, '[^/]*')).join('|') + ')'; i = end + 1; continue } re += '\\{' }
    else re += c.replace(/[.+^$()|[\]\\]/g, '\\$&')
    i++
  }
  return new RegExp('^' + re + '$', process.platform === 'win32' ? 'i' : '')
}
// A pattern without a slash matches the file name at any depth, as rg -g does.
function globTest(glob) {
  if (!glob) return () => true
  const globs = Array.isArray(glob) ? glob : [glob]
  const tests = globs.map((g) => { const re = globRegex(posix(g)); return g.includes('/') ? (rel) => re.test(rel) : (rel) => re.test(rel.slice(rel.lastIndexOf('/') + 1)) })
  return (rel) => tests.some((t) => t(rel))
}
// grep('x') with no path walked a team folder of frozen work copies and model files for 600 s, and the
// timeout restarted the REPL with every variable lost (2026-12-07). A search now stops at a budget and
// returns what it found with a note, so the call ends and the names stay.
const BUDGET_MS = Number(process.env.PTC_ENGINE_SEARCH_MS ?? 20_000), BUDGET_FILES = 50_000
const SKIP_EXT = /\.(gguf|safetensors|bin|pt|onnx|zip|7z|tar|gz|exe|dll|pdb|so|dylib|png|jpe?g|gif|webp|ico|mp3|mp4|wav|woff2?|ttf|pdf|lock)$/i
async function walk(start, all, out, budget) {
  if (budget.stopped || Date.now() > budget.deadline || out.length >= BUDGET_FILES) { budget.stopped = true; return }
  let entries
  try { entries = await fsp.readdir(start, { withFileTypes: true }) } catch { return }
  for (const e of entries) {
    // Junctions and symlinks are not followed (a work copy's node_modules is a junction).
    if (e.isSymbolicLink()) continue
    const full = path.join(start, e.name)
    if (e.isDirectory()) { if (all || !SKIP_DIRS.has(e.name)) await walk(full, all, out, budget) } else if (e.isFile()) out.push(full)
    if (budget.stopped) return
  }
}
const printable = (list, render) => Object.defineProperty(list, util.inspect.custom, { value: () => render(list) })
async function filesUnder(where, glob, all, budget = { deadline: Date.now() + BUDGET_MS }) {
  const roots = Array.isArray(where) ? where : [where ?? '.']
  const test = globTest(glob), found = []
  for (const root of roots) {
    const stat = await fsp.stat(root).catch(() => null)
    if (!stat) throw new Error('no such file or folder: ' + root)
    const files = []
    if (stat.isFile()) files.push(root); else await walk(root, all, files, budget)
    for (const f of files) { const rel = posix(path.relative(process.cwd(), f)) || posix(f); if (stat.isFile() || test(posix(path.relative(root, f)))) found.push(rel) }
  }
  const list = [...new Set(found)].sort()
  list.stopped = budget.stopped
  return list
}

// A model listed a whole work copy with find('*') and printed 30k characters (2026-12-07). Past max the
// list stops and the rest is counted per folder, both when shown and when the model joins it itself.
function folderCounts(files, depth = 1) {
  const counts = new Map()
  for (const f of files) { const parts = f.split('/'); const key = parts.length > depth ? parts.slice(0, depth).join('/') + '/' : '(files here)'; counts.set(key, (counts.get(key) ?? 0) + 1) }
  return [...counts].sort((a, b) => b[1] - a[1]).map(([k, n]) => k + ' ' + n).join(', ')
}
const stoppedNote = (budget, what, where) => budget.stopped ? '\n[stopped after ' + Math.round((Date.now() - budget.started) / 1000) + ' s with ' + what + ' so far: ' + path.resolve(Array.isArray(where) ? '.' : where ?? '.') + ' holds too much to search whole; pass path or glob to narrow it]' : ''
function capped(all, max, noun, summary) {
  const shown = all.slice(0, max)
  const rest = all.length - shown.length
  const tail = rest > 0 ? '\n[+' + rest + ' more ' + noun + ' not listed; ' + summary(all) + ']' : ''
  // Arrays keep working as arrays; only their printed forms carry the note.
  Object.defineProperty(shown, 'join', { value: (sep = ',') => Array.prototype.join.call(shown, sep) + tail, configurable: true })
  return { shown, tail }
}

export async function find(glob, { path: where, all = false, max = 150 } = {}) {
  if (glob && typeof glob === 'object' && !Array.isArray(glob)) ({ glob, path: where = where, all = all, max = max } = glob)
  const budget = { started: Date.now(), deadline: Date.now() + BUDGET_MS }
  const files = await filesUnder(where, glob, all, budget)
  const base = where && !Array.isArray(where) ? posix(path.relative(process.cwd(), path.resolve(where))) : ''
  const rel = (f) => base && f.startsWith(base + '/') ? f.slice(base.length + 1) : f
  const { shown, tail } = capped(files, max, 'files', (l) => 'by folder: ' + folderCounts(l.map(rel)))
  shown.total = files.length
  const stop = stoppedNote(budget, files.length + ' files listed', where)
  if (stop) { const j = shown.join; Object.defineProperty(shown, 'join', { value: (sep) => j(sep) + stop }) }
  return printable(shown, (l) => Array.prototype.join.call(l, '\n') + tail + stop + '\n(' + files.length + (files.length === 1 ? ' file)' : ' files)'))
}

export async function grep(pattern, { path: where, glob, ignoreCase = false, context = 0, max = 100, all = false } = {}) {
  const re = pattern instanceof RegExp ? new RegExp(pattern.source, pattern.flags.replace('g', '') + (ignoreCase && !pattern.flags.includes('i') ? 'i' : '')) : new RegExp(String(pattern), ignoreCase ? 'i' : '')
  const matches = []
  let total = 0, filesHit = 0
  const perFile = new Map()
  const budget = { started: Date.now(), deadline: Date.now() + BUDGET_MS }
  let scanned = 0
  for (const file of await filesUnder(where, glob, all, budget)) {
    if (Date.now() > budget.deadline) { budget.stopped = true; break }
    if (SKIP_EXT.test(file)) continue
    const stat = await fsp.stat(file).catch(() => null)
    if (!stat || stat.size > 4_000_000) continue
    scanned++
    const text = await fsp.readFile(file, 'utf8')
    if (text.includes('\u0000')) continue
    const lines = text.replace(/\r\n/g, '\n').split('\n')
    let hit = false
    lines.forEach((l, i) => {
      if (!re.test(l)) return
      total++; hit = true; perFile.set(file, (perFile.get(file) ?? 0) + 1)
      if (matches.length >= max) return
      const m = { file, line: i + 1, text: l.length > 400 ? l.slice(0, 400) + ' …' : l }
      // Joined or concatenated, a match reads as it prints.
      Object.defineProperty(m, 'toString', { value: () => m.file + ':' + m.line + ': ' + m.text })
      if (context > 0) { m.before = lines.slice(Math.max(0, i - context), i); m.after = lines.slice(i + 1, i + 1 + context) }
      matches.push(m)
    })
    if (hit) filesHit++
  }
  matches.total = total
  const stop = stoppedNote(budget, scanned + ' files searched', where)
  const perFileText = () => [...perFile].sort((a, b) => b[1] - a[1]).slice(0, 15).map(([f, n]) => f + ' ' + n).join(', ') + (perFile.size > 15 ? ', ...' : '')
  if (total > matches.length || stop) Object.defineProperty(matches, 'join', { value: (sep = ',') => Array.prototype.join.call(matches, sep) + (total > matches.length ? '\n[+' + (total - matches.length) + ' more matches not listed; per file: ' + perFileText() + ']' : '') + stop })
  return printable(matches, (l) => {
    const rows = []
    for (const m of l) {
      if (context > 0 && rows.length) rows.push('--')
      ;(m.before ?? []).forEach((t, k) => rows.push(m.file + '-' + (m.line - m.before.length + k) + '- ' + t))
      rows.push(m.file + ':' + m.line + ': ' + m.text)
      ;(m.after ?? []).forEach((t, k) => rows.push(m.file + '-' + (m.line + 1 + k) + '- ' + t))
    }
    const more = total > l.length ? '\n[+' + (total - l.length) + ' more matches not listed; per file: ' + perFileText() + ']' : ''
    return (rows.join('\n') || '(no matches)') + more + stop + '\n(' + total + (total === 1 ? ' match' : ' matches') + ' in ' + filesHit + (filesHit === 1 ? ' file)' : ' files)')
  })
}

export async function view(file, from = 1, count) {
  const lines = (await fsp.readFile(file, 'utf8')).replace(/\r\n/g, '\n').split('\n')
  const start = Math.max(1, Number.isInteger(from) ? from : 1)
  const end = Math.min(lines.length, Number.isInteger(count) ? start + count - 1 : lines.length)
  const body = lines.slice(start - 1, end).map((l, k) => (start + k) + ': ' + l).join('\n')
  return file + ' (lines ' + start + '-' + end + ' of ' + lines.length + ')\n' + body
}

export async function editLines(file, from, to, newText) {
  if (typeof file !== 'string') throw new Error(`editLines: file must be a string (got ${typeof file}${dataHint(file)})`)
  if (typeof newText !== 'string') throw new Error(`editLines: newText must be a string (got ${typeof newText}${dataHint(newText)})`)
  const text = await fsp.readFile(file, 'utf8')
  const crlf = text.includes('\r\n')
  const lines = (crlf ? text.replace(/\r\n/g, '\n') : text).split('\n')
  if (!Number.isInteger(from) || !Number.isInteger(to) || from < 1 || to < from - 1 || to > lines.length) throw new Error('editLines: lines ' + from + '-' + to + ' are not in ' + file + ' (' + lines.length + ' lines; toLine = fromLine - 1 inserts before fromLine)')
  const removed = to - from + 1
  const added = newText === '' ? [] : newText.replace(/\r\n/g, '\n').replace(/\n$/, '').split('\n')
  lines.splice(from - 1, removed, ...added)
  const next = lines.join('\n')
  await fsp.writeFile(file, crlf ? next.replace(/\n/g, '\r\n') : next)
  return 'edited ' + file + ': ' + (removed ? 'lines ' + from + '-' + to + ' replaced by ' : 'inserted before line ' + from + ': ') + added.length + ' lines; the file now has ' + lines.length + ' lines'
}
