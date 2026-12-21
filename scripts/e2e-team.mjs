// An agent team and a delegated task through the built UI in a headless browser, against a fake
// OpenAI-compatible server on 127.0.0.1 (connected as the local LLM): delegate a task from its
// menu → the parent writes the brief → the worker writes a file → the typed check runs → the
// result is returned to the parent → the same model gives an independent opinion in a new
// session; then start a team in the same folder → the leader spawns a
// child → the child's report reaches the leader → the team's side chat replaces the team panel,
// reads the child's conversation only through team_conversation, and switches back. No real
// model is called.
//
//   npm run build && cargo build -p ad-server && node scripts/e2e-team.mjs
//
// Options: --bin <ad-server executable>  --web-dist <built UI>  --out <folder for screenshots>
// The server gets a temporary data folder (and a temporary home folder, so no personal
// instruction file is read) and free ports; everything is stopped at the end.
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { builds, isolatedEnv, openBrowser, option, removeScratch, startServer, stopServer, until } from './browser.mjs'

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'ad-e2e-team-'))
const out = option('--out', path.join(scratch, 'screenshots'))
const home = path.join(scratch, 'home')
const MODEL = 'fake-model'
const CHECK = process.platform === 'win32'
  ? 'if (Test-Path e2e-preset.txt) { exit 0 } else { exit 1 }'
  : 'test -f e2e-preset.txt'

const requests = []
const textOf = (message) => typeof message?.content === 'string'
  ? message.content
  : (message?.content ?? []).map((part) => part.text ?? '').join('')

/** Who is asking, by what only their requests carry. */
function agentOf(messages) {
  if (messages.some((message) => textOf(message).includes('[Agent Desk side chat]'))) return 'side'
  const system = messages.filter((message) => message.role === 'system').map(textOf).join('\n')
  if (system.includes('# Agent Planet team: you are the leader')) return 'leader'
  if (system.includes('You are the worker for a human-started task preset')) return 'worker'
  if (messages.some((message) => textOf(message).includes('You are the child agent "alpha"'))) return 'child'
  return 'task'
}

const block = (value) => '```task-preset\n' + JSON.stringify(value) + '\n```'

/** What the fake model answers. */
function plan(messages) {
  const agent = agentOf(messages)
  const last = messages.at(-1)
  const asked = textOf(last)
  if (agent === 'side') {
    if (last.role === 'tool') return { text: 'alpha は 3 件と報告していました。' }
    return { tool: { name: 'team_conversation', arguments: { member: 'alpha' } } }
  }
  if (agent === 'child') return { text: '子の報告: 3 件でした。' }
  if (agent === 'worker') {
    const input = messages.map(textOf).join('\n')
    const opinion = input.includes('opinion worker')
    if (!opinion && last.role !== 'tool') return { tool: { name: 'write', arguments: { file_path: 'e2e-preset.txt', content: 'from the worker\n' } } }
    const id = input.match(/"requestId":"([0-9a-f-]{36})"/)[1]
    const summary = opinion ? '内容に問題はありません。' : 'e2e-preset.txt を作りました。'
    const result = { version: 1, requestId: id, status: 'complete', remaining: '', blocker: '', summary }
    return { text: `${summary}\n${block(result)}` }
  }
  if (agent === 'leader') {
    if (last.role === 'tool') return { text: 'alpha の報告を待ちます。' }
    if (asked.includes('[Agent Desk チーム]')) return { text: 'チームの結果をまとめました。' }
    return {
      tool: {
        name: 'mcp__agent-team__spawn',
        arguments: { name: 'alpha', title: 'e2e の子の仕事', task: '数を数えてください', provider: 'local' },
      },
    }
  }
  const preset = asked.match(/\[Agent Desk: (子に委託|独立レビュー) \/ ([0-9a-f-]{36})\]/)
  if (preset) {
    const kind = preset[1] === '子に委託' ? 'delegate' : 'review'
    const brief = { version: 1, requestId: preset[2], kind, status: 'ready', brief: kind === 'delegate' ? 'e2e-preset.txt を作る' : 'e2e-preset.txt を評価する', questions: '' }
    return { text: `指示をまとめました。\n${block(brief)}` }
  }
  if (asked.startsWith('[Agent Desk: 引き継ぎ /')) return { text: '設計相談中。実装は未承認です。' }
  if (asked.includes('[Agent Desk: 子に委託の結果')) return { text: '委託の結果を受け取りました。' }
  return { text: 'こんにちは。偽のモデルです。' }
}

