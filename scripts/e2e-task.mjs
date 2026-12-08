// An ordinary task through the built UI in a headless browser, against a fake OpenAI-compatible
// server on 127.0.0.1: connect it as the local LLM in the settings → create → send → streamed
// reply → approve a tool call → stop → restart the server → continue the same conversation →
// hide the window and come back → steer a running turn and queue a follow-up → run a /goal →
// load a /skill → delegate to a subagent and watch it in the panel → ask about the task in a
// side chat. No real model is called.
//
//   npm run build && cargo build -p ad-server && node scripts/e2e-task.mjs
//
// Options: --bin <ad-server executable>  --web-dist <built UI>  --out <folder for screenshots>
// The server gets a temporary data folder (and a temporary home folder, so no personal
// instruction file is read) and free ports; everything is stopped at the end.
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { builds, isolatedEnv, openBrowser, option, removeScratch, sleep, startServer, stopServer, until } from './browser.mjs'

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'ad-e2e-task-'))
const out = option('--out', path.join(scratch, 'screenshots'))
const home = path.join(scratch, 'home')
const MODEL = 'fake-model'
const FIRST_ANSWER = 'こんにちは。偽のモデルです。'
const WRITTEN = 'hello from e2e\n'

/** Every request body the fake model received, and how many streams the client closed early. */
const requests = []
let abandoned = 0

const textOf = (message) => typeof message?.content === 'string'
  ? message.content
  : (message?.content ?? []).map((part) => part.text ?? '').join('')

