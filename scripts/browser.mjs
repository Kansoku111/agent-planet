// What the headless browser checks (ui-smoke.mjs, e2e-task.mjs) share: starting ad-server on a
// temporary data folder, a headless Chromium driven over the DevTools protocol, and stopping both.
// No package of its own is needed.
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

export const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')

export const option = (name, fallback) => {
  const at = process.argv.indexOf(name)
  return at >= 0 ? path.resolve(process.argv[at + 1]) : fallback
}

const exe = process.platform === 'win32' ? 'ad-server.exe' : 'ad-server'
/** `--bin` and `--web-dist`, or the builds of this repository. */
export function builds() {
  const binary = option('--bin', path.resolve(root, process.env.CARGO_TARGET_DIR ?? 'target', 'debug', exe))
  const webDist = option('--web-dist', path.join(root, 'web', 'dist'))
  if (!fs.existsSync(binary)) throw new Error(`build the server first: ${binary} is missing`)
  if (!fs.existsSync(path.join(webDist, 'index.html'))) throw new Error('build the UI first: npm run build')
  return { binary, webDist }
}

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

export async function until(what, check, timeout = 20_000) {
  const deadline = Date.now() + timeout
  while (Date.now() < deadline) {
    const value = await check()
    if (value) return value
    await sleep(100)
  }
  throw new Error(`timed out waiting for ${what}`)
}

export const readIfThere = (file) => {
  try {
    return fs.readFileSync(file, 'utf8')
  } catch {
    return null
  }
}

const exited = (child) => !child || child.exitCode !== null || child.signalCode !== null

async function waitForExit(name, child, problems) {
  if (exited(child)) return
  await until(`the ${name} to exit`, () => exited(child), 8_000).catch((error) => {
    problems.push(error.message)
    child.kill()
  })
}

/**
 * The caller's environment without anything that could point the server at the user's own
 * data: no AGENT_DESK or AGENT_PLANET settings (a check run inside Agent Planet inherits
 * that app's), and `user` as the home folder, so no personal skill or
 * instruction file is read. APPDATA too: the app's default data folder is there.
 * And no Claude Code: the server would run the `claude` on the PATH (team.claudeAuth).
 */
export function isolatedEnv(user) {
  fs.mkdirSync(user, { recursive: true })
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([name]) => !/^AGENT_(DESK|PLANET)/i.test(name) && name.toUpperCase() !== 'DSH_AGENTS_HOME'))
  return { ...env, USERPROFILE: user, HOME: user, APPDATA: path.join(user, 'AppData', 'Roaming'), XDG_CONFIG_HOME: path.join(user, '.config'), AGENT_PLANET_CLAUDE: path.join(user, 'no-claude') }
}

