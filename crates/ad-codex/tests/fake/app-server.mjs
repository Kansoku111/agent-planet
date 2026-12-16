// A scripted stand-in for `codex app-server`: the same JSON-RPC over stdio, no model and no
// network. The first word of a turn's text picks the script.
//
//   node app-server.mjs --log <file> --control <file> <Agent Planet's own arguments...>
//
// Every message in both directions goes to the log, which the tests check against the
// protocol schemas in ../../schema. The control file (JSON) sets the account and may be
// rewritten while the process runs.
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'

const args = process.argv.slice(2)
const option = (name) => args[args.indexOf(name) + 1]
const logFile = option('--log')
const controlFile = option('--control')
const home = process.env.CODEX_HOME

const log = (entry) => fs.appendFileSync(logFile, JSON.stringify({ pid: process.pid, ...entry }) + '\n')
const control = () => {
  try { return JSON.parse(fs.readFileSync(controlFile, 'utf8')) } catch { return {} }
}
const change = (patch) => fs.writeFileSync(controlFile, JSON.stringify({ ...control(), ...patch }))
const signedIn = () => control().signedIn !== false
const email = () => control().email ?? 'user@example.com'

log({ start: {
  args: args.slice(args.indexOf('--control') + 2),
  cwd: process.cwd(),
  codexVariables: Object.keys(process.env).filter((name) => /^(CODEX|OPENAI|CHATGPT)_/i.test(name)).sort(),
  codexHome: home,
} })
// Windows cannot remove a folder a process works in, and a test may end while this one is
// still leaving: let go of the test's folder.
process.chdir(os.tmpdir())

function send(message) {
  log({ out: message })
  process.stdout.write(JSON.stringify(message) + '\n')
}
const respond = (id, result) => send({ id, result })
const fail = (id, message) => send({ id, error: { code: -32000, message } })
const notify = (method, params) => send({ method, params })
const later = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

/** Requests to the client waiting for their answer. */
const asked = new Map()
let askCount = 0
function ask(method, params) {
  const id = `ask-${process.pid}-${++askCount}`
  send({ id, method, params })
  return new Promise((resolve) => asked.set(id, resolve))
}

let threadCount = 0
let turnCount = 0
const threads = new Map()
/** Loaded conversations keep their reasoning level: resume ignores its config. */
const loaded = new Map()
const turns = new Map()

const models = () => control().models ?? [
  model('gpt-6-luna', 'GPT-6 Luna', false, [{ id: 'priority', name: 'Fast', description: '1.5x speed' }]),
  model('gpt-6.1-sol', 'GPT-6.1 Sol', true, []),
  { ...model('gpt-hidden', 'Hidden', false, []), hidden: true },
]
function model(id, displayName, isDefault, serviceTiers) {
  return {
    id, model: id, displayName, description: '', hidden: false, isDefault, serviceTiers,
    supportedReasoningEfforts: ['low', 'medium', 'high'].map((reasoningEffort) => ({ reasoningEffort, description: '' })),
    defaultReasoningEffort: 'medium',
  }
}

const itemStarted = (turn, item) => notify('item/started', { threadId: turn.threadId, turnId: turn.id, item, startedAtMs: Date.now() })
const itemCompleted = (turn, item) => notify('item/completed', { threadId: turn.threadId, turnId: turn.id, item, completedAtMs: Date.now() })

function say(turn, text) {
  const id = `msg-${turn.id}-${++turn.messages}`
  itemStarted(turn, { type: 'agentMessage', id, text: '' })
  const half = Math.ceil(text.length / 2)
  for (const delta of [text.slice(0, half), text.slice(half)]) {
    notify('item/agentMessage/delta', { threadId: turn.threadId, turnId: turn.id, itemId: id, delta })
  }
  itemCompleted(turn, { type: 'agentMessage', id, text })
}

function breakdown(total) {
  return { totalTokens: total * 1100, inputTokens: total * 1000, cachedInputTokens: total * 200, outputTokens: total * 100, reasoningOutputTokens: total * 10 }
}

function usage(turn) {
  const thread = threads.get(turn.threadId)
  thread.responses += 1
  notify('thread/tokenUsage/updated', {
    threadId: turn.threadId, turnId: turn.id,
    tokenUsage: { total: breakdown(thread.responses), last: breakdown(1), modelContextWindow: 272000 },
  })
}

function complete(turn, status = 'completed', error = null) {
  if (turn.completed) return
  turn.completed = true
  notify('turn/completed', { threadId: turn.threadId, turn: { id: turn.id, items: [], status, error } })
}

