// The approval card asks to run a command outside the sandbox: it must show all of it. It once
// showed the row's detail up to the first blank line, which hid the rest of the command.
import assert from 'node:assert/strict'
import test from 'node:test'
import { approvalText } from '../src/util.ts'

const pending = (name, input, output) => ({
  type: 'tool', id: `c-${name}`, name, kind: 'execute', status: 'pending', input, output,
  permission: { requestId: 'r', options: [] },
})

test('an approval shows the whole command, blank lines included', () => {
  const command = 'echo safe\n\nrm -rf ../elsewhere'
  for (const name of ['shell', 'bash', 'sh', 'run_code']) {
    const text = approvalText(pending(name, { command }), 'F:\\w')
    assert.ok(text.endsWith(command), `${name}: ${text}`)
  }
  const code = 'const a = 1\n\nawait sh("rm -rf ../elsewhere")'
  assert.ok(approvalText(pending('js', { code }), 'F:\\w').includes(code))
})

test('output already there is left out', () => {
  const text = approvalText(pending('shell', { command: 'a\n\nb' }, 'printed'), 'F:\\w')
  assert.equal(text, '$ a\n\nb')
})
