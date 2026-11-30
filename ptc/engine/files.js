// The file and shell helpers a cell sees as globals.
import fsp from 'node:fs/promises'
import path from 'node:path'
import { spawn } from 'node:child_process'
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
  // read is often passed straight to Array.map, which adds (index, array): only real line numbers count.
  if (!(Number.isInteger(from) && from >= 1)) return text
  return text.split('\n').slice(from - 1, Number.isInteger(count) ? from - 1 + count : undefined).join('\n')
}
export async function write(file, text) { await fsp.mkdir(path.dirname(path.resolve(file)), { recursive: true }); await fsp.writeFile(file, text); return 'wrote ' + file + ' (' + text.split('\n').length + ' lines)' }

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
  if (typeof oldText !== 'string' || typeof newText !== 'string') throw new Error('edit: oldText and newText must be strings')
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