function finish(turn) {
  usage(turn)
  complete(turn)
}

const command = (turn, extra) => ({ threadId: turn.threadId, turnId: turn.id, itemId: 'cmd-1', startedAtMs: Date.now(), ...extra })

const scripts = {
  async hello(turn) {
    itemStarted(turn, { type: 'reasoning', id: `think-${turn.id}`, summary: [], content: [] })
    itemCompleted(turn, { type: 'reasoning', id: `think-${turn.id}`, summary: ['Greeting.'], content: [] })
    say(turn, 'Hello from the fake.')
    finish(turn)
  },
  /** Timed thinking, then two parallel tools, then a second response. */
  async timed(turn) {
    const think = `think-${turn.id}`
    itemStarted(turn, { type: 'reasoning', id: think, summary: [], content: [] })
    await later(80)
    itemCompleted(turn, { type: 'reasoning', id: think, summary: ['Thinking.'], content: [] })
    say(turn, 'Partly done.')
    usage(turn)
    const a = { type: 'commandExecution', id: 'cmd-a', command: 'a', commandActions: [], cwd: process.cwd(), status: 'inProgress' }
    const b = { type: 'commandExecution', id: 'cmd-b', command: 'b', commandActions: [], cwd: process.cwd(), status: 'inProgress' }
    itemStarted(turn, a)
    itemStarted(turn, b)
    await later(120)
    itemCompleted(turn, { ...a, status: 'completed', exitCode: 0, aggregatedOutput: 'a' })
    itemCompleted(turn, { ...b, status: 'completed', exitCode: 0, aggregatedOutput: 'b' })
    say(turn, 'Finished.')
    finish(turn)
  },
  /** The first attempt fails and is retried after a wait. */
  async retry(turn) {
    notify('error', { threadId: turn.threadId, turnId: turn.id, willRetry: true, error: { message: 'retrying' } })
    await later(120)
    say(turn, 'Recovered.')
    finish(turn)
  },
  async approve(turn) {
    const shell = { type: 'commandExecution', id: 'cmd-1', command: 'git push', commandActions: [], cwd: process.cwd(), status: 'inProgress' }
    itemStarted(turn, shell)
    const first = await ask('item/commandExecution/requestApproval', command(turn, { command: 'git push', cwd: '/w' }))
    const file = await ask('item/fileChange/requestApproval', { threadId: turn.threadId, turnId: turn.id, itemId: 'file-1', startedAtMs: Date.now(), reason: 'outside the workspace' })
    itemCompleted(turn, { ...shell, status: 'completed', exitCode: 0, aggregatedOutput: 'pushed' })
    say(turn, `approvals: ${JSON.stringify([first.result ?? first.error, file.result ?? file.error])}`)
    finish(turn)
  },
  async question(turn) {
    // Interrupting a turn that waits for an answer ends it, as Codex does.
    turn.onInterrupt = () => complete(turn, 'interrupted')
    const answer = await ask('item/tool/requestUserInput', {
      threadId: turn.threadId, turnId: turn.id, itemId: 'q-1', isBlocking: true,
      questions: [
        { id: 'color', header: 'Color', question: 'Which color?', isOther: false, isSecret: false, options: [{ label: 'red', description: '' }, { label: 'blue', description: '' }] },
        { id: 'name', header: 'Name', question: 'A name?', isOther: true, isSecret: true, options: null },
      ],
    })
    say(turn, `answers: ${JSON.stringify(answer.result)}`)
    finish(turn)
  },
  async tools(turn) {
    const elicitation = (serverName) => ({
      threadId: turn.threadId, turnId: turn.id, serverName, mode: 'form', message: 'Allow?',
      requestedSchema: { type: 'object', properties: {} }, _meta: { codex_approval_kind: 'mcp_tool_call' },
    })
    const trusted = await ask('mcpServer/elicitation/request', elicitation('agent_desk'))
    const other = await ask('mcpServer/elicitation/request', elicitation('someone-else'))
    const unknown = await ask('attestation/generate', {})
    say(turn, `tools: ${JSON.stringify([trusted.result ?? trusted.error, other.result ?? other.error, unknown.result ?? unknown.error])}`)
    finish(turn)
  },
  async steer(turn) {
    say(turn, 'waiting for more')
    const input = await new Promise((resolve) => { turn.onSteer = resolve })
    say(turn, `steered: ${input.find((item) => item.type === 'text')?.text}`)
    finish(turn)
  },
  /** A response's usage arrives, then the turn works on until steered. */
  async progress(turn) {
    usage(turn)
    say(turn, 'working')
    await new Promise((resolve) => { turn.onSteer = resolve })
    finish(turn)
  },
  async wait(turn) {
    say(turn, 'waiting')
    turn.onInterrupt = () => { usage(turn); complete(turn, 'interrupted') }
  },
  /** Never ends, even when interrupted. */
  async stubborn(turn) {
    say(turn, 'ignoring')
  },
  async reroute(turn) {
    turn.onInterrupt = () => complete(turn, 'interrupted')
    usage(turn)
    notify('model/rerouted', { threadId: turn.threadId, turnId: turn.id, fromModel: 'gpt-6-luna', toModel: 'gpt-other', reason: 'highRiskCyberActivity' })
  },
  async crash() {
    await later(50)
    process.exit(3)
  },
  async fail(turn) {
    notify('error', { threadId: turn.threadId, turnId: turn.id, willRetry: true, error: { message: 'retrying' } })
    await later(20)
    notify('error', { threadId: turn.threadId, turnId: turn.id, willRetry: false, error: { message: 'the model failed' } })
  },
  async ask_after_stop(turn) {
    turn.onInterrupt = async () => {
      const late = await ask('item/commandExecution/requestApproval', command(turn, { command: 'late' }))
      say(turn, `late: ${JSON.stringify(late.result)}`)
      complete(turn, 'interrupted')
    }
    say(turn, 'waiting')
  },
}

