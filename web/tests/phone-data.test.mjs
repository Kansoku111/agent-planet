// What a phone does to save mobile data (store.ts): it asks for packed frames, unpacks them in the
// order they came, rebuilds snapshots sent as changes, reuses reads the server says are unchanged,
// and tells the server about its subagent panel and data saver.
import assert from 'node:assert/strict'
import { registerHooks } from 'node:module'
import test from 'node:test'
import { gzipSync } from 'node:zlib'

const sockets = []
class FakeWebSocket {
  static OPEN = 1
  static CLOSING = 2
  readyState = FakeWebSocket.OPEN
  sent = []
  constructor(url) { this.url = url; sockets.push(this) }
  send(text) { this.sent.push(JSON.parse(text)) }
  close() { this.readyState = 3 }
  reply(index, reply = { ok: true, result: null }) {
    this.onmessage({ data: JSON.stringify({ id: this.sent[index].id, ...reply }) })
  }
}

const stored = new Map([['agent-desk-remote-token', 'phone-token']])
Object.assign(globalThis, {
  location: new URL('http://100.64.0.5:47161/'),
  history: { replaceState() {} },
  document: Object.assign(new EventTarget(), { hidden: false }),
  window: Object.assign(new EventTarget(), { matchMedia: () => ({ matches: true }) }),
  sessionStorage: { getItem: () => null, setItem() {}, removeItem() {} },
  localStorage: { getItem: (key) => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: (key) => stored.delete(key) },
  WebSocket: FakeWebSocket,
})
const hook = registerHooks({
  resolve(specifier, context, nextResolve) {
    return nextResolve(context.parentURL?.endsWith('/src/store.ts') && specifier.startsWith('./') ? `${specifier}.ts` : specifier, context)
  },
})
const store = await import('../src/store.ts').finally(() => hook.deregister())

const packed = (frame) => {
  const bytes = gzipSync(JSON.stringify(frame))
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength)
}
/** Waits for frames being unpacked: until `done` holds, or 5 s. */
async function settle(done) {
  for (const started = Date.now(); !done() && Date.now() - started < 5_000;) await new Promise((resolve) => setTimeout(resolve, 10))
}
const hello = {
  app: { version: '0.1.0', platform: 'win32', dataDir: '', myPc: '/pc', uiBuild: 'b1', remote: true, notices: [] },
  settings: { lastWorkspace: '/pc', defaultModel: null, defaultEffort: 'medium', defaultPermissionMode: 'workspace-write', defaultToolMode: 'native', workspaces: [] },
  accounts: { chatgpt: { signedIn: false }, claude: { configured: false }, deepseek: { configured: false } },
  catalog: { providers: {}, models: [] },
  threads: [{ id: 't1', workspace: '/pc', title: 'one', status: 'idle', updatedAt: 1, createdAt: 1, archived: false, model: null, effort: 'medium', permissionMode: 'workspace-write', pendingApproval: false }],
  terminals: [], codexTasks: [], agyTasks: [], teams: [], taskPresets: [],
}

test('a phone asks for packed frames and takes them in the order they came', async () => {
  store.connect()
  const socket = sockets.at(-1)
  assert.match(socket.url, /\?t=phone-token&z=gzip&d=1$/)
  store.setState({ route: { view: 'thread', id: 't1' } })
  socket.onmessage({ data: packed({ event: 'hello', state: hello }) })
  await settle(() => store.getState().connection === 'open')
  assert.equal(store.getState().connection, 'open')

  // A compressed frame still being unpacked is not overtaken by a plain one after it.
  socket.onmessage({ data: packed({ event: 'thread', thread: { ...hello.threads[0], status: 'running', updatedAt: 2 } }) })
  socket.onmessage({ data: JSON.stringify({ event: 'thread', thread: { ...hello.threads[0], status: 'idle', updatedAt: 3 } }) })
  // A third, compressed too, comes after both once they are taken.
  socket.onmessage({ data: packed({ event: 'thread', thread: { ...hello.threads[0], id: 't2', updatedAt: 0 } }) })
  await settle(() => store.getState().server.threads.some((thread) => thread.id === 't2'))
  assert.equal(store.getState().server.threads.find((thread) => thread.id === 't1').status, 'idle')
})

