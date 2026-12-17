import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { pruneTarget } from '../../scripts/prune-target.mjs'

const DAY = 24 * 60 * 60 * 1000
const GB = 1024 ** 3
const KB = 1024

function scratch(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'ad-prune-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  return root
}

/** A folder cargo wrote: CACHEDIR.TAG and a file of `bytes`, last written `daysAgo` days ago. */
function slot(dir, bytes, daysAgo) {
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(path.join(dir, 'CACHEDIR.TAG'), 'Signature: 8a477f597d28d172789f06886806bc55\n')
  fs.writeFileSync(path.join(dir, 'blob.bin'), Buffer.alloc(bytes))
  const when = new Date(Date.now() - daysAgo * DAY)
  for (const file of [path.join(dir, 'CACHEDIR.TAG'), path.join(dir, 'blob.bin'), dir]) fs.utimesSync(file, when, when)
}

const names = (target) => fs.readdirSync(target).sort()

test('over the total cap, the least recently written slots go first and the current one stays', (t) => {
  const root = scratch(t)
  const target = path.join(root, 'target')
  // release, tmp, links and folders without CACHEDIR.TAG are large but are not counted.
  slot(path.join(target, 'release'), 4 * 1024 * KB, 30)
  slot(path.join(target, 'tmp'), 4 * 1024 * KB, 30)
  const outside = path.join(root, 'outside')
  slot(outside, 4 * 1024 * KB, 0.1)
  fs.symlinkSync(outside, path.join(target, 'w9'), process.platform === 'win32' ? 'junction' : 'dir')
  const misc = path.join(target, 'notes')
  fs.mkdirSync(misc)
  fs.writeFileSync(path.join(misc, 'big.bin'), Buffer.alloc(4 * 1024 * KB))
  const old = new Date(Date.now() - DAY)
  fs.utimesSync(misc, old, old)

  slot(path.join(target, 'w1'), 300 * KB, 20) // this build's slot: the oldest, still never removed
  slot(path.join(target, 'w2'), 300 * KB, 10) // the oldest slot that may go
  slot(path.join(target, 'w3'), 300 * KB, 1)
  slot(path.join(target, 'w4'), 300 * KB, 0.5)

  // Three slots and a little fit: removing w2 alone brings the total under the cap.
  const cap = (3 * 300 * KB + 100 * KB) / GB
  const lines = pruneTarget(root, 'target/w1', { totalCapGb: cap })
  assert.equal(lines.length, 1, lines.join('\n'))
  assert.match(lines[0], /^removed target\/w2 \(/)
  assert.deepEqual(names(target), ['notes', 'release', 'tmp', 'w1', 'w3', 'w4', 'w9'])
  assert.ok(fs.lstatSync(path.join(target, 'w9')).isSymbolicLink())
  assert.ok(fs.existsSync(path.join(outside, 'blob.bin')))
})

test('over the total cap, slots go oldest first until only the current one is left', (t) => {
  const root = scratch(t)
  const target = path.join(root, 'target')
  slot(path.join(target, 'release'), 4 * 1024 * KB, 0.1)
  slot(path.join(target, 'w1'), 300 * KB, 0.2) // current
  slot(path.join(target, 'w2'), 300 * KB, 10)
  slot(path.join(target, 'w3'), 300 * KB, 5)
  slot(path.join(target, 'w4'), 300 * KB, 1)

  // Even the current slot alone is over this cap: everything removable goes, and the rest is told.
  const cap = (100 * KB) / GB
  const lines = pruneTarget(root, 'target/w1', { totalCapGb: cap })
  assert.equal(lines.length, 4, lines.join('\n'))
  const removed = lines.filter((line) => line.startsWith('removed '))
  assert.deepEqual(removed.map((line) => line.split(' ')[1]), ['target/w2', 'target/w3', 'target/w4'])
  assert.match(lines[3], /^target\/ keeps .*nothing more to remove$/)
  assert.deepEqual(names(target), ['release', 'w1'])
})

test('the idle rule is unchanged: slots idle for five days or more go, recent ones stay', (t) => {
  const root = scratch(t)
  const target = path.join(root, 'target')
  slot(path.join(target, 'release'), KB, 30)
  slot(path.join(target, 'tmp'), KB, 30)
  slot(path.join(target, 'old'), KB, 6)
  slot(path.join(target, 'fresh'), KB, 1)
  slot(path.join(target, 'debug'), KB, 10)
  // No CACHEDIR.TAG and not named debug: not something cargo wrote, so left alone.
  const other = path.join(target, 'other')
  fs.mkdirSync(other)
  fs.writeFileSync(path.join(other, 'x.txt'), 'x')
  const old = new Date(Date.now() - 30 * DAY)
  fs.utimesSync(other, old, old)

  const lines = pruneTarget(root, 'target/w1').sort()
  assert.deepEqual(lines, [
    'removed target/debug (0 GB, unused for 10 days)',
    'removed target/old (0 GB, unused for 6 days)',
  ])
  assert.deepEqual(names(target), ['fresh', 'other', 'release', 'tmp'])
})

test('nothing to do when the folders under target/ fit', (t) => {
  const root = scratch(t)
  const target = path.join(root, 'target')
  slot(path.join(target, 'w1'), 300 * KB, 0.1)
  slot(path.join(target, 'w2'), 300 * KB, 0.2)
  assert.deepEqual(pruneTarget(root, 'target/w1', { totalCapGb: (1 * KB * KB) / GB }), [])
  assert.deepEqual(names(target), ['w1', 'w2'])
})

test('over the total cap, a slot written in the last two hours stays: another agent may be building in it', (t) => {
  const root = scratch(t)
  const target = path.join(root, 'target')
  slot(path.join(target, 'w1'), 300 * KB, 0.2) // current
  slot(path.join(target, 'w2'), 300 * KB, 0.05) // about an hour ago
  slot(path.join(target, 'w3'), 300 * KB, 1)

  const lines = pruneTarget(root, 'target/w1', { totalCapGb: (100 * KB) / GB })
  assert.equal(lines.length, 2, lines.join('\n'))
  assert.match(lines[0], /^removed target\/w3 \(/)
  assert.match(lines[1], /^target\/ keeps .*nothing more to remove$/)
  assert.deepEqual(names(target), ['w1', 'w2'])
})
