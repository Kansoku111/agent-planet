// When a task opened for an improvement is removed again (web/src/improve-unsent.ts).
import assert from 'node:assert/strict'
import test from 'node:test'
import { unsentFate } from '../src/improve-unsent.ts'

const prompt = 'スキル「kfix」を直してください'
const idle = { gp: { status: 'idle' }, ag: { status: '', state: 'idle' }, cl: { activity: 'idle' } }

test('a task left with its request untouched and unsent is removed once off screen', () => {
  for (const kind of ['cl', 'gp', 'ag']) {
    const view = { kind, task: idle[kind], turns: 0, draft: prompt, prompt, sending: false }
    assert.equal(unsentFate({ ...view, shown: true }), 'wait', kind)
    assert.equal(unsentFate({ ...view, shown: false }), 'remove', kind)
  }
})

test('a task that ran, was edited or is gone stays', () => {
  const base = { turns: 0, draft: prompt, prompt, shown: false, sending: false }
  assert.equal(unsentFate({ ...base, kind: 'gp', task: { status: 'running' } }), 'forget')
  assert.equal(unsentFate({ ...base, kind: 'ag', task: { status: 'idle', state: 'running' } }), 'forget')
  // Typed in Claude Code's terminal rather than sent from the field.
  assert.equal(unsentFate({ ...base, kind: 'cl', task: { activity: 'running' } }), 'forget')
  assert.equal(unsentFate({ ...base, kind: 'gp', task: idle.gp, turns: 1 }), 'forget')
  assert.equal(unsentFate({ ...base, kind: 'gp', task: idle.gp, draft: '' }), 'forget')
  assert.equal(unsentFate({ ...base, kind: 'gp', task: idle.gp, draft: prompt + '。' }), 'forget')
  assert.equal(unsentFate({ ...base, kind: 'cl', task: undefined }), 'forget')
})

test('a task whose request is on its way stays, though its field still holds it', () => {
  // Claude Code takes a message only once it is up, seconds after the send began.
  for (const kind of ['cl', 'gp', 'ag']) {
    const view = { kind, task: idle[kind], turns: 0, draft: prompt, prompt, shown: false, sending: true }
    assert.equal(unsentFate(view), 'forget', kind)
  }
})