function answer(response, body) {
  const reply = plan(body.messages)
  response.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' })
  const chunk = (delta, finish = null, extra = {}) => response.write(`data: ${JSON.stringify({
    id: `chatcmpl-${requests.length}`, object: 'chat.completion.chunk', model: MODEL,
    choices: [{ index: 0, delta, finish_reason: finish }], ...extra,
  })}\n\n`)
  const usage = { prompt_tokens: 120, completion_tokens: 12, total_tokens: 132 }
  chunk({ role: 'assistant', content: '' })
  if (reply.tool) {
    chunk({ tool_calls: [{ index: 0, id: `call_${requests.length}`, type: 'function', function: { name: reply.tool.name, arguments: JSON.stringify(reply.tool.arguments) } }] })
    chunk({}, 'tool_calls', { usage })
  } else {
    for (let at = 0; at < reply.text.length; at += 8) chunk({ content: reply.text.slice(at, at + 8) })
    chunk({}, 'stop', { usage })
  }
  response.end('data: [DONE]\n\n')
}

/** The worker waits here, so the sidebar can be checked while only the child works. */
let releaseHandoff
const handoffGate = new Promise((resolve) => { releaseHandoff = resolve })
let releaseWorker
const workerGate = new Promise((resolve) => { releaseWorker = resolve })

const model = http.createServer((request, response) => {
  let raw = ''
  request.setEncoding('utf8')
  request.on('data', (part) => { raw += part })
  request.on('end', () => {
    if (request.method === 'GET' && request.url === '/v1/models') {
      response.writeHead(200, { 'content-type': 'application/json' })
      response.end(JSON.stringify({ data: [{ id: MODEL, context_length: 100_000 }] }))
      return
    }
    if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
      response.writeHead(404).end()
      return
    }
    const body = JSON.parse(raw)
    requests.push(body)
    if (agentOf(body.messages) === 'worker') void workerGate.then(() => answer(response, body))
    else if (textOf(body.messages.at(-1)).startsWith('[Agent Desk: 引き継ぎ /')) void handoffGate.then(() => answer(response, body))
    else answer(response, body)
  })
})

const problems = []
let server = null
let browser = null

const check = (condition, message) => {
  if (!condition) problems.push(message)
}