/** What the fake model answers, from the last message it was sent. */
function plan(messages) {
  const last = messages.at(-1)
  if (textOf(last).includes('[Agent Desk side chat]')) return { text: 'このタスクでは調査をしていました。' }
  // A subagent's requests: it reads the file, then reports slowly.
  if (textOf(messages[0]).includes('You are a subagent delegated')) {
    if (last.role === 'tool') return { text: '子の調査が終わりました。ファイルには一行だけ書かれていました。', slow: true }
    return { tool: { name: 'read', arguments: { file_path: 'e2e.txt' } } }
  }
  if (last.role === 'tool' && textOf(last).startsWith('started subagent')) return { text: '子の結果を待ちます。' }
  if (last.role === 'tool') {
    return { text: textOf(last).includes('<goal_complete>') ? '目標を達成しました。' : 'ファイルを作成しました。' }
  }
  const asked = textOf(last)
  if (asked.startsWith('<goal_round>')) {
    // The goal was named in the message the app added to /goal.
    const told = messages.map(textOf).find((text) => text.includes("session's goal: ")).split("session's goal: ")[1]
    const args = { goal_id: told.match(/"id":"([^"]+)"/)[1], revision: Number(told.match(/"revision":(\d+)/)[1]), action: 'complete' }
    return { tool: { name: 'update_goal', arguments: args } }
  }
  if (asked.includes('[Agent Desk /goal]')) return { text: '目標に取りかかります。' }
  if (asked.includes('<skill_content')) return { text: 'スキルを読みました。' }
  if (asked.includes('Background subagent')) return { text: '調査結果をまとめました。' }
  if (asked.includes('サブエージェントで調べて')) {
    return { tool: { name: 'subagent', arguments: { description: 'e2e の調査', prompt: 'e2e の子の依頼です' } } }
  }
  if (asked.includes('ゆっくり返事')) return { text: 'ゆっくりと少しずつ返事をします。しばらくお待ちください。', slow: true }
  if (asked.includes('割り込みの指示')) return { text: '割り込みを受け取りました。' }
  if (asked.includes('予約の依頼')) return { text: '予約を受け取りました。' }
  if (asked.includes('ファイルを作って')) {
    return {
      tool: {
        name: 'write',
        arguments: { file_path: 'e2e.txt', content: WRITTEN, sandbox_permissions: 'workspace-write', justification: '頼まれたファイルを作るため' },
      },
    }
  }
  if (asked.includes('長い作業')) return { text: '作業を始めます。', hang: true }
  if (asked.includes('続きを')) return { text: '続きの返事です。' }
  if (asked.includes('隠れている間に')) return { text: '隠れている間の返事です。' }
  return { text: FIRST_ANSWER }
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
    const text = JSON.stringify(reply.tool.arguments)
    chunk({ tool_calls: [{ index: 0, id: `call_${requests.length}`, type: 'function', function: { name: reply.tool.name, arguments: text.slice(0, 20) } }] })
    chunk({ tool_calls: [{ index: 0, function: { arguments: text.slice(20) } }] })
    chunk({}, 'tool_calls', { usage })
  } else if (reply.slow) {
    // Long enough for the user to steer and queue messages meanwhile.
    let at = 0
    const timer = setInterval(() => {
      if (at < reply.text.length) {
        chunk({ content: reply.text.slice(at, at + 4) })
        at += 4
        return
      }
      clearInterval(timer)
      chunk({}, 'stop', { usage })
      response.end('data: [DONE]\n\n')
    }, 700)
    response.on('close', () => clearInterval(timer))
    return
  } else {
    // In pieces, as a model streams.
    for (let at = 0; at < reply.text.length; at += 4) chunk({ content: reply.text.slice(at, at + 4) })
    if (reply.hang) {
      response.on('close', () => { abandoned += 1 })
      return
    }
    chunk({}, 'stop', { usage })
  }
  response.end('data: [DONE]\n\n')
}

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
    answer(response, body)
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
  const personal = path.join(scratch, 'user')
  const env = isolatedEnv(personal)
  const skill = path.join(personal, '.agents', 'skills', 'e2e-skill')
  fs.mkdirSync(skill, { recursive: true })
  fs.writeFileSync(path.join(skill, 'SKILL.md'), '---\nname: e2e-skill\ndescription: e2e のためのスキル\n---\nこのスキルの本文です。\n')
  const start = () => startServer({ binary, webDist, home, env })

  server = await start()
  browser = await openBrowser(scratch, problems)
  const { evaluate, settle, rpc, click } = browser
  const shot = (name) => browser.shot(out, name)
  const shows = (text) => evaluate(`(document.querySelector('.app')?.innerText ?? '').includes(${JSON.stringify(text)})`)
  const see = async (text) => {
    await until(`"${text}" on screen`, () => shows(text))
  }
  const exists = (selector) => evaluate(`Boolean(document.querySelector(${JSON.stringify(selector)}))`)
  const press = async (selector, text = null) => {
    await until(`${selector}${text ? ` "${text}"` : ''} to click`, async () => click(selector, text))
    await settle()
  }
  /** Types into the composer as a user would, and sends with the button. */
  const say = async (text) => {
    await until('the composer', () => exists('textarea[aria-label="メッセージ"]'))
    await evaluate(`document.querySelector('textarea[aria-label="メッセージ"]').focus()`)
    await browser.send('Input.insertText', { text })
    await until('the send button', () => exists('button[aria-label="送信"]:not([disabled])'))
    await press('button[aria-label="送信"]')
  }
  const idle = () => until('the turn to end', async () => !await exists('button[aria-label="停止"]'))
  const turnCount = (selector) => evaluate(`document.querySelectorAll(${JSON.stringify(selector)}).length`)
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
  const localUrl = `http://127.0.0.1:${model.address().port}/v1`
  await press('.onboarding button')
  await press('[role="dialog"] button', 'ローカル LLM')
  await until('the local LLM card', () => exists('input[aria-label="ローカル LLM の URL"]'))
  await evaluate(`document.querySelector('input[aria-label="ローカル LLM の URL"]').focus()`)
  await browser.send('Input.insertText', { text: localUrl })
  await press('.account-card button[type="submit"]', '接続')
  await see('ローカル LLM のモデルを 1 件読み込みました')
  await shot('0-connected')
  await browser.press('Escape', 'Escape', 27)
  await until('the settings dialog to close', async () => !await exists('[role="dialog"]'))
  await see(MODEL)
  check(!await exists('.onboarding'), 'the onboarding card stayed although a model is configured')

  // Read-only, so that writing needs the user's approval.
  await press('.home-composer button.chip[title="実行モード"]')
  await until('the read-only choice', () => evaluate(`(() => {
    const item = [...document.querySelectorAll('button.menu-item')].find((el) => el.querySelector('.menu-label')?.textContent === '読み取り専用')
    item?.click()
    return Boolean(item)
  })()`))
  await settle()
  await shot('1-home')

  // Create the task and read the streamed reply.
  await say('こんにちは')
  await see(FIRST_ANSWER)
  await idle()
  await shot('2-first-reply')
  check(requests.length === 1, `expected 1 model request, got ${requests.length}`)
  const offered = (requests[0]?.tools ?? []).map((tool) => tool.function?.name)
  for (const name of ['read', 'write', 'edit']) check(offered.includes(name), `the model was not offered ${name}: ${offered}`)

  // A write that asks for wider access waits for the approval card.
  const written = path.join(home, 'my-pc', 'e2e.txt')
  await say('ファイルを作って')
  await see('この操作を許可しますか？')
  await see('頼まれたファイルを作るため')
  await shot('3-approval')
  check(!fs.existsSync(written), 'the file was written before the approval')
  await press('.approval-actions button', '許可')
  await see('ファイルを作成しました。')
  await idle()
  await shot('4-approved')
  check(fs.existsSync(written) && fs.readFileSync(written, 'utf8') === WRITTEN, 'the approved write did not produce the file')
  check(!await exists('.approval-card'), 'the approval card stayed')

  // Stop a reply that never ends.
  await say('長い作業をして')
  await see('作業を始めます。')
  await shot('5-running')
  check((await (await fetch(`http://127.0.0.1:${server.info.port}/api/ping`)).json()).busy === true, 'the server did not report itself busy')
  await press('button[aria-label="停止"]')
  await see('停止しました')
  await idle()
  await until('the model stream to be closed', () => abandoned === 1, 5_000)
  await shot('6-stopped')

  // Restart the server: the task is still there and the conversation continues.
  await browser.send('Page.navigate', { url: 'about:blank' })
  await stopServer(server, problems)
  server = null
  server = await start()
  await browser.open(server.url)
  await settle()
  await see('こんにちは')
  await press('.thread-row:not(.draft-row) .thread-button')
  await see(FIRST_ANSWER)
  await see('停止しました')
  await shot('7-restarted')
  await say('続きをお願いします')
  await see('続きの返事です。')
  await idle()
  await shot('8-continued')

  // Hidden for a while, the window watches nothing (store.ts, away): the reply reaches the screen
  // only once it is back and loads the task again.
  const hide = (hidden) => evaluate(`Object.defineProperty(document, 'hidden', { configurable: true, get: () => ${hidden} });
    document.dispatchEvent(new Event('visibilitychange'))`)
  await hide(true)
  await sleep(5_500)
  await say('隠れている間に返事をください')
  await until('the hidden reply to be asked', async () => requests.some((body) => textOf(body.messages.at(-1)).includes('隠れている間に')))
  await sleep(1_500)
  check(!await shows('隠れている間の返事です。'), 'a hidden window still got the running turn')
  await hide(false)
  await see('隠れている間の返事です。')
  await idle()
  check(await turnCount('.approval-card') === 0, 'an old approval card came back')

  const sent = requests.at(-1).messages
  const users = sent.filter((message) => message.role === 'user').map(textOf)
  for (const text of ['こんにちは', 'ファイルを作って', '長い作業をして', '続きをお願いします']) {
    check(users.some((user) => user.includes(text)), `after the restart the model did not get "${text}"`)
  }
  check(sent.some((message) => message.role === 'tool'), 'after the restart the model did not get the tool result')
  check(sent.some((message) => message.role === 'assistant' && textOf(message) === FIRST_ANSWER), 'after the restart the model did not get its first reply')
  const settings = JSON.parse(fs.readFileSync(path.join(home, 'settings.json'), 'utf8'))
  check(settings.localLlm?.baseURL === localUrl, `the local server was not saved: ${JSON.stringify(settings.localLlm)}`)
  check(settings.defaultPermissionMode === 'read-only', 'the new task did not remember its permission mode')
  const saved = fs.readdirSync(path.join(home, 'threads'))
  check(saved.length === 1 && saved[0].endsWith('.json') && !saved[0].endsWith('.live.json'), `unexpected task files: ${saved}`)

  // While a reply streams, steer one queued message into the turn and leave another queued.
  const asksFor = (text) => requests.findIndex((body) => textOf(body.messages.at(-1)).includes(text))
  await say('ゆっくり返事して')
  await see('ゆっくり')
  await say('割り込みの指示です')
  await press('.queued .steer-button', '割り込む')
  await say('予約の依頼です')
  await shot('9-queued')
  await see('割り込みを受け取りました。')
  await see('予約を受け取りました。')
  await idle()
  await shot('10-steered')
  check(!await exists('.queued'), 'a message stayed in the queue')
  const [slow, steered, followed] = ['ゆっくり返事', '割り込みの指示', '予約の依頼'].map(asksFor)
  check(slow >= 0 && steered === slow + 1 && followed === steered + 1, `unexpected order of requests: ${[slow, steered, followed]}`)

  // A local LLM is offered the goal and subagent tools only when its settings tab turns them on
  // (off by default, to keep its prompt short).
  await call('settings.update', { patch: { localLlm: { goals: true, subagents: true } } })

  // A goal runs its own rounds until the model marks it complete.
  const before = requests.length
  await say('/goal テストを通す')
  await see('目標を達成しました。')
  await idle()
  await shot('11-goal')
  check(requests.length === before + 3, `the goal took ${requests.length - before} requests`)
  const goalTools = (requests.at(-1).tools ?? []).map((tool) => tool.function?.name)
  check(goalTools.includes('update_goal') && !goalTools.includes('create_goal'), `unexpected goal tools: ${goalTools}`)

  // A /name in the message loads that skill.
  await say('/e2e-skill を使って')
  await see('スキルを読みました。')
  await idle()
  await shot('12-skill')
  check(textOf(requests.at(-1).messages.at(-1)).includes('このスキルの本文です。'), 'the model did not get the skill')

  // A subagent works while the task waits, and the panel shows what it does.
  await say('サブエージェントで調べて')
  await see('子の結果を待ちます。')
  await press('.subagent-link')
  await see('依頼内容')
  await see('読み込み')
  await shot('13-subagent')
  check(await exists('button[aria-label="停止"]'), 'the turn ended although its subagent was still working')
  await see('調査結果をまとめました。')
  await idle()
  await shot('14-subagent-done')
  await until('the finished subagent', () => exists('.subagent-badge.status-done'))
  const notice = textOf(requests.at(-1).messages.at(-1))
  check(notice.includes('Background subagent agent-1 finished') && notice.includes('ファイルには一行だけ'), `unexpected notice: ${notice}`)

  // A side chat answers about the task without adding to it.
  // The task's own turns, outside either panel.
  const taskTurns = () => evaluate(`[...document.querySelectorAll('section.turn')].filter((el) => !el.closest('.subagent-panel')).length`)
  const turnsBefore = await taskTurns()
  await press('button[aria-label="サイドチャット"]')
  await until('the side chat', () => exists('textarea[aria-label="サイドチャットへのメッセージ"]'))
  await evaluate(`document.querySelector('textarea[aria-label="サイドチャットへのメッセージ"]').focus()`)
  await browser.send('Input.insertText', { text: '何をしていましたか' })
  await press('.side-chat-composer button[aria-label="送信"]:not([disabled])')
  await see('このタスクでは調査をしていました。')
  await until('the side chat to be idle', async () => !await exists('.side-chat-composer button[aria-label="停止"]'))
  await shot('15-side-chat')
  const aside = textOf(requests.at(-1).messages.at(-1))
  check(aside.includes('<task_conversation>') && aside.endsWith('何をしていましたか'), `unexpected side chat question: ${aside.slice(-400)}`)
  check(turnsBefore > 0 && await taskTurns() === turnsBefore, 'the side chat added to the task')
  check(await turnCount('.side-chat-turns .turn') === 1, 'the side chat does not show its one turn')
  await press('.side-chat-panel button[aria-label="新しく始める"]')
  await until('an empty side chat', async () => await turnCount('.side-chat-turns .turn') === 0)
  for (const failure of rpc.refused) problems.push(`request refused: ${failure}`)

  console.log(`requests answered: ${[...rpc.called].sort().join(', ')}`)
  console.log(`model requests: ${requests.length}`)
  console.log(`screenshots: ${out}`)
} catch (error) {
  problems.push(error.stack ?? String(error))
  if (browser) {
    await browser.shot(out, 'failed').catch(() => {})
    console.error(`screenshot of the failure: ${path.join(out, 'failed.png')}`)
  }
} finally {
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
console.log('ok: connect, create, stream, approve, stop, restart, continue, steer, queue, goal, skill, subagent and side chat all worked')