test('snapshots sent as changes are rebuilt, and a change that does not fit reconnects', async () => {
  const socket = sockets.at(-1)
  store.setState({ turns: { t1: [] } })
  const turn = (text) => JSON.stringify({ threadId: 't1', turn: { id: 'u1', status: 'running', items: [{ type: 'agent', id: 'a', text }] }, event: 'turn' })
  const first = turn('作業😀')
  socket.onmessage({ data: JSON.stringify({ event: 'delta', key: 'turn:t1:u1', at: 0, cut: 0, text: first, length: first.length, done: false }) })
  const next = turn('作業😀を続けます')
  const at = first.indexOf('😀') + 2
  socket.onmessage({ data: JSON.stringify({ event: 'delta', key: 'turn:t1:u1', at, cut: 0, text: 'を続けます', length: next.length, done: false }) })
  assert.equal(store.getState().turns.t1[0].items[0].text, '作業😀を続けます')
  socket.onmessage({ data: JSON.stringify({ event: 'delta', key: 'turn:t1:u1', at: 0, cut: 0, text: 'x', length: 5, done: false }) })
  assert.equal(socket.readyState, 3)
})

test('applyDelta forgets ended snapshots and keeps the most recent ones', () => {
  const texts = new Map()
  assert.equal(store.applyDelta(texts, { key: 'k', at: 0, cut: 0, text: 'abc', length: 3, done: false }), 'abc')
  assert.equal(store.applyDelta(texts, { key: 'k', at: 1, cut: 1, text: 'XY', length: 4, done: true }), 'aXYc')
  assert.equal(texts.size, 0)
  assert.equal(store.applyDelta(texts, { key: 'k', at: 1, cut: 0, text: 'x', length: 2, done: false }), null)
  for (let index = 0; index < 40; index++) store.applyDelta(texts, { key: `k${index}`, at: 0, cut: 0, text: 'x', length: 1, done: false })
  assert.equal(texts.size, 32)
  assert.ok(!texts.has('k7') && texts.has('k8'))
})

test('a read the server says is unchanged answers the one held', async () => {
  store.connect()
  const socket = sockets.at(-1)
  const first = store.requestCached('thread.get', { threadId: 't1' })
  assert.equal(socket.sent.at(-1).etag, '')
  socket.reply(socket.sent.length - 1, { ok: true, etag: 'e1', result: { turns: ['one'] } })
  const held = await first
  const again = store.requestCached('thread.get', { threadId: 't1' })
  assert.equal(socket.sent.at(-1).etag, 'e1')
  socket.reply(socket.sent.length - 1, { ok: true, same: true })
  assert.equal(await again, held)
})

test('the subagent panel and the data saver reach the server', async () => {
  const socket = sockets.at(-1)
  socket.onmessage({ data: JSON.stringify({ event: 'hello', state: hello }) })
  const watches = () => socket.sent.filter((frame) => frame.type === 'state.watch')
  assert.deepEqual(watches().at(-1), { id: watches().at(-1).id, type: 'state.watch', ids: ['t1'], subagentItems: false, saver: false })

  store.setDataSaver(true)
  assert.equal(watches().at(-1).saver, true)
  assert.equal(stored.get('agent-desk-data-saver'), 'on')
  assert.equal(store.getState().dataSaver, true)

  // Opening the panel asks for the items, and reads them again.
  const before = socket.sent.length
  store.setSubagentPanel(true)
  assert.equal(watches().at(-1).subagentItems, true)
  assert.ok(socket.sent.slice(before).some((frame) => frame.type === 'subagents.list' && frame.threadId === 't1'))
  store.setDataSaver(false)
})
