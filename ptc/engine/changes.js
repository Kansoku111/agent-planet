// What a cell changed through write, edit, editLines and the fs write calls, for the host's UI (the
// +N −M of an edit and its diff). A file's text is kept at the cell's first write to it and compared
// with the disk when the cell ends; only the diff goes out, so a file of thousands of lines costs a
// read before and after, not two copies over the pipe. sh is not followed.
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import path from 'node:path'

const CONTEXT = 3
// A file past this is not kept (a log written by write); its change is not reported.
const MAX_BYTES = 8_000_000
const MAX_FILES = 500
// The diff text is cut past these, as the write tool's row shows 400 lines; the counts stay exact.
const FILE_LINES = 400
const FILE_CHARS = 40_000
const CELL_CHARS = 100_000
// Past these the Myers search stops and the differing middle shows as replaced: comparing two
// unrelated large texts is quadratic, and the cell's reply waits for it.
const MAX_EDITS = 1000
const SEARCH_MS = 200

const keyOf = (full) => process.platform === 'win32' ? full.toLowerCase() : full

/** The texts a cell's writes start from: `keep` before each write, `collect` when the cell ends. */
export function cellChanges() {
  const kept = new Map()
  return {
    // Awaited before the write, so that the text kept is the one the write replaces; sync, for
    // fs.writeFileSync, reads it at once.
    keep(file, sync = false) {
      if (typeof file !== 'string') return
      const full = path.resolve(file)
      const key = keyOf(full)
      if (!kept.has(key)) {
        if (kept.size >= MAX_FILES) return
        kept.set(key, { path: full, before: sync ? Promise.resolve(readKeptSync(full)) : readKept(full) })
      }
      return kept.get(key).before
    },
    async collect() {
      const changes = []
      let budget = CELL_CHARS
      for (const { path: full, before: pending } of kept.values()) {
        const before = await pending
        if (before === undefined) continue
        const after = await readKept(full)
        if (after === undefined || after === before) continue
        const change = describe(full, before, after, budget)
        if (!change) continue
        budget -= change.diff.length
        changes.push(change)
      }
      return changes
    },
  }
}

// A NUL marks a binary file (an image written through fs.writeFileSync), which has no lines to show.
const text = (content) => content.includes('\u0000') ? undefined : content
/** The text, null when there is no file, undefined when it cannot be kept. */
async function readKept(full) {
  try {
    const stat = await fsp.stat(full)
    if (!stat.isFile() || stat.size > MAX_BYTES) return undefined
    return text(await fsp.readFile(full, 'utf8'))
  } catch (e) {
    return e?.code === 'ENOENT' ? null : undefined
  }
}
function readKeptSync(full) {
  try {
    const stat = fs.statSync(full)
    if (!stat.isFile() || stat.size > MAX_BYTES) return undefined
    return text(fs.readFileSync(full, 'utf8'))
  } catch (e) {
    return e?.code === 'ENOENT' ? null : undefined
  }
}

// Lines as a person counts them: a final newline ends the last line rather than starting another.
function lines(text) {
  if (!text) return []
  const all = text.replace(/\r\n/g, '\n').split('\n')
  if (all.at(-1) === '') all.pop()
  return all
}

function describe(full, before, after, budget) {
  const a = lines(before ?? ''), b = lines(after ?? '')
  const blocks = changedBlocks(a, b)
  let added = 0, removed = 0
  for (const block of blocks) { added += block.b1 - block.b0; removed += block.a1 - block.a0 }
  if (!added && !removed) return null
  const { text, truncated } = unified(a, b, blocks, Math.max(0, Math.min(FILE_CHARS, budget)))
  return { path: full, diff: text, added, removed, ...(before === null ? { created: true } : {}), ...(truncated ? { truncated: true } : {}) }
}

/** The changed runs, in order: a[a0, a1) became b[b0, b1). */
export function changedBlocks(a, b) {
  let start = 0
  while (start < a.length && start < b.length && a[start] === b[start]) start++
  let endA = a.length, endB = b.length
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) { endA--; endB-- }
  if (start === endA && start === endB) return []
  const middle = myers(a, start, endA, b, start, endB)
  return middle ?? [{ a0: start, a1: endA, b0: start, b1: endB }]
}

