// A tool call whose arguments were not JSON (a model cut off mid-call) reaches the UI as the
// model's text, not an object (crates/ad-provider-chat parse_arguments). Opening such a task
// once emptied the whole window.
import assert from 'node:assert/strict'
import { registerHooks } from 'node:module'
import test from 'node:test'
import { fileChanges, summarizeTool, toolArgs } from '../src/util.ts'

const hook = registerHooks({
  resolve(specifier, context, nextResolve) {
    // Vite resolves the transcript's extensionless import; Node needs the extension.
    return nextResolve(context.parentURL?.endsWith('/src/thread-transcript.ts') && specifier.startsWith('./') ? `${specifier}.ts` : specifier, context)
  },
})
const { threadMarkdown } = await import('../src/thread-transcript.ts').finally(() => hook.deregister())

const raw = '{"file_path":"E:\\\\作業場'
const cut = (name) => ({ type: 'tool', id: `c-${name}`, name, kind: 'other', status: 'failed', input: raw, output: 'invalid arguments' })

test('a call with arguments that are not JSON shows what the model sent', () => {
  for (const name of ['read', 'bash', 'edit', 'write', 'mcp__chrome__advanced', 'something_else']) {
    const summary = summarizeTool(cut(name), 'F:\\w')
    assert.equal(summary.verb, name)
    assert.equal(summary.target, raw)
    assert.equal(summary.detail.text, `${raw}\n\ninvalid arguments`)
  }
  // Arguments that parsed but are not an object are shown the same way.
  assert.equal(summarizeTool({ ...cut('read'), input: [1, 2] }).target, '[1,2]')
  assert.equal(summarizeTool({ ...cut('bash'), input: 42 }).target, '42')
})

test('its arguments read as none elsewhere', () => {
  assert.deepEqual(toolArgs(cut('edit')), {})
  assert.deepEqual(toolArgs({ ...cut('edit'), input: undefined }), {})
  assert.deepEqual(toolArgs({ ...cut('edit'), input: ['a'] }), {})
  assert.deepEqual(toolArgs({ ...cut('edit'), input: { path: 'a' } }), { path: 'a' })
  const turn = { id: 't', status: 'completed', user: { text: 'go', images: [] }, items: [{ ...cut('edit'), status: 'completed' }] }
  assert.deepEqual(fileChanges(turn, 'F:\\w'), [])
  const markdown = threadMarkdown({ title: 'D1', workspace: 'F:\\w', model: null }, [turn])
  assert.match(markdown, /^- edit$/m)
})
