import assert from 'node:assert/strict'
import test from 'node:test'
import { isHandoffPrompt } from '../src/turn-answer.ts'

test('only a handoff request or its complete Claude paste is folded', () => {
  const prompt = '[Agent Desk: 引き継ぎ / 0e9c1d2a-1111-4222-8333-abcdef012345]\n参考情報をまとめてください。'
  const paste = `<pasted_content id="12ab">\n${prompt}\n</pasted_content id="12ab">`
  assert.ok(isHandoffPrompt(prompt))
  assert.ok(isHandoffPrompt(paste))
  assert.ok(!isHandoffPrompt(`例：\n${prompt}`))
  assert.ok(!isHandoffPrompt(paste.replace('12ab', '34cd')))
  assert.ok(!isHandoffPrompt(`${paste}\n相談です`))
})