// Myers' O((N+M)D) search with its path kept (Coglan's formulation), on a[a0, a1) and b[b0, b1),
// which differ at both ends. Null when it would take more than MAX_EDITS edits or SEARCH_MS.
function myers(a, a0, a1, b, b0, b1) {
  const n = a1 - a0, m = b1 - b0, max = n + m, off = max + 1
  const v = new Int32Array(2 * max + 3)
  const trace = []
  const deadline = Date.now() + SEARCH_MS
  let found = -1
  search: for (let d = 0; d <= Math.min(max, MAX_EDITS); d++) {
    if (Date.now() > deadline) return null
    // v as it was before this round, for the moves back; k ranges over [-d, d].
    trace.push(v.slice(off - d, off + d + 1))
    for (let k = -d; k <= d; k += 2) {
      let x = k === -d || (k !== d && v[off + k - 1] < v[off + k + 1]) ? v[off + k + 1] : v[off + k - 1] + 1
      let y = x - k
      while (x < n && y < m && a[a0 + x] === b[b0 + y]) { x++; y++ }
      v[off + k] = x
      if (x >= n && y >= m) { found = d; break search }
    }
  }
  if (found < 0) return null
  // Back from the end, one edit per round; the diagonal between edits is unchanged lines.
  const edits = []
  let x = n, y = m
  for (let d = found; d > 0; d--) {
    const prev = trace[d], k = x - y
    const at = (kk) => prev[kk + d]
    const prevK = k === -d || (k !== d && at(k - 1) < at(k + 1)) ? k + 1 : k - 1
    const prevX = at(prevK), prevY = prevX - prevK
    while (x > prevX && y > prevY) { x--; y-- }
    edits.push(x === prevX ? { del: false, i: prevY } : { del: true, i: prevX })
    x = prevX; y = prevY
  }
  edits.reverse()
  // Consecutive edits with no unchanged line between them make one block.
  const blocks = []
  x = 0; y = 0
  for (const edit of edits) {
    // Unchanged lines up to this edit.
    const skip = edit.del ? edit.i - x : edit.i - y
    x += skip; y += skip
    let last = blocks.at(-1)
    if (!last || last.a1 !== a0 + x || last.b1 !== b0 + y) { last = { a0: a0 + x, a1: a0 + x, b0: b0 + y, b1: b0 + y }; blocks.push(last) }
    if (edit.del) { x++; last.a1++ } else { y++; last.b1++ }
  }
  return blocks
}

/** A unified diff of the blocks (hunks with CONTEXT lines around them), cut past the limits. */
function unified(a, b, blocks, limit) {
  const out = []
  let chars = 0, shown = 0, truncated = false
  const push = (line) => {
    if (truncated || shown >= FILE_LINES || chars + line.length + 1 > limit) { truncated = true; return false }
    out.push(line); chars += line.length + 1; shown++
    return true
  }
  for (let i = 0; i < blocks.length && !truncated;) {
    // Blocks whose unchanged lines between them fit in two contexts share a hunk.
    let j = i
    while (j + 1 < blocks.length && blocks[j + 1].a0 - blocks[j].a1 <= 2 * CONTEXT) j++
    const startA = Math.max(0, blocks[i].a0 - CONTEXT), endA = Math.min(a.length, blocks[j].a1 + CONTEXT)
    const startB = blocks[i].b0 - (blocks[i].a0 - startA), endB = blocks[j].b1 + (endA - blocks[j].a1)
    const range = (start, end) => (end - start === 0 ? start : start + 1) + ',' + (end - start)
    if (!push('@@ -' + range(startA, endA) + ' +' + range(startB, endB) + ' @@')) break
    let at = startA
    for (let k = i; k <= j; k++) {
      const block = blocks[k]
      for (; at < block.a0; at++) push(' ' + a[at])
      for (let l = block.a0; l < block.a1; l++) push('-' + a[l])
      for (let l = block.b0; l < block.b1; l++) push('+' + b[l])
      at = block.a1
    }
    for (; at < endA; at++) push(' ' + a[at])
    i = j + 1
  }
  return { text: out.join('\n'), truncated }
}