/** Starts ad-server on a free port with `home` as its data folder. */
export async function startServer({ binary, webDist, home, env }) {
  const server = { output: '', info: null }
  server.child = spawn(binary, ['--no-open', '--port', '0', '--web-dist', webDist], {
    env: { ...env, AGENT_PLANET_HOME: home },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  for (const stream of [server.child.stdout, server.child.stderr]) stream.on('data', (chunk) => { server.output += chunk })
  try {
    server.info = await until('server.json', () => {
      if (exited(server.child)) throw new Error(`the server exited: ${server.output}`)
      const text = readIfThere(path.join(home, 'server.json'))
      const info = text && JSON.parse(text)
      // A file left by an earlier run would carry another process.
      return info?.pid === server.child.pid && info
    })
  } catch (error) {
    server.child.kill()
    throw error
  }
  server.url = `http://127.0.0.1:${server.info.port}/?t=${server.info.token}`
  return server
}

export async function stopServer(server, problems) {
  if (!server) return
  if (!exited(server.child)) {
    await fetch(`http://127.0.0.1:${server.info.port}/api/quit?t=${server.info.token}`, { method: 'POST' }).catch(() => {})
    await waitForExit('server', server.child, problems)
  }
  if (/\b(ERROR|panicked)\b/.test(server.output)) problems.push(`server output:\n${server.output}`)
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

/**
 * A headless browser with one page. Console errors, exceptions, failed requests go to `problems`;
 * `rpc` records the page's requests over the WebSocket.
 */
export async function openBrowser(scratch, problems) {
  const profile = path.join(scratch, 'browser')
  const child = spawn(findBrowser(), [
    '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`, '--no-first-run', '--no-default-browser-check',
    '--force-device-scale-factor=1', '--lang=ja', '--hide-scrollbars', '--disable-extensions', 'about:blank',
  ], { stdio: 'ignore' })
  let page = null
  const close = async () => {
    if (page) {
      await Promise.race([page.send('Browser.close').catch(() => {}), sleep(3000)])
      page.close()
    }
    await waitForExit('browser', child, problems)
  }
  try {
    const debugPort = await until('the browser', () => readIfThere(path.join(profile, 'DevToolsActivePort'))?.split('\n')[0])
    const target = await until('a page', async () => (await (await fetch(`http://127.0.0.1:${debugPort}/json/list`)).json()).find((entry) => entry.type === 'page'))
    page = await devtools(target.webSocketDebuggerUrl)
  } catch (error) {
    await close()
    throw error
  }

  /** Requests waiting for a reply, by id; the methods that were answered; and the refusals. */
  const rpc = { waiting: new Map(), called: new Set(), refused: [], hello: null }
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
    rpc.waiting.set(frame.id, frame.type)
  })
  page.on('Network.webSocketFrameReceived', ({ response }) => {
    const frame = JSON.parse(response.payloadData)
    if (frame.event === 'hello') rpc.hello = frame.state
    // Events about an agent or a side chat carry an `id` of their own, a string.
    if (typeof frame.id !== 'number') return
    const method = rpc.waiting.get(frame.id)
    rpc.waiting.delete(frame.id)
    rpc.called.add(method)
    if (!frame.ok) rpc.refused.push(`${method}: ${frame.error}`)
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
    await until('replies to every request', () => rpc.waiting.size === 0, 5_000)
    await sleep(150)
  }
  return {
    rpc,
    evaluate,
    settle,
    send: (method, params) => page.send(method, params),
    async shot(out, name) {
      const { data } = await page.send('Page.captureScreenshot', { format: 'png' })
      fs.writeFileSync(path.join(out, `${name}.png`), Buffer.from(data, 'base64'))
    },
    /** Clicks the first element matching the selector (and text); false when there is none. */
    click: (selector, text = null) => evaluate(`(() => {
      const found = [...document.querySelectorAll(${JSON.stringify(selector)})].find((el) => ${text === null ? 'true' : `el.textContent.trim() === ${JSON.stringify(text)}`})
      found?.click()
      return Boolean(found)
    })()`),
    async press(key, code, keyCode) {
      for (const type of ['keyDown', 'keyUp']) await page.send('Input.dispatchKeyEvent', { type, key, code, windowsVirtualKeyCode: keyCode })
    },
    /** Opens the app and waits for the home screen. */
    async open(url) {
      rpc.waiting.clear()
      await page.send('Page.navigate', { url })
      await until('the app', () => evaluate(`Boolean(document.querySelector('.app .sidebar'))`))
      // Screenshots that can be compared between runs: no blinking caret, no animation.
      await evaluate(`document.head.insertAdjacentHTML('beforeend', '<style>*{caret-color:transparent!important;animation:none!important;transition:none!important}</style>')`)
    },
    close,
  }
}

/** Removes the scratch folder; screenshots kept inside it (no `--out`) stay. */
export async function removeScratch(scratch, out, own) {
  // The browser may hold its profile for a moment after it exits.
  await sleep(500)
  const inside = path.relative(scratch, out)
  const kept = !inside.startsWith('..') && !path.isAbsolute(inside)
  for (const target of kept ? own.map((name) => path.join(scratch, name)) : [scratch]) {
    fs.rmSync(target, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 })
  }
}