async function drawImage(turn, prompt) {
  if (prompt.includes('slow')) await later(300)
  if (prompt.includes('never')) return
  if (prompt.includes('refuse')) return complete(turn, 'failed', { message: 'refused' })
  const folder = path.join(home, 'generated_images', turn.threadId)
  fs.mkdirSync(folder, { recursive: true })
  const saved = path.join(folder, 'ig_1.png')
  fs.writeFileSync(saved, Buffer.concat([Buffer.from('89504e470d0a1a0a', 'hex'), Buffer.alloc(2000, 1)]))
  itemCompleted(turn, { type: 'imageGeneration', id: 'ig-1', status: 'completed', result: '', savedPath: saved, revisedPrompt: 'A revised prompt' })
  finish(turn)
}

const handlers = {
  initialize: () => ({ userAgent: 'fake', codexHome: home, platformFamily: 'unix', platformOs: 'linux' }),
  'account/read': () => {
    if (control().askOnRead) {
      void ask('item/commandExecution/requestApproval', { threadId: 't', turnId: 'u', itemId: 'i', startedAtMs: 0, command: 'rm' })
    }
    return {
      account: signedIn() ? { type: 'chatgpt', email: email(), planType: 'plus', workspaceName: null } : null,
      requiresOpenaiAuth: true, userId: null, workspaceRouting: null,
    }
  },
  'account/login/start': (params) => {
    const loginId = `login-${Date.now()}`
    if (control().completeLogin) {
      setTimeout(() => {
        change({ signedIn: true })
        notify('account/login/completed', { loginId, success: true, error: null })
      }, control().completeLogin)
    }
    return params.type === 'chatgptDeviceCode'
      ? { type: params.type, loginId, verificationUrl: 'https://auth.example/device', userCode: 'ABCD-1234' }
      : { type: params.type, loginId, authUrl: 'https://auth.example/authorize' }
  },
  'account/login/cancel': () => ({ status: 'canceled' }),
  'account/logout': () => {
    change({ signedIn: false })
    setTimeout(() => notify('account/updated', { authMode: null, planType: null }), 10)
    return {}
  },
  'account/rateLimits/read': () => ({
    rateLimits: {
      limitId: 'codex', planType: 'plus', rateLimitReachedType: null,
      primary: { usedPercent: 25, windowDurationMins: 300, resetsAt: 1900000000 },
      secondary: { usedPercent: 50, windowDurationMins: 10080, resetsAt: 1900500000 },
    },
    rateLimitsByLimitId: null,
  }),
  'model/list': (params) => params.cursor
    ? { data: models().slice(1), nextCursor: null }
    : { data: models().slice(0, 1), nextCursor: models().length > 1 ? 'page-2' : null },
  'skills/list': (params) => ({
    data: [{ cwd: params.cwds[0], errors: [], skills: [
      { name: 'review', description: 'Long description', shortDescription: 'Review code', path: '/skills/review/SKILL.md', enabled: true, scope: 'user' },
      { name: 'alpha', description: 'First', interface: { shortDescription: 'From the interface' }, path: '/skills/alpha/SKILL.md', enabled: true, scope: 'repo' },
      { name: 'off', description: 'Disabled', path: '/skills/off/SKILL.md', enabled: false, scope: 'user' },
    ] }],
  }),
  'thread/start': (params) => {
    const id = `thread-${process.pid}-${++threadCount}`
    threads.set(id, { params, responses: 0 })
    const effort = control().startEffort ?? params.config?.model_reasoning_effort ?? 'medium'
    loaded.set(id, effort)
    return { thread: { id }, reasoningEffort: effort }
  },
  'thread/resume': (params) => {
    if (!threads.has(params.threadId)) threads.set(params.threadId, { params, responses: control().resumedResponses ?? 0 })
    if (!loaded.has(params.threadId)) {
      loaded.set(params.threadId, control().stickyEffort ?? params.config?.model_reasoning_effort ?? 'medium')
    }
    return { thread: { id: control().resumedThread ?? params.threadId }, reasoningEffort: loaded.get(params.threadId) }
  },
  'thread/turns/list': () => ({
    data: control().listedTurns ?? [
      { id: 'turn-running', items: [], status: 'inProgress' },
      { id: 'turn-finished', items: [], status: 'completed' },
      { id: 'turn-older', items: [], status: 'failed' },
    ],
  }),
  // The copy is loaded with the fork's config alone.
  'thread/fork': (params) => {
    const id = `thread-${process.pid}-fork-${++threadCount}`
    threads.set(id, { params, responses: 0 })
    loaded.set(id, params.config?.model_reasoning_effort ?? 'medium')
    return { thread: { id } }
  },
  'thread/unsubscribe': (params) => {
    loaded.delete(params.threadId)
    return { status: 'unsubscribed' }
  },
}

