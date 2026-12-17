import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import path from 'node:path'
import test from 'node:test'
import { SLOTS, targetSlot } from '../../scripts/target-slot.mjs'

const script = path.join(import.meta.dirname, '..', '..', 'scripts', 'target-slot.mjs')

test('a name always gets the same slot among target/w1..target/w4', () => {
  for (const name of ['target対策', 'ad-server', 'alice', 'bob', 'x', '統合担当']) {
    const slot = targetSlot(name)
    assert.match(slot, /^target\/w[1-4]$/)
    assert.equal(targetSlot(name), slot)
    assert.equal(targetSlot(` ${name} `), slot)
  }
})

test('names spread over all four slots', () => {
  const names = Array.from({ length: 40 }, (_, index) => `worker-${index}`)
  const used = new Set(names.map((name) => targetSlot(name)))
  assert.deepEqual([...used].sort(), SLOTS.map((slot) => `target/${slot}`))
})

test('the command prints the slot on one line, and asks for a name without one', () => {
  const ok = spawnSync(process.execPath, [script, 'alice'], { encoding: 'utf8' })
  assert.equal(ok.status, 0)
  assert.equal(ok.stdout, `${targetSlot('alice')}\n`)
  assert.match(ok.stdout, /^target\/w[1-4]\n$/)

  const usage = spawnSync(process.execPath, [script], { encoding: 'utf8' })
  assert.equal(usage.status, 1)
  assert.equal(usage.stdout, '')
  assert.match(usage.stderr, /usage: node scripts\/target-slot\.mjs <name>/)

  const blank = spawnSync(process.execPath, [script, '  '], { encoding: 'utf8' })
  assert.equal(blank.status, 1)
})
