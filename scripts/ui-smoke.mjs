// Opens the built UI against a freshly built ad-server in a headless browser and fails on console
// errors, failed requests, or a `hello` frame that does not match web/src/types.ts.
//
//   npm run build && cargo build -p ad-server && node scripts/ui-smoke.mjs
//
// Options: --bin <ad-server executable>  --web-dist <built UI>  --out <folder for screenshots>
// The server gets a temporary data folder and a free port; it and the browser are stopped at the end.
// It talks to the browser over the DevTools protocol, so it needs no package of its own.
import { execFile, spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const option = (name, fallback) => {
  const at = process.argv.indexOf(name)
  return at >= 0 ? path.resolve(process.argv[at + 1]) : fallback
}
const exe = process.platform === 'win32' ? 'ad-server.exe' : 'ad-server'
const binary = option('--bin', path.resolve(root, process.env.CARGO_TARGET_DIR ?? 'target', 'debug', exe))
const webDist = option('--web-dist', path.join(root, 'web', 'dist'))
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'ad-ui-smoke-'))
const out = option('--out', path.join(scratch, 'screenshots'))
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

async function until(what, check, timeout = 20_000) {
  const deadline = Date.now() + timeout
  while (Date.now() < deadline) {
    const value = await check()
    if (value) return value
    await sleep(100)
  }
  throw new Error(`timed out waiting for ${what}`)
}

const readIfThere = (file) => {
  try {
    return fs.readFileSync(file, 'utf8')
  } catch {
    return null
  }
}

function findBrowser() {
  const candidates = process.env.UI_SMOKE_BROWSER ? [process.env.UI_SMOKE_BROWSER] : process.platform === 'win32'
    ? [['ProgramFiles(x86)', 'Microsoft/Edge/Application/msedge.exe'], ['ProgramFiles', 'Microsoft/Edge/Application/msedge.exe'], ['ProgramFiles', 'Google/Chrome/Application/chrome.exe']]
      .map(([variable, rest]) => process.env[variable] && path.join(process.env[variable], rest))
    : ['/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser', '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome']
  const found = candidates.find((file) => file && fs.existsSync(file))
  if (!found) throw new Error('no Chromium browser found; set UI_SMOKE_BROWSER')
  return found
}

/** A DevTools protocol connection: `send` for commands, `on` for events. */
async function devtools(url) {
  const socket = new WebSocket(url)
  await new Promise((resolve, reject) => {
    socket.onopen = resolve
    socket.onerror = () => reject(new Error('cannot reach the browser'))
  })
  let sequence = 0
  const pending = new Map()
  const listeners = new Map()
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data)
    if (message.id) {
      const entry = pending.get(message.id)
      pending.delete(message.id)
      if (message.error) entry.reject(new Error(message.error.message))
      else entry.resolve(message.result)
    } else listeners.get(message.method)?.(message.params)
  }
  return {
    send(method, params = {}) {
      const id = ++sequence
      socket.send(JSON.stringify({ id, method, params }))
      return new Promise((resolve, reject) => pending.set(id, { resolve, reject }))
    },
    on: (method, listener) => listeners.set(method, listener),
    close: () => socket.close(),
  }
}

/** The hello frame must be an `AppState`: tsc rejects both missing and unknown fields. */
async function typeCheckHello(state) {
  const types = path.join(root, 'web', 'src', 'types').replaceAll('\\', '/')
  fs.writeFileSync(path.join(scratch, 'hello.ts'), `import type { AppState } from '${types}'\nexport const hello: AppState = ${JSON.stringify(state, null, 2)}\n`)
  fs.writeFileSync(path.join(scratch, 'tsconfig.json'), JSON.stringify({
    compilerOptions: { strict: true, noEmit: true, target: 'ES2022', module: 'ESNext', moduleResolution: 'Bundler', skipLibCheck: true, types: [] },
    files: ['hello.ts'],
  }))
  const tsc = path.join(root, 'node_modules', 'typescript', 'bin', 'tsc')
  try {
    await promisify(execFile)(process.execPath, [tsc, '-p', path.join(scratch, 'tsconfig.json')])
    return null
  } catch (error) {
    return error.stdout || error.message
  }
}

const problems = []
/** Requests waiting for a reply, by id; the methods that were answered; and the refusals. */
const waiting = new Map()
const called = new Set()
const refused = []
let hello = null
let server = null
let browser = null
let page = null
let info = null
let serverOutput = ''