function startTurn(id, params) {
  const turn = { id: `turn-${process.pid}-${++turnCount}`, threadId: params.threadId, messages: 0 }
  turns.set(turn.id, turn)
  const texts = params.input.filter((item) => item.type === 'text').map((item) => item.text)
  const text = texts.at(-1) ?? ''
  const image = threads.get(params.threadId)?.params.serviceName === 'agent_desk_images'
  const word = text.split(/\s/)[0]
  const started = () => notify('turn/started', { threadId: turn.threadId, turn: { id: turn.id, items: [], status: 'inProgress' } })
  if (word === 'early') {
    // The turn ends before the request that started it is answered.
    started()
    say(turn, 'quick')
    finish(turn)
    respond(id, { turn: { id: turn.id, items: [], status: 'inProgress' } })
    return
  }
  respond(id, { turn: { id: turn.id, items: [], status: 'inProgress' } })
  setImmediate(() => {
    if (image) return void drawImage(turn, text)
    started()
    // A notification about another turn of the thread must be ignored.
    notify('item/completed', { threadId: turn.threadId, turnId: 'someone-else', completedAtMs: 0, item: { type: 'agentMessage', id: 'stray', text: 'stray' } })
    void (scripts[word] ?? scripts.hello)(turn)
  })
}

readline.createInterface({ input: process.stdin }).on('line', (line) => {
  const message = JSON.parse(line)
  log({ in: message })
  const { id, method, params = {} } = message
  if (method === undefined) {
    asked.get(id)?.(message)
    asked.delete(id)
    return
  }
  if (id === undefined) return
  if (method === 'turn/start') return startTurn(id, params)
  if (method === 'turn/steer') {
    const turn = turns.get(params.expectedTurnId)
    if (!turn?.onSteer || turn.completed) return fail(id, 'no turn to steer')
    respond(id, { turnId: turn.id })
    turn.onSteer(params.input)
    return
  }
  if (method === 'turn/interrupt') {
    respond(id, {})
    const turn = turns.get(params.turnId)
    setImmediate(() => turn?.onInterrupt?.())
    return
  }
  if (method === 'account/rateLimits/read' && control().limitsError) return fail(id, control().limitsError)
  if (method === 'account/read' && params.refreshToken) {
    const { refreshError, afterRefresh } = control()
    if (refreshError) return fail(id, refreshError)
    if (afterRefresh) change(afterRefresh)
  }
  const handler = handlers[method]
  if (!handler) return fail(id, `unknown method ${method}`)
  respond(id, handler(params))
}).on('close', () => process.exit(0))