try {
  const { binary, webDist } = builds()
  fs.mkdirSync(out, { recursive: true })
  await new Promise((resolve) => model.listen(0, '127.0.0.1', resolve))
  const env = isolatedEnv(path.join(scratch, 'user'))
  server = await startServer({ binary, webDist, home, env })
  browser = await openBrowser(scratch, problems)
  const { evaluate, settle, rpc, click } = browser
  const shot = (name) => browser.shot(out, name)
  const shows = (text) => evaluate(`(document.querySelector('.app')?.innerText ?? '').includes(${JSON.stringify(text)})`)
  const see = async (text) => { await until(`"${text}" on screen`, () => shows(text)) }
  const exists = (selector) => evaluate(`Boolean(document.querySelector(${JSON.stringify(selector)}))`)
  const press = async (selector, text = null) => {
    await until(`${selector}${text ? ` "${text}"` : ''} to click`, async () => click(selector, text))
    await settle()
  }
  const type = async (selector, text) => {
    await until(selector, () => exists(selector))
    await evaluate(`document.querySelector(${JSON.stringify(selector)}).focus()`)
    await browser.send('Input.insertText', { text })
  }
  const say = async (text) => {
    await type('textarea[aria-label="メッセージ"]', text)
    await until('the send button', () => exists('button[aria-label="送信"]:not([disabled])'))
    await press('button[aria-label="送信"]')
  }
  const idle = () => until('the turn to end', async () => !await exists('button[aria-label="停止"]'))
  /** A request of this script's own, over a socket of the page (the server checks its origin). */
  let sequence = 900_000
  const call = (method, params) => {
    const frame = { id: ++sequence, type: method, ...params }
    return evaluate(`new Promise((resolve, reject) => {
      const socket = new WebSocket(location.origin.replace(/^http/, 'ws') + '/ws?t=' + ${JSON.stringify(server.info.token)})
      socket.onmessage = ({ data }) => {
        const reply = JSON.parse(data)
        if (reply.event === 'hello') return socket.send(${JSON.stringify(JSON.stringify(frame))})
        if (reply.id !== ${frame.id}) return
        socket.close()
        reply.ok ? resolve(reply.result) : reject(new Error(reply.error))
      }
      socket.onerror = () => reject(new Error('cannot connect'))
    })`)
  }

  await browser.open(server.url)
  await until('the home screen', () => exists('.home .home-composer textarea'))
  await settle()

  // Connect the fake server as the local LLM in 設定 → ローカル LLM.
  await press('.onboarding button')
  await press('[role="dialog"] button', 'ローカル LLM')
  await type('input[aria-label="ローカル LLM の URL"]', `http://127.0.0.1:${model.address().port}/v1`)
  await press('.account-card button[type="submit"]', '接続')
  await see('ローカル LLM のモデルを 1 件読み込みました')
  await browser.press('Escape', 'Escape', 27)
  await until('the settings dialog to close', async () => !await exists('[role="dialog"]'))
  await see(MODEL)

  // The choices the start screens come up with. The local model has no reasoning levels.
  await until('the local model in the catalog', () => rpc.hello?.catalog)
  const value = JSON.stringify(['local-llm', MODEL])
  await call('settings.update', {
    patch: {
      taskPresets: { delegate: { model: value, effort: '' }, reviewSelected: { model: value, effort: '' } },
      agentTeams: { leaderProvider: 'local', rpiLeader: { provider: 'local', model: MODEL, effort: null }, models: [{ provider: 'local', model: MODEL, effort: null }] },
    },
  })
  await settle()

  // An ordinary task, the parent of the delegation.
  await type('.home-composer textarea', 'こんにちは')
  await press('button[aria-label="送信"]:not([disabled])')
  await see('こんにちは。偽のモデルです。')
  await idle()
  await shot('1-task')

  // A handoff creates an idle session. Opening the note must not send it to a model.
  const before = requests.length
  await press('.main-header button.button.ghost', '開く')
  await press('button.menu-item .menu-label', '新しいセッションに引き継ぐ')
  await until('the current model in the handoff dialog', () => evaluate(`document.querySelector('.handoff-model')?.innerText.includes('${MODEL}')`))
  await shot('1b-handoff')
  // Don't wait for all RPC replies: handoff.create is still in flight.
  await until('start handoff', () => click('.modal-actions button.primary', '引き継ぐ'))
  await until('close while writing', () => click('.modal-actions button', '閉じる'))
  await until('reopen the menu', () => click('.main-header button.button.ghost', '開く'))
  await until('no duplicate handoff while writing', () => evaluate(`[...document.querySelectorAll('button.menu-item:disabled .menu-label')].some(el => el.innerText.includes('引き継ぎ文を作成中'))`))
  await browser.press('Escape', 'Escape', 27)
  releaseHandoff()
  await press('.handoff-next button', '引き継ぎ先を開く')
  await press('.handoff-note button', '引き継ぎ内容')
  await see('設計相談中。実装は未承認です。')
  await shot('1c-handoff-note')
  check(requests.length === before + 1, 'the new session did not wait for the user')
  await say('相談を続けて')
  await see('こんにちは。偽のモデルです。')
  await idle()
  const first = requests.at(-1).messages.filter((message) => message.role === 'user').map(textOf)
  check(first.length === 1 && first[0].includes('実装は未承認です。') && first[0].includes('相談を続けて'), 'missing initial handoff context')
  await press('.handoff-note button', '前のセッション')
  await press('.handoff-next button', '引き継ぎ先を開く')
  await see('相談を続けて')
  await press('.handoff-note button', '前のセッション')

  // 開く → 子に委託, with a check typed in.
  await press('.main-header button.button.ghost', '開く')
  await until('the delegate menu item', () => evaluate(`(() => {
    const item = [...document.querySelectorAll('button.menu-item')].find((el) => el.querySelector('.menu-label')?.textContent === '子に委託')
    item?.click()
    return Boolean(item)
  })()`))
  await settle()
  await evaluate(`document.querySelector('.preset-form details').open = true`)
  await type('.preset-form input[placeholder="例: npm test"]', CHECK)
  await until('the start button', () => exists('.preset-form button.primary:not([disabled])'))
  await shot('2-delegate-dialog')
  await press('.preset-form button.primary')
  await until('the worker to start', () => evaluate(`document.querySelector('.main-header .terminal-status')?.textContent === '作業中'`))
  await until('the parent row to spin while its child works', () => exists('.thread-row:not(.draft-row) [aria-label="子が作業中"]'))
  await shot('2b-child-working')
  releaseWorker()
  await see('完了')
  await see('e2e-preset.txt を作りました。')
  await shot('3-delegate-done')
  const written = path.join(home, 'my-pc', 'e2e-preset.txt')
  check(fs.existsSync(written), 'the worker did not write its file')
  const worker = requests.find((body) => agentOf(body.messages) === 'worker')
  check(worker && !worker.messages.some((message) => textOf(message).includes('こんにちは。偽のモデルです。')), 'the worker got the parent conversation')

  await press('.preset-view-actions button.button', '詳細')
  await until('the result dialog', () => exists('.preset-result'))
  await see('検証: 成功')
  await evaluate(`document.querySelectorAll('.preset-result details').forEach((el) => { el.open = true })`)
  await see('+from the worker')
  await shot('4-result')
  await press('.preset-result button.primary', '本セッションに渡す')
  await see('送信済み')
  await browser.press('Escape', 'Escape', 27)
  await until('the report to reach the parent', () => requests.some((body) => agentOf(body.messages) === 'task'
    && textOf(body.messages.at(-1)).includes('[Agent Desk: 子に委託の結果')))
  await press('.subagent-panel .team-card', '親こんにちは')
    .catch(() => press('.thread-row:not(.draft-row) .thread-button'))
  await see('委託の結果を受け取りました。')
  await idle()
  await shot('5-returned')

  // Independent review with the one local model that both the parent and the delegate used.
  await press('.main-header button.button.ghost', '開く')
  await press('button.menu-item .menu-label', '独立レビュー')
  await press('.preset-form button.primary:not([disabled])', '始める')
  await see('内容に問題はありません。')
  await until('the opinion to reach the parent', () => requests.some((body) => agentOf(body.messages) === 'task'
    && textOf(body.messages.at(-1)).includes('[Agent Desk: 独立レビューの結果')))

  // A team in the same folder: the leader spawns a child and hears its report.
  await press('button[aria-label$="でエージェントチームを始める"]')
  await until('the team dialog', () => exists('.team-start-modal button.primary:not([disabled])'))
  await shot('6-team-dialog')
  await press('.team-start-modal button.primary', '始める')
  await until('the leader to open', () => exists('textarea[aria-label="メッセージ"]'))
  await until('the team dialog to close', async () => !await exists('.team-start-modal'))
  await say('チームで調べて')
  await see('チームの結果をまとめました。')
  await idle()
  await shot('7-team')
  await see('e2e の子の仕事')
  const leader = requests.find((body) => agentOf(body.messages) === 'leader')
  const offered = (leader?.tools ?? []).map((tool) => tool.function?.name)
  check(offered.includes('mcp__agent-team__spawn'), `the leader was not offered the team tools: ${offered}`)
  const child = requests.find((body) => agentOf(body.messages) === 'child')
  check(child && !(child.tools ?? []).some((tool) => tool.function?.name.startsWith('mcp__agent-team__')), 'the child got the team tools')
  const heard = requests.filter((body) => agentOf(body.messages) === 'leader').map((body) => textOf(body.messages.at(-1)))
  check(heard.some((text) => text.includes('子の報告: 3 件でした。')), 'the leader did not get the report')

  // The team's side chat: it replaces the team panel on the right, asks about the whole team,
  // reads alpha's conversation only through team_conversation, and leaves the main chat alone.
  await until('the team panel', () => exists('.team-panel'))
  await press('button[aria-label="サイドチャット"]')
  await until('the team side chat', () => exists('.side-chat-panel'))
  await until('the team panel to give way to the side chat', async () => !await exists('.team-panel'))
  check(await evaluate(`document.querySelector('textarea[aria-label="サイドチャットへのメッセージ"]')?.placeholder === 'このチームについて質問…'`), 'the side chat is not the team one')
  check(await evaluate(`document.querySelector('.side-chat-panel')?.innerText.includes('${MODEL}')`), 'the side chat has no model choice')
  await shot('8-team-side-chat')
  await type('textarea[aria-label="サイドチャットへのメッセージ"]', 'チームの状況は？')
  await until('the team side chat send button', () => exists('.side-chat-panel button[aria-label="送信"]:not([disabled])'))
  await press('.side-chat-panel button[aria-label="送信"]')
  await see('alpha は 3 件と報告していました。')
  await until('the team side chat to finish', async () => !await exists('.side-chat-panel button[aria-label="停止"]'))
  await shot('9-team-side-chat-answer')
  const sideRequests = requests.filter((body) => agentOf(body.messages) === 'side')
  check(sideRequests.length === 2, `the side chat did not call its tool once and answer: ${sideRequests.length}`)
  const sideTools = (sideRequests[0]?.tools ?? []).map((tool) => tool.function?.name)
  check(sideTools.includes('team_conversation'), `the side chat was not offered team_conversation: ${sideTools}`)
  check(!sideTools.some((name) => name.startsWith('mcp__agent-team__')), `the side chat was offered team tools: ${sideTools}`)
  const sideAsked = (sideRequests[0]?.messages ?? []).filter((message) => message.role === 'user').map(textOf).join('\n')
  check(sideAsked.includes('<team_status') && sideAsked.includes('e2e の子の仕事'), 'the team status was not in the question')
  check(sideAsked.includes('<leader_conversation>') && sideAsked.includes('チームの結果をまとめました。'), 'the leader conversation was not in the question')
  check(!sideAsked.includes('数を数えてください'), 'the child conversation was sent with the question instead of read on demand')
  const sideRead = (sideRequests[1]?.messages ?? []).map(textOf).join('\n')
  check(sideRead.includes('Conversation of child "alpha"') && sideRead.includes('数を数えてください'), 'team_conversation did not read alpha on demand')
  const undisturbed = requests.filter((body) => ['leader', 'child'].includes(agentOf(body.messages)))
  check(undisturbed.every((body) => !body.messages.some((message) => textOf(message).includes('チームの状況は？'))), 'the team conversations received the side-chat question')
  await press('button[aria-label="チームのパネルを開く"]')
  await until('the team panel to return', () => exists('.team-panel'))
  await until('the side chat to close', async () => !await exists('.side-chat-panel'))
  const mainText = await evaluate(`document.querySelector('.thread-view')?.innerText ?? ''`)
  check(!mainText.includes('チームの状況は？') && !mainText.includes('alpha は 3 件と報告していました。'), 'the side chat was mixed into the leader conversation')
  await shot('10-team-side-chat-switched-back')

  for (const failure of rpc.refused) problems.push(`request refused: ${failure}`)
  console.log(`requests answered: ${[...rpc.called].filter(Boolean).sort().join(', ')}`)
  console.log(`model requests: ${requests.length}`)
  console.log(`screenshots: ${out}`)
} catch (error) {
  problems.push(error.stack ?? String(error))
  if (browser) {
    await browser.shot(out, 'failed').catch(() => {})
    console.error(`screenshot of the failure: ${path.join(out, 'failed.png')}`)
  }
} finally {
  releaseHandoff()
  await browser?.close()
  await stopServer(server, problems)
  model.closeAllConnections()
  model.close()
  // A failed run keeps its screenshots.
  await removeScratch(scratch, out, ['home', 'user', 'browser'])
}

if (problems.length) {
  console.error(`FAILED (${problems.length})\n- ${problems.join('\n- ')}`)
  process.exit(1)
}
console.log('ok: handoff, delegate, check, diff, return to the parent, same-model review, team start, spawn, report and team side chat all worked')
