import assert from 'node:assert/strict'
import test from 'node:test'
import { codexChoice } from '../src/codex-selection.ts'
import { effortLabel, nearestEffort, pickableEfforts } from '../src/util.ts'
import { workflowEffort } from '../shared/workflow-effort.js'

test('persistent is shown after max only when offered and never replaces a fixed level', () => {
  const levels = ['persistent', 'max', 'low', 'medium', 'unknown'].map(value => ({ value }))
  const offered = pickableEfforts(levels).map(entry => entry.value)
  assert.deepEqual(offered, ['low', 'medium', 'max', 'persistent'])
  assert.equal(effortLabel('persistent'), '持続')
  assert.equal(nearestEffort('persistent', offered), 'persistent')
  assert.equal(nearestEffort('persistent', ['low', 'medium', 'max']), 'medium')
  assert.equal(nearestEffort('high', offered), 'medium')
  assert.equal(nearestEffort('low', ['max', 'persistent']), 'max')
  assert.equal(workflowEffort('', ['max', 'persistent']), 'max')
})

test('GP uses the levels of the selected account model', () => {
  const model = { id: 'gpt-6.3-astra', efforts: ['medium', 'max'], defaultEffort: 'medium' }
  assert.equal(codexChoice([model], model.id, 'persistent').effort, 'medium')
  model.efforts.push('persistent')
  assert.equal(codexChoice([model], model.id, 'persistent').effort, 'persistent')
})
