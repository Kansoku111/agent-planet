import assert from 'node:assert/strict'
import { registerHooks } from 'node:module'
import test from 'node:test'

const sockets = []
class FakeWebSocket {
  static OPEN = 1
  static CLOSING = 2
  readyState = FakeWebSocket.OPEN
  sent = []
  constructor() { sockets.push(this) }
  send(text) { this.sent.push(JSON.parse(text)) }
  close() { this.readyState = 3 }
  reply(index, reply = { ok: true, result: null }) {
    this.onmessage({ data: JSON.stringify({ id: this.sent[index].id, ...reply }) })
  }
}

// Load the real store without opening a browser or a server.
Object.assign(globalThis, {
  location: new URL('http://127.0.0.1:47130'),
  document: Object.assign(new EventTarget(), { hidden: false }),
  window: Object.assign(new EventTarget(), { matchMedia: () => ({ matches: false }) }),
  sessionStorage: { getItem: (key) => key === 'agent-desk-token' ? 'test-token' : null },
  WebSocket: FakeWebSocket,
})
const hook = registerHooks({
  resolve(specifier, context, nextResolve) {
    // Vite resolves the store's extensionless imports; Node needs the extension.
    return nextResolve(context.parentURL?.endsWith('/src/store.ts') && specifier.startsWith('./') ? `${specifier}.ts` : specifier, context)
  },
})
const store = await import('../src/store.ts').finally(() => hook.deregister())
const visibility = (hidden) => {
  document.hidden = hidden
  document.dispatchEvent(new Event('visibilitychange'))
}

test('resuming keeps a live socket and its pending request, but replaces a silent socket', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  store.connect()
  const [socket] = sockets
  const pending = store.request('settings.update')
  visibility(true)
  assert.equal(socket.sent.length, 1)
  visibility(false)
  window.dispatchEvent(new Event('online'))
  assert.deepEqual(socket.sent.map(({ type }) => type), ['settings.update', 'state.ping'])
  assert.equal(sockets.length, 1)
  socket.reply(1)
  socket.reply(0, { ok: true, result: 'saved' })
  assert.equal(await pending, 'saved')

  // Even a server that does not have state.ping has proved it can reply.
  visibility(false)
  socket.reply(2, { ok: false, error: 'unknown request: state.ping' })
  await Promise.resolve()
  assert.equal(socket.readyState, FakeWebSocket.OPEN)

  const lost = assert.rejects(store.request('settings.update'), { code: 'CONNECTION_LOST' })
  visibility(false)
  t.mock.timers.tick(5_000)
  await lost
  assert.equal(socket.readyState, 3)
  assert.equal(sockets.length, 2)
  assert.deepEqual(sockets[1].sent, [], 'a write with unknown outcome must not be replayed')
})
