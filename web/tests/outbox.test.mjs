import assert from 'node:assert/strict'
import test from 'node:test'
import { Outbox } from '../src/outbox.ts'
import { RequestError } from '../src/rpc-client.ts'

function setup(request = () => {}, status = 'running') {
  const thread = { status }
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
      if (params.queue) return { status: 'queued', messageId: params.messageId }
      thread.status = 'running'
      return { status: 'accepted', turnId: 'turn' }
    },
  })
  const first = box.enqueue('t', 'first', [])
  const second = box.enqueue('t', 'second', [])
  return { box, thread, sent, errors, first, second }
}

test('follow-ups sent while a turn runs wait in the server queue, not the window outbox', async () => {
  const calls = []
  const { box, sent, errors, first, second } = setup((params) => {
    calls.push(params)
    return { status: 'queued', messageId: params.messageId }
  })
  await box.flush('t')
  assert.deepEqual(sent, [first, second])
  assert.deepEqual(calls.map((call) => [call.messageId, call.queue, call.deferIfBusy]), [
    [first, true, true],
    [second, true, true],
  ])
  assert.deepEqual(box.snapshot(), {})
  assert.deepEqual(errors, [])
})

test('an older server that takes no queue keeps the message until the task is idle', async () => {
  const { box, thread, sent, errors, first, second } = setup((params) => {
    if (params.queue) return { status: 'busy' }
    thread.status = 'running'
    return { status: 'accepted', turnId: 'turn' }
  }, 'idle')
  await box.flush('t')
  // The first message started its turn; the second waits for the next idle.
  assert.deepEqual(sent, [first, second])
  assert.deepEqual(box.snapshot().t.map((m) => m.id), [second])
  assert.deepEqual(errors, [])
  thread.status = 'idle'
  await box.flush('t')
  assert.deepEqual(sent, [first, second, second])
  assert.deepEqual(box.snapshot(), {})
})

test('another turn won the race: wait for idle and keep message IDs and order', async () => {
  let busyOnce = true
  const { box, thread, sent, errors, first, second } = setup((params) => {
    if (busyOnce) {
      busyOnce = false
      thread.status = 'running'
      return { status: 'busy' }
    }
    if (params.queue) return { status: 'queued', messageId: params.messageId }
    thread.status = 'running'
    return { status: 'accepted', turnId: 'turn' }
  }, 'idle')
  await box.flush('t')
  assert.deepEqual(sent, [first])
  assert.deepEqual(box.snapshot().t.map((m) => m.phase), ['queued', 'queued'])
  assert.deepEqual(errors, [])
  thread.status = 'idle'
  await box.flush('t')
  // The first starts a turn; the turn is running now, so the second goes to the server queue.
  assert.deepEqual(sent, [first, first, second])
  assert.deepEqual(box.snapshot(), {})
})

test('after an error only an explicit retry releases the head', async () => {
  const { box, thread, sent, first, second } = setup()
  thread.status = 'error'
  await box.flush('t')
  assert.deepEqual(sent, [])
  await box.retry('t', first)
  // The retried message starts a turn; the rest go to the queue of the running task.
  assert.deepEqual(sent, [first, second])
  assert.deepEqual(box.snapshot(), {})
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
