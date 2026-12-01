// The AGY model helpers of web/src/model-selection.ts (run by Node, which strips the types).
import assert from 'node:assert/strict'
import test from 'node:test'
import { agyFamilies, agyJoin, agyModels, agySplit } from '../src/model-selection.ts'

// `agy models` as the server lists it: one entry per level, in AGY's order.
const listed = [
  { id: 'gemini-4-neon-high', name: 'Gemini 4 Neon (High)' },
  { id: 'gemini-4-neon-xhigh', name: 'Gemini 4 Neon (XHigh)' },
  { id: 'gemini-4-neon-low', name: 'Gemini 4 Neon (Low)' },
  { id: 'gemini-4-neon-medium', name: 'Gemini 4 Neon (Medium)' },
  { id: 'gemini-pro-orchestrator-neon', name: 'Orchestrator (Neon)' },
  { id: 'claude-opus-5-5-low', name: 'Claude Opus 5.5 (Low)' },
]

test('each AGY model is listed once, with its levels apart and lightest first', () => {
  const families = agyFamilies(listed)
  assert.deepEqual(families.map((family) => family.name), ['Gemini 4 Neon', 'Orchestrator (Neon)', 'Claude Opus 5.5'])
  assert.deepEqual(families[0].levels.map((level) => level.effort), ['low', 'medium', 'high', 'xhigh'])
  // "(Neon)" is not a level: the model stays whole.
  assert.deepEqual(families[1], { id: 'gemini-pro-orchestrator-neon', name: 'Orchestrator (Neon)', levels: [] })
})

test('a saved ID splits into its model and level, and joins back to the same ID', () => {
  const families = agyFamilies(listed)
  for (const { id } of listed) {
    const split = agySplit(families, id)
    assert.ok(split, id)
    assert.equal(agyJoin(split.family, split.effort), id)
  }
  assert.equal(agySplit(families, 'gone-model-high'), null)
  assert.equal(agySplit(families, null), null)
})

test('a model picked without its level takes the level asked for, else medium, else its first', () => {
  const [neon, , opus] = agyFamilies(listed)
  assert.equal(agyJoin(neon, 'xhigh'), 'gemini-4-neon-xhigh')
  assert.equal(agyJoin(neon, 'max'), 'gemini-4-neon-medium')
  assert.equal(agyJoin(opus, 'high'), 'claude-opus-5-5-low')
})

test('the pickers offer one entry per model, holding every level as a value', () => {
  const entries = agyModels({ agyModels: listed })
  assert.deepEqual(entries.map((entry) => entry.name), ['Gemini 4 Neon', 'Orchestrator (Neon)', 'Claude Opus 5.5'])
  assert.equal(entries[0].value, 'agy:gemini-4-neon-medium')
  assert.deepEqual(entries[0].levels.map((level) => level.value), ['agy:gemini-4-neon-low', 'agy:gemini-4-neon-medium', 'agy:gemini-4-neon-high', 'agy:gemini-4-neon-xhigh'])
  assert.equal(entries[1].levels, undefined)
})
