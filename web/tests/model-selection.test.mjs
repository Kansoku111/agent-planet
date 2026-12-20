// Model selection helpers of web/src/model-selection.ts (run by Node, which strips the types).
import assert from 'node:assert/strict'
import test from 'node:test'
import { agyFamilies, agyJoin, agyModels, agySplit, agyVisibilityModels, claudeCodeModels, codexTaskModels, harnessCustoms, isProviderFiltered, knownAgyModel, localUnavailable, modelDisplayName, pickDefaultModel, visibleAgyFamilies, visibleModels } from '../src/model-selection.ts'

import { effortChoices } from '../src/util.ts'
import { codexChoice } from '../src/codex-selection.ts'

test('a saved offline local choice never moves to a namesake or the cloud', () => {
  const value = JSON.stringify(['local-llm', `@${'a'.repeat(32)}:same:8b`])
  const server = { settings: { defaultModel: value }, accounts: { localLlm: { configured: true } },
    catalog: { models: [{ value: '["local-llm","same:8b"]', provider: 'local-llm' }] } }
  assert.equal(pickDefaultModel(server, null), value)
  assert.equal(localUnavailable(server, value), true)
  assert.equal(modelDisplayName(server, value), 'same:8b（未接続）')
  server.catalog.models.push({ value, provider: 'local-llm', name: 'Strata / same:8b' })
  assert.equal(localUnavailable(server, value), false)
  assert.equal(modelDisplayName(server, value), 'Strata / same:8b')
})

test('provider filters cover both Command Code routes and future models, independently of saved model choices', () => {
  const model = (provider, id = 'shared') => ({ id, provider, value: JSON.stringify([provider, id]) })
  const go = model('opencode-go')
  const api = model('deepseek')
  const hidden = model('deepseek', 'other')
  const models = [go, api, hidden, model('command-code'), model('command-code-claude'), model('anthropic')]
  const server = {
    settings: { modelVisibility: { [go.value]: true, [hidden.value]: false }, defaultModel: go.value },
    accounts: { deepseek: { configured: true }, opencodeGo: { configured: true } }, catalog: { models },
  }
  assert.equal(pickDefaultModel(server, null), go.value)
  server.settings.providerVisibility = { 'opencode-go': false, 'command-code': false, anthropic: false }
  models.push(model('opencode-go', 'added'))
  assert.deepEqual(visibleModels(server), [api])
  assert.ok(claudeCodeModels(server).some(m => m.value === 'claude:shared'))
  assert.equal(pickDefaultModel(server, go.value), null, 'no automatic switch to the API')
  assert.equal(pickDefaultModel(server, api.value), api.value)
  assert.equal(isProviderFiltered(server, model('command-code-claude', 'offline').value), true)
  server.settings.providerVisibility['opencode-go'] = true
  assert.deepEqual(visibleModels(server), [go, api, models.at(-1)])
  assert.equal(pickDefaultModel(server, null), go.value)
})

test('custom choices using a filtered provider are restored without changing their definition', () => {
  const custom = { id: 'pair', name: 'Pair', orchestrator: 'claude:opus', worker: '["opencode-go","shared"]' }
  const server = { settings: { customModels: [custom], providerVisibility: { 'opencode-go': false } },
    accounts: { opencodeGo: { configured: true } }, catalog: { models: [{ provider: 'opencode-go', value: custom.worker }] } }
  assert.deepEqual(harnessCustoms(server, 'claude'), [])
  server.settings.providerVisibility['opencode-go'] = true
  assert.equal(harnessCustoms(server, 'claude')[0].value, 'custom:pair')
})

test('a custom model presets only the initial orchestrator level, not later task choices', () => {
  const pair = { id: 'pair', name: 'Pair', orchestrator: 'codex:test', orchestratorEffort: 'high', worker: 'claude:opus', workerEffort: 'low' }
  const server = {
    settings: { customModels: [pair, { ...pair, id: 'cl', orchestrator: 'claude:opus' }] },
    accounts: { codex: { signedIn: true } },
    codexModels: [{ id: 'test', efforts: ['low', 'medium', 'high'], defaultEffort: 'medium' }],
  }
  assert.equal(harnessCustoms(server, 'claude')[0].presetEffort, 'high')
  const models = codexTaskModels(server)
  assert.equal(codexChoice(models, 'custom:pair', 'low', true).effort, 'high')
  assert.equal(codexChoice(models, 'custom:pair', 'low').effort, 'low')
  pair.orchestratorEffort = ''
  assert.equal(codexChoice(codexTaskModels(server), 'custom:pair', 'low', true).effort, 'low')
})

test('a model change and the effort picker agree on fallback levels and Command Code defaults', () => {
  const catalog = { effortsByModel: {}, fallbackEfforts: ['low', 'medium', 'high'].map((value) => ({ value })) }
  const model = JSON.stringify(['openai', 'test'])
  assert.equal(effortChoices(catalog, model, 'high').current, 'high')
  assert.equal(effortChoices(catalog, model, 'xhigh').current, 'high')
  catalog.effortsByModel[model] = []
  assert.equal(effortChoices(catalog, model, 'high').current, '')
  const command = JSON.stringify(['command-code', 'test'])
  assert.equal(effortChoices(catalog, command, 'high').current, '')
  catalog.effortsByModel[command] = [{ value: '' }, { value: 'high' }]
  assert.equal(effortChoices(catalog, command, '').current, '')
  assert.equal(effortChoices(catalog, command, 'medium').current, 'high')
})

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
  const entries = agyModels({ agyModels: listed, settings: { modelVisibility: {} } })
  assert.deepEqual(entries.map((entry) => entry.name), ['Gemini 4 Neon', 'Orchestrator (Neon)', 'Claude Opus 5.5'])
  assert.equal(entries[0].value, 'agy:gemini-4-neon-medium')
  assert.deepEqual(entries[0].levels.map((level) => level.value), ['agy:gemini-4-neon-low', 'agy:gemini-4-neon-medium', 'agy:gemini-4-neon-high', 'agy:gemini-4-neon-xhigh'])
  assert.equal(entries[1].levels, undefined)
})

test('visibility hides all levels of a family but keeps saved values and the settings list', () => {
  const server = { agyModels: listed, settings: { modelVisibility: { 'agy:gemini-4-neon': false, 'agy:gemini-pro-orchestrator-neon': false } } }
  assert.deepEqual(agyModels(server).map(({ name }) => name), ['Claude Opus 5.5'])
  assert.deepEqual(agyVisibilityModels(server).map(({ value }) => value), ['agy:gemini-4-neon', 'agy:gemini-pro-orchestrator-neon', 'agy:claude-opus-5-5'])
  assert.equal(knownAgyModel(server, 'agy:gemini-4-neon-xhigh')?.name, 'Gemini 4 Neon (XHigh)')
  assert.equal(knownAgyModel(server, 'agy:gone'), undefined)
  // A new level does not make the hidden family reappear.
  const added = { id: 'gemini-4-neon-max', name: 'Gemini 4 Neon (Max)' }
  assert.deepEqual(visibleAgyFamilies({ ...server, agyModels: [...listed, added] }).map(({ id }) => id), ['claude-opus-5-5'])
  server.settings.modelVisibility['agy:gemini-4-neon'] = true
  assert.equal(agyModels(server)[0].levels.length, 4)
})