try {
  if (!fs.existsSync(binary)) throw new Error(`build the server first: ${binary} is missing`)
  if (!fs.existsSync(path.join(webDist, 'index.html'))) throw new Error('build the UI first: npm run build')
  fs.mkdirSync(out, { recursive: true })

  const home = path.join(scratch, 'home')
  server = spawn(binary, ['--no-open', '--port', '0', '--web-dist', webDist], { env: { ...process.env, AGENT_DESK_PI_HOME: home }, stdio: ['ignore', 'pipe', 'pipe'] })
  for (const stream of [server.stdout, server.stderr]) stream.on('data', (chunk) => { serverOutput += chunk })
  info = await until('server.json', () => {
    if (server.exitCode !== null) throw new Error(`the server exited: ${serverOutput}`)
    const text = readIfThere(path.join(home, 'server.json'))
    return text && JSON.parse(text)
  })

  const profile = path.join(scratch, 'browser')
  browser = spawn(findBrowser(), [
    '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`, '--no-first-run', '--no-default-browser-check',
    '--force-device-scale-factor=1', '--lang=ja', '--hide-scrollbars', '--disable-extensions', 'about:blank',
  ], { stdio: 'ignore' })
  const debugPort = await until('the browser', () => readIfThere(path.join(profile, 'DevToolsActivePort'))?.split('\n')[0])
  const target = await until('a page', async () => (await (await fetch(`http://127.0.0.1:${debugPort}/json/list`)).json()).find((entry) => entry.type === 'page'))
  page = await devtools(target.webSocketDebuggerUrl)

  page.on('Runtime.consoleAPICalled', ({ type, args }) => {
    if (['error', 'warning', 'assert'].includes(type)) problems.push(`console.${type}: ${args.map((arg) => arg.value ?? arg.description).join(' ')}`)
  })
  page.on('Runtime.exceptionThrown', ({ exceptionDetails }) => problems.push(`exception: ${exceptionDetails.exception?.description ?? exceptionDetails.text}`))
  page.on('Log.entryAdded', ({ entry }) => {
    if (['error', 'warning'].includes(entry.level)) problems.push(`log.${entry.level}: ${entry.text} ${entry.url ?? ''}`)
  })
  page.on('Network.responseReceived', ({ response }) => {
    if (response.status >= 400) problems.push(`HTTP ${response.status}: ${response.url.replace(/t=[^&]+/, 't=…')}`)
  })
  page.on('Network.loadingFailed', ({ errorText, canceled }) => {
    if (!canceled) problems.push(`request failed: ${errorText}`)
  })
  page.on('Network.webSocketFrameSent', ({ response }) => {
    const frame = JSON.parse(response.payloadData)
    waiting.set(frame.id, frame.type)
  })
  page.on('Network.webSocketFrameReceived', ({ response }) => {
    const frame = JSON.parse(response.payloadData)
    if (frame.event === 'hello') hello = frame.state
    if (frame.id === undefined) return
    const method = waiting.get(frame.id)
    waiting.delete(frame.id)
    called.add(method)
    if (!frame.ok) refused.push(`${method}: ${frame.error}`)
  })

  for (const domain of ['Page', 'Runtime', 'Log', 'Network']) await page.send(`${domain}.enable`)
  await page.send('Emulation.setDeviceMetricsOverride', { width: 1320, height: 880, deviceScaleFactor: 1, mobile: false })

  const evaluate = async (expression) => {
    const { result, exceptionDetails } = await page.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text)
    return result.value
  }
  const settle = async () => {
    await sleep(250)
    await until('replies to every request', () => waiting.size === 0, 5_000)
    await sleep(150)
  }
  const shot = async (name) => {
    const { data } = await page.send('Page.captureScreenshot', { format: 'png' })
    fs.writeFileSync(path.join(out, `${name}.png`), Buffer.from(data, 'base64'))
  }
  /** Clicks the first element matching the selector (and text); false when there is none. */
  const click = (selector, text = null) => evaluate(`(() => {
    const found = [...document.querySelectorAll(${JSON.stringify(selector)})].find((el) => ${text === null ? 'true' : `el.textContent.trim() === ${JSON.stringify(text)}`})
    found?.click()
    return Boolean(found)
  })()`)
  const need = async (selector, text) => {
    if (!await click(selector, text)) problems.push(`nothing to click: ${selector}${text ? ` "${text}"` : ''}`)
    await settle()
  }
  const escape = async () => {
    for (const type of ['keyDown', 'keyUp']) await page.send('Input.dispatchKeyEvent', { type, key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 })
    await settle()
  }
  /** Closes whatever dialog is open, and fails when the page itself is gone. */
  const closeDialog = async () => {
    if (await evaluate(`Boolean(document.querySelector('[role="dialog"]'))`)) await escape()
    if (!await evaluate(`Boolean(document.querySelector('.app .sidebar'))`)) problems.push('the app is no longer on screen')
    if (await evaluate(`Boolean(document.querySelector('[role="dialog"]'))`)) problems.push('a dialog did not close')
  }

  await page.send('Page.navigate', { url: `http://127.0.0.1:${info.port}/?t=${info.token}` })
  await until('the home screen', () => evaluate(`Boolean(document.querySelector('.home .home-composer textarea'))`))
  // Screenshots that can be compared between runs: no blinking caret, no animation.
  await evaluate(`document.head.insertAdjacentHTML('beforeend', '<style>*{caret-color:transparent!important;animation:none!important;transition:none!important}</style>')`)
  await settle()
  await shot('home')
  const homeText = await evaluate('document.body.innerText')
  fs.writeFileSync(path.join(out, 'home.txt'), homeText.replaceAll(scratch, '<scratch>'))
  if (await evaluate('location.search.includes("t=")')) problems.push('the token stayed in the address')

  await need('.onboarding button')
  const tabs = await evaluate(`[...document.querySelectorAll('.settings-tabs [role="tab"]')].map((tab) => tab.textContent.trim())`)
  if (tabs.length !== 9) problems.push(`expected 9 settings tabs, got ${tabs.length}`)
  for (const [index, label] of tabs.entries()) {
    await need('.settings-tabs [role="tab"]', label)
    await shot(`settings-${index}`)
  }
  await closeDialog()

  // The team dialog, the new-task buttons of "My PC", and the composer's menus.
  await need('.tm-button')
  await shot('team-start')
  await closeDialog()
  await need('.cl-button')
  await need('.gp-button')
  await closeDialog()
  await need('.new-task-button')
  const chips = await evaluate(`document.querySelectorAll('.home-composer button.chip').length`)
  for (let index = 0; index < chips; index++) {
    await evaluate(`document.querySelectorAll('.home-composer button.chip')[${index}]?.click()`)
    await settle()
    await shot(`composer-menu-${index}`)
    await escape()
  }
  await closeDialog()

  if (!hello) problems.push('no hello frame')
  else {
    const typeErrors = await typeCheckHello(hello)
    if (typeErrors) problems.push(`hello does not match AppState in web/src/types.ts:\n${typeErrors}`)
  }
  // A refusal is expected only from the stubs listed as Unavailable; none of these steps saves anything.
  for (const failure of refused) problems.push(`request refused: ${failure}`)

  console.log(`requests answered: ${[...called].sort().join(', ')}`)
  console.log(`screenshots: ${out}`)
} catch (error) {
  problems.push(error.stack ?? String(error))
} finally {
  if (page) {
    await Promise.race([page.send('Browser.close').catch(() => {}), sleep(3000)])
    page.close()
  }
  const exited = (child) => !child || child.exitCode !== null || child.signalCode !== null
  if (info && !exited(server)) {
    await fetch(`http://127.0.0.1:${info.port}/api/quit?t=${info.token}`, { method: 'POST' }).catch(() => {})
  }
  for (const [name, child] of [['server', server], ['browser', browser]]) {
    if (exited(child)) continue
    await until(`the ${name} to exit`, () => exited(child), 8_000).catch((error) => {
      problems.push(error.message)
      child.kill()
    })
  }
  if (server && /\b(ERROR|panicked)\b/.test(serverOutput)) problems.push(`server output:\n${serverOutput}`)
  // The browser may hold its profile for a moment after it exits. Screenshots kept inside the
  // scratch folder (no --out) stay; everything else goes.
  await sleep(500)
  const inside = path.relative(scratch, out)
  const kept = !inside.startsWith('..') && !path.isAbsolute(inside)
  for (const target of kept ? ['home', 'browser', 'hello.ts', 'tsconfig.json'].map((name) => path.join(scratch, name)) : [scratch]) {
    fs.rmSync(target, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 })
  }
}

if (problems.length) {
  console.error(`FAILED (${problems.length})\n- ${problems.join('\n- ')}`)
  process.exit(1)
}
console.log('ok: no console errors, no failed requests, hello matches AppState')
