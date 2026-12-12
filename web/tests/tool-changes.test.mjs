// The +N −M and per-file diffs of web/src/util.ts for a PTC js cell (its item's `changes`, from
// ptc/engine/changes.js through crates/ad-ptc), run by Node, which strips the types.
import assert from 'node:assert/strict'
import test from 'node:test'
import { fileChanges, ptcOps, summarizeTool } from '../src/util.ts'

const workspace = 'F:\\w'
// As the engine sends them: absolute paths, the diff cut to its hunks, exact counts.
const changes = [
  {
    path: 'F:\\w\\src\\a.ts',
    diff: [
      '@@ -1,4 +1,4 @@', ' one', '-two', '+TWO', ' three', ' four',
      '@@ -20,7 +20,6 @@', ' l20', ' l21', ' l22', '-l23', '-l24', '+l23-24', ' l25', ' l26', ' l27',
    ].join('\n'),
    added: 2,
    removed: 3,
  },
  { path: 'F:\\w\\notes.md', diff: '@@ -0,0 +1,2 @@\n+# Notes\n+x', added: 500, removed: 0, created: true, truncated: true },
]
const js = (extra) => ({ type: 'tool', id: 'c1', name: 'js', kind: 'other', status: 'completed', input: { code: "await edit('src/a.ts', data.old, data.new)" }, output: 'edited src/a.ts', ...extra })

test('a js call that changed files counts their lines and shows a diff per file', () => {
  const summary = summarizeTool(js({ changes }), workspace)
  assert.equal(summary.verb, 'JavaScript')
  assert.deepEqual([summary.added, summary.removed], [502, 3])
  assert.deepEqual(summary.files.map((file) => file.path), ['src/a.ts', 'notes.md'])
  const sign = { add: '+', del: '-', ctx: ' ', gap: '⋯' }
  const shown = (lines) => lines.map((line) => sign[line.type] + line.text)
  // The first hunk starts at the top, so nothing is above it; the next one follows a gap.
  assert.deepEqual(shown(summary.files[0].lines), [' one', '-two', '+TWO', ' three', ' four', '⋯', ' l20', ' l21', ' l22', '-l23', '-l24', '+l23-24', ' l25', ' l26', ' l27'])
  // A cut diff ends with a gap; its counts are the file's.
  assert.deepEqual(shown(summary.files[1].lines), ['+# Notes', '+x', '⋯'])
  // The code and what it printed stay in the detail.
  assert.equal(summary.detail.kind, 'code')
  assert.match(summary.detail.text, /^await edit\('src\/a\.ts'/)
})

test('a js call without changes, as older sessions recorded every call, shows as before', () => {
  const summary = summarizeTool(js({}), workspace)
  assert.equal(summary.added, undefined)
  assert.equal(summary.removed, undefined)
  assert.equal(summary.files, undefined)
  assert.equal(summary.detail.kind, 'code')
})

test("the turn's file list adds up js changes with the other edits, also from a js call that threw afterwards", () => {
  const turn = {
    id: 't', status: 'done', startedAt: 1, user: { text: 'x' },
    items: [
      js({ changes }),
      js({ id: 'c2', status: 'failed', changes: [{ path: 'F:\\w\\src\\a.ts', diff: '@@ -9 +9 @@\n-x\n+y', added: 1, removed: 1 }] }),
      js({ id: 'c3' }),
      { type: 'tool', id: 'e1', name: 'edit', kind: 'edit', status: 'completed', input: { file_path: 'F:\\w\\b.ts', old_string: 'a', new_string: 'b\nc' } },
    ],
  }
  assert.deepEqual(fileChanges(turn, workspace), [
    { path: 'src/a.ts', added: 3, removed: 4, created: false },
    { path: 'notes.md', added: 500, removed: 0, created: true },
    { path: 'b.ts', added: 2, removed: 1, created: false },
  ])
})

test('a js call shows how many helper calls it made, most used first in its detail', () => {
  const summary = summarizeTool(js({ ops: { sh: 1, edit: 17, fsRead: 2, view: 0 } }), workspace)
  assert.equal(summary.calls, 20)
  assert.match(summary.detail.text, /\n\/\/ edit 17 · readFile 2 · sh 1\n/)
  // One call or none is no batch; a call saved without the count shows none.
  assert.equal(summarizeTool(js({ ops: { view: 1 } }), workspace).calls, undefined)
  assert.equal(summarizeTool(js({ ops: {} }), workspace).calls, undefined)
  assert.equal(summarizeTool(js({}), workspace).calls, undefined)
  assert.equal(ptcOps(null), null)
})
