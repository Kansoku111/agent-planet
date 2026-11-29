// An ordinary task through the built UI in a headless browser, against a fake OpenAI-compatible
// server on 127.0.0.1: connect it as the local LLM in the settings → create → send → streamed
// reply → approve a tool call → stop → restart the server → continue the same conversation. No
// real model is called.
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
import { builds, openBrowser, option, removeScratch, startServer, stopServer, until } from './browser.mjs'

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
  if (last.role === 'tool') return { text: 'ファイルを作成しました。' }
  const asked = textOf(last)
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
  fs.mkdirSync(personal)
  // Nothing from the caller's environment may point the server at another model.
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.toUpperCase().startsWith('AGENT_DESK')))
  Object.assign(env, { USERPROFILE: personal, HOME: personal })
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

  await browser.open(server.url)
  await until('the home screen', () => exists('.home .home-composer textarea'))
  await settle()

  // Connect the fake server as the local LLM in 設定 → アカウント.
  const localUrl = `http://127.0.0.1:${model.address().port}/v1`
  await press('.onboarding button')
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
console.log('ok: connect, create, stream, approve, stop, restart and continue all worked')
