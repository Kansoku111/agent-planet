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

test('reconnecting hello keeps the active thread visible, prunes others, and sends state.watch', async () => {
  const socket = sockets.at(-1)
  const sentBefore = socket.sent.length
  const sampleTurn = { id: 'u1', status: 'done', startedAt: 1, user: { text: 'hi', images: [] }, items: [] }
  store.setState({
    route: { view: 'thread', id: 't1' },
    turns: { t1: [sampleTurn], t2: [sampleTurn] },
  })
  const helloState = {
    app: { version: '0.1.0', platform: 'win32', dataDir: '', myPc: '/pc', uiBuild: 'b1', remote: true, notices: [] },
    settings: { lastWorkspace: '/pc', defaultModel: null, defaultEffort: 'medium', defaultPermissionMode: 'workspace-write', defaultToolMode: 'native', workspaces: [] },
    accounts: { chatgpt: { signedIn: false }, claude: { configured: false }, deepseek: { configured: false } },
    catalog: { providers: {}, models: [] },
    threads: [{ id: 't1', workspace: '/pc', title: 'one', status: 'idle', updatedAt: 1, createdAt: 1, archived: false, model: null, effort: 'medium', permissionMode: 'workspace-write', pendingApproval: false }],
    terminals: [],
    codexTasks: [],
    agyTasks: [],
    teams: [],
    taskPresets: [],
  }
  socket.onmessage({ data: JSON.stringify({ event: 'hello', state: helloState }) })

  // Active thread stays rendered (no "読み込み中…" flash) while inactive threads are pruned.
  assert.deepEqual(store.getState().turns.t1, [sampleTurn])
  assert.equal(store.getState().turns.t2, undefined)
  const sent = socket.sent.slice(sentBefore)
  const watch = sent.find((frame) => frame.type === 'state.watch')
  assert.deepEqual(watch?.ids, ['t1'])
  assert.ok(sent.some((frame) => frame.type === 'thread.get' && frame.threadId === 't1'))
})

test('a late create reply cannot leave the queue waiting for a turn that already ended', async () => {
  Object.assign(sessionStorage, { setItem() {}, removeItem() {} })
  window.sessionStorage = sessionStorage
  store.connect()
  const socket = sockets.at(-1)
  store.setState({ connection: 'open', server: { threads: [] }, draft: { workspace: '/pc', model: 'test' } })
  const creating = store.startThread('first', [])
  const index = socket.sent.length - 1
  assert.equal(socket.sent[index].type, 'thread.create')
  const thread = { id: 'quick', status: 'running', updatedAt: 1 }
  socket.onmessage({ data: JSON.stringify({ event: 'thread', thread: { ...thread, status: 'idle', updatedAt: 2 } }) })
  socket.reply(index, { ok: true, result: { thread } })
  assert.equal(await creating, true)
  assert.equal(store.getState().server.threads[0].status, 'idle')
  await store.sendMessage(thread.id, 'next', [])
  await new Promise(setImmediate)
  const send = socket.sent.findIndex((frame) => frame.type === 'thread.send' && frame.threadId === thread.id)
  assert.notEqual(send, -1)
  socket.reply(send, { ok: true, result: { status: 'accepted', turnId: 'second' } })
})

test('withSpeed updates running turns but ignores late speed frames for finished turns', async () => {
  const { withSpeed } = await import('../src/turn-updates.ts')
  const speed = { tokensPerSecond: 42, basis: 'estimate', state: 'streaming' }
  const doneTurn = { id: 'u1', status: 'done', startedAt: 1, user: { text: 'hi', images: [] }, items: [] }
  assert.equal(withSpeed([doneTurn], 'u1', speed), null)

  const runningTurn = { ...doneTurn, status: 'running' }
  const updated = withSpeed([runningTurn], 'u1', speed)
  assert.deepEqual(updated?.[0].outputSpeed, speed)
})
