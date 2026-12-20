// Both improvement menus prepare a prompt asynchronously for the same compose:new field.
import assert from 'node:assert/strict'
import { registerHooks } from 'node:module'
import test from 'node:test'
import { composerDraftKey, getDraft, holdNewComposer, setDraft } from '../src/drafts.ts'
import { RpcClient } from '../src/rpc-client.ts'

// Exercise the store without connecting a socket. Only Vite normally resolves these imports.
Object.assign(globalThis, {
  location: new URL('http://127.0.0.1'),
  document: new EventTarget(),
  window: Object.assign(new EventTarget(), { matchMedia: () => ({ matches: false }) }),
  sessionStorage: { getItem: () => null, setItem() {} },
})
const hook = registerHooks({
  resolve(specifier, context, nextResolve) {
    const local = /\/src\/(improve|store)\.ts$/.test(context.parentURL) && specifier.startsWith('./')
    return nextResolve(local ? `${specifier}.ts` : specifier, context)
  },
})
const { openImproveTask } = await import('../src/improve.ts').finally(() => hook.deregister())
const { getState, setState } = await import('../src/store.ts')

const key = composerDraftKey()
const original = { ...getState().draft, workspace: 'A', model: 'original' }
const prompt = 'B の改善依頼'
const route = { view: 'thread', id: 'other' }

function setup(t) {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  setDraft(key, '')
  setState({ draft: { ...original }, route: { ...route }, settingsOpen: 'skills', toasts: [], server: null })
  const calls = []
  t.mock.method(RpcClient.prototype, 'request', async (type, params) => {
    calls.push({ type, params })
    return type.endsWith('.improve') || type.endsWith('.audit') ? { prompt } : null
  })
  return calls
}

function blocked(text) {
  assert.equal(getDraft(key), text)
  const state = getState()
  assert.deepEqual(state.draft, original)
  assert.deepEqual(state.route, route)
  assert.equal(state.settingsOpen, 'skills')
  assert.match(state.toasts.at(-1)?.text, /新規タスク/)
}

for (const [type, skill] of [
  ['agentsMd.improve'], ['skills.improve', { file: 'skill.md', target: 'skill' }],
  ['skills.audit', 'skills.audit'], ['agentsMd.audit', 'agentsMd.audit'],
]) {
  test(`${type}: an existing draft, upload, attachment or send prevents even preparing the prompt`, async (t) => {
    const calls = setup(t)
    setDraft(key, 'A の下書き')
    await openImproveTask('rpi', 'B', skill)
    blocked('A の下書き')

    setDraft(key, '')
    const finishUpload = holdNewComposer(key)
    await openImproveTask('rpi', 'B', skill)
    const detachFile = holdNewComposer(key)
    finishUpload()
    await openImproveTask('rpi', 'B', skill)
    const finishSend = holdNewComposer(key)
    detachFile()
    await openImproveTask('rpi', 'B', skill)
    finishSend()
    blocked('')
    assert.equal(getState().toasts.length, 4)
    assert.deepEqual(calls, [])
  })

  test(`${type}: text or an upload started while waiting wins over the response`, async (t) => {
    const calls = setup(t)
    const first = openImproveTask('rpi', 'B', skill)
    setDraft(key, '入力中')
    await first
    blocked('入力中')

    setDraft(key, '')
    const second = openImproveTask('rpi', 'B', skill)
    const finishUpload = holdNewComposer(key)
    await second
    finishUpload()
    blocked('')
    assert.deepEqual(calls.map((call) => call.type), [type, type])
  })

  test(`${type}: an empty field gets the unsent prompt, regardless of another thread's draft`, async (t) => {
    const calls = setup(t)
    const other = composerDraftKey('other')
    setDraft(other, '返信')
    assert.equal(holdNewComposer(other), undefined)
    await openImproveTask('rpi', 'B', skill)
    assert.deepEqual(calls, [{ type, params: type.endsWith('.audit') ? {} : { workspace: 'B', ...skill } }])
    assert.equal(getDraft(other), '返信')
    assert.equal(getDraft(key), prompt)
    assert.equal(getState().draft.workspace, 'B')
    assert.equal(getState().settingsOpen, null)
    assert.equal(getState().route.view, 'home')
    assert.deepEqual(getState().toasts, [])
  })
}

test('CL, GP and AG still prepare and start their own tasks when compose:new is occupied', async (t) => {
  const calls = setup(t)
  setState({ server: { accounts: { codex: { signedIn: true } }, agyStatus: 'ready' } })
  setDraft(key, 'A の下書き')
  for (const kind of ['cl', 'gp', 'ag']) await openImproveTask(kind, 'B')
  assert.deepEqual(calls.map((call) => call.type), [
    'agentsMd.improve', 'terminal.create', 'agentsMd.improve', 'codex.task.create', 'agentsMd.improve', 'agy.task.create',
  ])
  assert.equal(getDraft(key), 'A の下書き')
  assert.deepEqual(getState().draft, original)
})
