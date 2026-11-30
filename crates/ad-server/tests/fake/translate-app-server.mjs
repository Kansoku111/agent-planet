// A scripted stand-in for `codex app-server` with only what translating skill descriptions
// asks of it (src/skills/translate.rs): no model and no network.
//
//   node translate-app-server.mjs --log <file> --control <file> <Agent Planet's arguments...>
//
// Every request goes to the log. The control file (JSON) may be rewritten while it runs:
// `signedIn` (default true) and `models` (default two, listed one per page).
import fs from 'node:fs'
import os from 'node:os'
import readline from 'node:readline'

const option = (name) => process.argv[process.argv.indexOf(name) + 1]
const logFile = option('--log')
const controlFile = option('--control')
const control = () => {
  try { return JSON.parse(fs.readFileSync(controlFile, 'utf8')) } catch { return {} }
}
// Windows cannot remove a folder a process works in, and a test may end while this one runs.
process.chdir(os.tmpdir())

const send = (message) => process.stdout.write(JSON.stringify(message) + '\n')

function answer(method, params) {
  if (method === 'initialize') {
    return { userAgent: 'fake', codexHome: process.env.CODEX_HOME, platformFamily: 'windows', platformOs: 'windows' }
  }
  if (method === 'account/read') {
    const signedIn = control().signedIn !== false
    const account = signedIn ? { type: 'chatgpt', email: 'user@example.com', planType: 'plus', workspaceName: null } : null
    return { account, requiresOpenaiAuth: true, userId: null, workspaceRouting: null }
  }
  if (method === 'model/list') {
    const models = (control().models ?? ['gpt-other', 'gpt-6-luna']).map((model) => ({ id: model, model }))
    return params.cursor
      ? { data: models.slice(1), nextCursor: null }
      : { data: models.slice(0, 1), nextCursor: models.length > 1 ? 'page-2' : null }
  }
  if (method === 'thread/start') return { thread: { id: 'text-thread' } }
  if (method === 'thread/unsubscribe') return { status: 'unsubscribed' }
  if (method === 'turn/interrupt') return {}
  return undefined
}

function turn(id, params) {
  const prompt = params.input.at(-1).text
  const list = JSON.parse(prompt.slice(prompt.lastIndexOf('\n\n') + 2))
  send({ id, result: { turn: { id: 'text-turn', items: [], status: 'inProgress' } } })
  const say = (turnId, text) => send({
    method: 'item/completed',
    params: { threadId: params.threadId, turnId, completedAtMs: 0, item: { type: 'agentMessage', id: turnId, text } },
  })
  const refused = list.some((text) => text.includes('refuse'))
  if (!refused) say('text-turn', JSON.stringify({ translations: list.map((text) => `訳: ${text}`) }))
  // What another turn of the conversation says is not this one's reply.
  say('someone-else', 'stray')
  send({
    method: 'turn/completed',
    params: {
      threadId: params.threadId,
      turn: refused
        ? { id: 'text-turn', items: [], status: 'failed', error: { message: 'refused' } }
        : { id: 'text-turn', items: [], status: 'completed' },
    },
  })
}

readline.createInterface({ input: process.stdin }).on('line', (line) => {
  const { id, method, params = {} } = JSON.parse(line)
  if (id === undefined || method === undefined) return
  fs.appendFileSync(logFile, JSON.stringify({ method, params }) + '\n')
  if (method === 'turn/start') return turn(id, params)
  const result = answer(method, params)
  send(result === undefined ? { id, error: { code: -32601, message: `unknown method ${method}` } } : { id, result })
}).on('close', () => process.exit(0))
