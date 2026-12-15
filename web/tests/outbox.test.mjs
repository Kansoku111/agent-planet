import assert from 'node:assert/strict'
import test from 'node:test'
import { Outbox } from '../src/outbox.ts'
import { RequestError } from '../src/rpc-client.ts'

function setup(request = () => {}) {
  const thread = { status: 'running' }
  const sent = []
  const errors = []
  const box = new Outbox({
    initial: {}, persist() {}, changed() {}, ready: () => true, thread: () => thread,
    report: (message) => errors.push(message),
    async request(type, params) {
      if (type === 'thread.messageStatus') return { status: 'missing' }
      assert.equal(type, 'thread.send')
      sent.push(params.messageId)
      const reply = request(params)
      if (reply) return reply
      thread.status = 'running'
      return { status: 'accepted', turnId: 'turn' }
    },
  })
  const first = box.enqueue('t', 'first', [])
  const second = box.enqueue('t', 'second', [])
  return { box, thread, sent, errors, first, second }
}

test('another turn won the race: wait for idle and keep message IDs and order', async () => {
  const { box, thread, sent, errors, first, second } = setup(({ deferIfBusy }) => {
    if (sent.length === 1) {
      thread.status = 'running'
      if (deferIfBusy) return { status: 'busy' }
      throw new RequestError('このタスクはまだ作業中です')
    }
  })
  await box.flush('t')
  assert.deepEqual(sent, [])
  thread.status = 'idle'
  await box.flush('t')
  assert.deepEqual(box.snapshot().t.map((m) => m.phase), ['queued', 'queued'])
  assert.deepEqual(errors, [])
  thread.status = 'idle'
  await Promise.all([box.flush('t'), box.flush('t')])
  assert.deepEqual(sent, [first, first])
  thread.status = 'idle'
  await box.flush('t')
  assert.deepEqual(sent, [first, first, second])
  assert.deepEqual(box.snapshot(), {})
})

test('after an error only an explicit retry releases the head', async () => {
  const { box, thread, sent, first, second } = setup()
  thread.status = 'error'
  await box.flush('t')
  assert.deepEqual(sent, [])
  await box.retry('t', first)
  assert.deepEqual(sent, [first])
  assert.equal(box.snapshot().t[0].id, second)
})

test('a real rejection stays on hold, but removing it releases the next message', async () => {
  const { box, thread, sent, first, second } = setup(({ text }) => {
    if (text === 'first') throw new RequestError('invalid attachment')
  })
  thread.status = 'idle'
  await box.flush('t')
  await box.flush('t')
  assert.equal(box.snapshot().t[0].phase, 'failed')
  assert.deepEqual(sent, [first])
  box.remove('t', first)
  await new Promise(setImmediate)
  assert.deepEqual(sent, [first, second])
  assert.deepEqual(box.snapshot(), {})
})
