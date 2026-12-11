import assert from 'node:assert/strict'
import test from 'node:test'
import { recentRows } from '../src/task-rows.ts'

const row = (id, updatedAt, working = false) => ({ id, updatedAt, working })
const ids = (rows) => rows.map((entry) => entry.id)

test('working tasks come first, then finished ones, each newest first, three at most', () => {
  const rows = [row('old-done', 1), row('new-done', 9), row('old-run', 2, true), row('mid-done', 5), row('new-run', 8, true)]
  assert.deepEqual(ids(recentRows(rows, (entry) => entry.working)), ['new-run', 'old-run', 'new-done'])
})

test('with nothing working it is simply the newest', () => {
  const rows = [row('a', 1), row('b', 3), row('c', 2), row('d', 4)]
  assert.deepEqual(ids(recentRows(rows, () => false)), ['d', 'b', 'c'])
  assert.deepEqual(ids(recentRows([], () => false)), [])
})
