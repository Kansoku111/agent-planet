// A real browser on a throwaway profile, never the app's data or a provider.
// node scripts/browser-check.mjs --bin .../ad-server.exe --product brave [--visible] [--legacy]
import { spawn, execFileSync } from 'node:child_process'
import { once } from 'node:events'
import { createServer } from 'node:http'
import { createInterface } from 'node:readline'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { isolatedEnv, option, root, sleep, until } from './browser.mjs'

const argv = process.argv.slice(2)
const arg = (name, fallback) => argv.includes(name) ? argv[argv.indexOf(name) + 1] : fallback
const binary = option('--bin', path.join(root, 'target/release/ad-server.exe'))
const product = arg('--product', 'brave')
const visible = argv.includes('--visible')
const legacy = argv.includes('--legacy')
const dir = path.join(root, 'target')
const expected = JSON.parse(fs.readFileSync(path.join(root, 'crates/ad-browser/src/tools.json')))
const relative = {
  chrome: 'Google/Chrome/Application/chrome.exe',
  brave: 'BraveSoftware/Brave-Browser/Application/brave.exe',
  edge: 'Microsoft/Edge/Application/msedge.exe',
}[product]
const program = ['ProgramFiles', 'ProgramFiles(x86)', 'LOCALAPPDATA'].map(k => path.join(process.env[k] || '', relative)).find(f => fs.existsSync(f))
assert(program && fs.existsSync(binary), `Missing ${product} or ${binary}`)
const page = `<!doctype html><html lang="ja"><meta charset="utf-8"><title>ap-test</title><body><input aria-label="名前"><button style="color:green" onclick="document.querySelector('output').textContent='結果:'+document.querySelector('input').value; window.n=(window.n||0)+1">送信</button><output></output><select aria-label="選択"><option>A</option><option>B</option></select><input aria-label="有効" type="checkbox"><input type="file" aria-label="添付"><button onclick="document.querySelector('[type=file]').click()">開く</button><script>console.log('local-ready')</script></body></html>`
const http = createServer((req, res) => { res.setHeader('Content-Type', 'text/html; charset=utf-8'); res.end(page) })
http.listen(0, '127.0.0.1'); await once(http, 'listening')
const url = `http://127.0.0.1:${http.address().port}/`
const text = result => result.content.filter(c => c.type === 'text').map(c => c.text).join('\n')
const locate = (snap, label) => {
  const line = snap.split('\n').find(l => l.includes(label))
  assert(line, `missing ${label}: ${snap.slice(0, 700)}`)
  return line.match(/uid=([^ ]+)/)[1]
}

async function client(folder, children) {
  const env = isolatedEnv(path.join(folder, 'env'))
  // Edge needs the two Windows known folders to validate --user-data-dir.
  env.LOCALAPPDATA = path.join(env.USERPROFILE, 'AppData', 'Local')
  for (const d of [env.LOCALAPPDATA, env.APPDATA]) fs.mkdirSync(d, { recursive: true })
  if (legacy) env.AGENT_PLANET_CHROME = program
  if (argv.includes('--no-node')) env.AGENT_PLANET_NODE = path.join(folder, 'missing')
  const args = ['mcp', 'chrome', '--state', path.join(folder, 'state.json'), '--profile', path.join(folder, 'profile'), '--workspace', folder]
  if (!legacy) args.push('--browser', product)
  if (!visible) args.push('--headless')
  const child = spawn(binary, args, { env, cwd: folder, stdio: ['pipe', 'pipe', 'inherit'] })
  children.push(child)
  let seq = 0
  const pending = new Map()
  createInterface({ input: child.stdout }).on('line', line => {
    const obj = JSON.parse(line)
    pending.get(obj.id)?.(obj)
    pending.delete(obj.id)
  })
  child.on('exit', () => { for (const cb of pending.values()) cb({ error: { message: 'MCP exited' } }) })
  function send(message) { child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n') }
  async function request(method, params = {}) {
    const id = ++seq
    const result = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => { pending.delete(id); reject(Error(`timeout ${method} ${params.name}`)) }, 85000)
      pending.set(id, r => { clearTimeout(timer); resolve(r) })
      send({ method, params, id })
    })
    if (result.error) throw Error(result.error.message)
    return result.result
  }
  await request('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'ap-check', version: '1' } })
  send({ method: 'notifications/initialized' })
  const list = await request('tools/list')
  assert.deepEqual(list.tools.map(t => [t.name, t.inputSchema]), expected.map(t => [t.name, t.inputSchema]))
  const call = async (name, args = {}, error = false) => {
    const result = await request('tools/call', { name, arguments: args })
    assert.equal(!!result.isError, error, `${name}: ${text(result).slice(0, 450)}`)
    return result
  }
  function cancelWait(pageId) {
    // JSON-RPC permits no response to a cancelled request. A subsequent list/close must still work.
    const id = ++seq
    send({ id, method: 'tools/call', params: { name: 'wait_for', arguments: { pageId, text: ['never'], timeout: 5000 } } })
    return () => send({ method: 'notifications/cancelled', params: { requestId: id, reason: 'test' } })
  }
  return { call, child, cancelWait }
}
// State is unique to this run. Do not close anything after the port was reused.
async function cleanup(folder, children) {
  for (const child of children) if (child.exitCode === null) child.stdin.end()
  await until('stdio shutdown', () => children.every(c => c.exitCode !== null || c.signalCode))
  const state = path.join(folder, 'state.json')
  if (fs.existsSync(state)) {
    const { port, endpoint } = JSON.parse(fs.readFileSync(state))
    const version = () => fetch(`http://127.0.0.1:${port}/json/version`, { signal: AbortSignal.timeout(1000) }).then(r => r.json()).catch(() => null)
    const info = await version()
    if (info) {
      const socket = new URL(info.webSocketDebuggerUrl)
      assert.equal(socket.host, `127.0.0.1:${port}`)
      if (endpoint) assert.equal(socket.pathname, endpoint)
      const ws = new WebSocket(socket)
      await once(ws, 'open')
      ws.send(JSON.stringify({ id: 1, method: 'SystemInfo.getProcessInfo' }))
      const [e] = await once(ws, 'message'); const pid = JSON.parse(e.data).result.processInfo.find(p => p.type === 'browser').id
      assert(Number.isSafeInteger(pid) && pid > 0)
      const proc = execFileSync('pwsh', ['-NoProfile', '-Command', `(Get-CimInstance Win32_Process -Filter 'ProcessId=${pid}').CommandLine`], { encoding: 'utf8' })
      if (!proc.includes(path.basename(folder))) { ws.close(); throw Error('not our browser') }
      ws.send(JSON.stringify({ id: 2, method: 'Browser.close' })); await once(ws, 'close')
      await until('browser shutdown', async () => !await version())
    }
  }
  fs.rmSync(folder, { recursive: true, maxRetries: 12, retryDelay: 75 })
}
async function sample({ call }) {
  const result = await call('navigate_page', { pageId: 1, url })
  const snap = text(await call('take_snapshot', { pageId: 1 }))
  const input = locate(snap, '名前'), button = locate(snap, '送信')
  await call('fill', { pageId: 1, uid: input, value: 'あいう' })
  await call('click', { pageId: 1, uid: button })
  await call('wait_for', { pageId: 1, text: ['結果:あいう'] })
  const image = await call('take_screenshot', { pageId: 1 })
  assert(image.content.some(c => c.type === 'image' && c.mimeType === 'image/jpeg'))
  const error = await call('click', { pageId: 1, uid: 'unknown' }, true)
  assert(text(result).includes('ap-test') && text(error).length)
  console.log('PASS', product, visible ? 'visible' : 'headless', 'form + image + bad UID')
}
async function complete({ call }, folder) {
  const doIt = async (name, args = {}, error = false) => text(await call(name, { pageId: 1, ...args }, error))
  const evaluate = fn => doIt('evaluate_script', { function: fn, waitForStableDom: false })
  assert.match(await doIt('list_pages'), /1: ap-test/)
  await doIt('resize_page', { width: 1200, height: 750 })
  const snap = await doIt('take_snapshot')
  const uid = locate(snap, '名前'), button = locate(snap, '送信'), file = locate(snap, '添付')
  await doIt('fill_form', { elements: [{ uid, value: 'ABC' }, { uid: locate(snap, '選択'), value: 'B' }, { uid: locate(snap, '有効'), value: 'true' }] })
  await doIt('hover', { uid: button })
  assert.match(await doIt('get_css_styles', { uid: button }), /green/)
  assert.match(await doIt('evaluate_script', { function: 'e=>e.value', args: [uid] }), /ABC/)
  assert.match(await evaluate(`()=>document.querySelector('select').value+document.querySelector('[type=checkbox]').checked`), /Btrue/)
  await doIt('click', { uid })
  await doIt('press_key', { key: 'Control+a' })
  await doIt('type_text', { text: '日本語' })
  assert.match(await evaluate(`()=>document.querySelector('input').value`), /日本語/)
  await doIt('drag', { from_uid: uid, to_uid: button })
  await doIt('take_screenshot', { uid: button, format: 'png', filePath: 'btn.png' })
  assert.equal(fs.readFileSync(path.join(folder, 'btn.png'))[1], 80)
  await doIt('upload_file', { uid: file, filePaths: ['btn.png'] })
  assert.match(await evaluate(`()=>document.querySelector('[type=file]').files[0].name`), /btn.png/)
  await doIt('upload_file', { uid: locate(snap, '開く'), filePaths: ['btn.png'] })
  assert.match(await doIt('hover', { uid: button, includeSnapshot: true }), /Latest page snapshot/)
  const messages = await doIt('list_console_messages')
  const msgid = Number(messages.match(/msgid=(\d+).*local-ready/)?.[1]); assert(msgid, messages.slice(0, 300))
  assert.match(await doIt('get_console_message', { msgid }), /local-ready/)
  const requests = await doIt('list_network_requests', { resourceTypes: ['document'] })
  const reqid = Number(requests.match(/reqid=(\d+)/)?.[1]); assert(reqid, requests.slice(0, 300))
  assert.match(await doIt('get_network_request', { reqid, responseFilePath: 'body.html' }), /127\.0\.0\.1/)
  assert.match(fs.readFileSync(path.join(folder, 'body.html'), 'utf8'), /ap-test/)
  await doIt('emulate', { viewport: '640x380x1', colorScheme: 'dark', extraHttpHeaders: '{"X-AP-Test":"ok"}' })
  assert.match(await evaluate('()=>window.innerWidth'), /640/)
  await evaluate(`()=>{setTimeout(()=>alert('ok'),20);return true}`); await sleep(100)
  await doIt('handle_dialog', { action: 'accept' })
  assert.match(await doIt('evaluate_script', { function: `()=>confirm('test')`, dialogAction: 'dismiss' }), /false/)
  await evaluate(`()=>{const f=document.createElement('iframe');f.srcdoc='<button>frame-name</button>';document.body.appendChild(f);setTimeout(()=>document.body.append('delayed'),100)}`)
  await doIt('wait_for', { text: ['delayed'] })
  const frame = await doIt('take_snapshot'); assert.match(frame, /frame-name/)
  await doIt('click', { uid: locate(frame, 'frame-name') })
  await doIt('click', { uid: button }, true)
  await doIt('take_heapsnapshot', { filePath: 'heap.heapsnapshot' })
  assert(fs.statSync(path.join(folder, 'heap.heapsnapshot')).size > 10000)
  await doIt('resize_page', { width: 1850, height: 780 })
  const wide = await call('take_screenshot', { pageId: 1, format: 'png', fullPage: true })
  const bytes = Buffer.from(wide.content.find(c => c.type === 'image').data, 'base64')
  assert.equal(bytes.readUInt32BE(16), 1440)
  const list = text(await call('new_page', { url, isolatedContext: 'temp' }))
  const id = Number(list.match(/(\d+): ap-test .*\[selected\]/)?.[1]); assert(id > 1, list)
  await doIt('select_page', { pageId: id, bringToFront: true })
  await doIt('close_page', { pageId: id })
  await doIt('close_page', {}, true)
  console.log('PASS all 26 operations')
}
async function diagnostics({ call }, folder) {
  const act = async (name, args = {}) => text(await call(name, { pageId: 1, ...args }))
  await act('performance_start_trace', { autoStop: false })
  await sleep(800)
  const summary = await act('performance_stop_trace', { filePath: 'run.json.gz' })
  console.log('Trace summary', summary.slice(0, 180))
  assert(fs.statSync(path.join(folder, 'run.json.gz')).size > 200)
  const set = [...summary.matchAll(/insight set id:\s*([^\s]+)/ig)].map(m => m[1]).find(id => id !== 'NO_NAVIGATION')
  assert(set, 'No insight set')
  const { gunzipSync } = await import('node:zlib')
  const { overrideDevToolsGlobals } = await import('../node_modules/chrome-devtools-mcp/build/src/devtools/DevtoolsUtils.js')
  overrideDevToolsGlobals({ loadResource: async () => null })
  const { parseRawTraceBuffer } = await import('../node_modules/chrome-devtools-mcp/build/src/processors/PerformanceTrace.js')
  const parsed = await parseRawTraceBuffer(gunzipSync(fs.readFileSync(path.join(folder, 'run.json.gz'))))
  const insights = Object.keys(parsed.insights.get(set).model)
  const report = await act('performance_analyze_insight', { insightSetId: set, insightName: insights[0] })
  assert(report.length > 50)
  const audit = await act('lighthouse_audit', { mode: 'snapshot', outputDirPath: 'audit' })
  console.log('Audit summary', audit.slice(0, 280))
  const reportJson = JSON.parse(fs.readFileSync(path.join(folder, 'audit/report.json')))
  assert.equal(reportJson.finalDisplayedUrl, url)
  assert(reportJson.categories.accessibility && reportJson.categories.seo)
  console.log('PASS trace + insight + audit')
}
function memory(folder, child) {
  const ps = `
    $all = Get-CimInstance Win32_Process -Filter "name = 'node.exe' OR name = 'chrome.exe' OR name = 'msedge.exe' OR name = 'brave.exe' OR ProcessId=${child.pid}"
    $runner = $all | Where-Object { $_.ProcessId -eq ${child.pid} -or ($_.Name -eq 'node.exe' -and $_.ParentProcessId -eq ${child.pid}) }
    $tabs = $all | Where-Object { $_.CommandLine -like '*${path.basename(folder)}*' -and $_.Name -ne 'node.exe' -and $_.ProcessId -ne ${child.pid} }
    $p = Get-Process -Id ($runner.ProcessId)
    $b = Get-Process -Id ($tabs.ProcessId) -ErrorAction SilentlyContinue
    [pscustomobject]@{
      nodes = @($runner | Where-Object Name -eq 'node.exe').Count
      private = ($p | Measure-Object PrivateMemorySize64 -Sum).Sum
      peak = ($p | Measure-Object PeakPagedMemorySize64 -Sum).Sum
      browser = ($b | Measure-Object PrivateMemorySize64 -Sum).Sum
    } | ConvertTo-Json -Compress`
  const result = JSON.parse(execFileSync('pwsh', ['-NoProfile', '-Command', ps], { encoding: 'utf8' }))
  assert.equal(result.nodes, legacy ? 1 : 0)
  assert(result.private > 0 && result.browser > 0)
  return result
}
function stats(values) {
  const sorted = values.toSorted((a, b) => a - b)
  return [.5, .95].map(q => +sorted[Math.ceil(q * sorted.length) - 1].toFixed(2))
}
async function bench({ call, child }, folder) {
  const samples = Number(arg('--samples', 100)), cycles = Number(arg('--cycles', 10))
  const times = {}, memorySamples = []
  const elapsed = (k, start) => (times[k] ??= []).push(performance.now() - start)
  const timed = async (name, args) => { const start = performance.now(); const r = await call(name, args); elapsed(name, start); return r }
  for (let i = 0; i < samples; i++) {
    await timed('list_pages', {})
    const uid = locate(text(await timed('take_snapshot', { pageId: 1 })), '名前')
    await timed('fill', { pageId: 1, uid, value: `A${i}` })
    await timed('take_screenshot', { pageId: 1 })
    if (i % Math.ceil(samples / 3) === 0) memorySamples.push(memory(folder, child))
  }
  for (let i = 0; i < cycles; i++) {
    const start = performance.now()
    const listing = text(await call('new_page', { url }))
    const id = listing.match(/(\d+): [^\n]*\[selected\]/)?.[1]
    assert(id, listing); const pageId = Number(id)
    const snap = text(await call('take_snapshot', { pageId }))
    await call('fill', { pageId, uid: locate(snap, '名前'), value: 'テスト' })
    await call('click', { pageId, uid: locate(snap, '送信') })
    await call('wait_for', { pageId, text: ['結果:テスト'] })
    await call('take_screenshot', { pageId })
    await call('close_page', { pageId })
    elapsed('flow', start)
  }
  const mem = key => stats(memorySamples.map(m => m[key] / 1048576))[0]
  console.log('BENCH', JSON.stringify({ product, visible, legacy, samples, cycles, ms: Object.fromEntries(Object.entries(times).map(([k, v]) => [k, stats(v)])), privateMiB: mem('private'), peakMiB: Math.max(...memorySamples.map(s => s.peak)) / 1048576, browserMiB: mem('browser') }))
}
async function stress(c, folder, children) {
  const n = Number(arg('--rounds', 200))
  async function runLoop({ call }, k, count) {
    const pageId = 1, mark = `task-${k}`
    await call('navigate_page', { pageId, url: url + '?' + mark })
    const snap = text(await call('take_snapshot', { pageId })), uid = locate(snap, '名前'), button = locate(snap, '送信')
    for (let i = 0; i < count; i++) {
      const value = `${mark}-${i}`
      const list = text(await call('list_pages')); assert(list.includes(mark) && !list.includes(`task-${(k + 1) % 4}`), list)
      await call('fill', { pageId, uid, value })
      await call('click', { pageId, uid: button })
      const state = text(await call('evaluate_script', { pageId, function: `()=>document.querySelector('output').textContent+':'+window.n`, waitForStableDom: false }))
      assert(state.includes(`結果:${value}:${i + 1}`), state)
      await call('hover', { pageId, uid })
    }
  }
  await runLoop(c, 0, n)
  const others = await Promise.all([1, 2, 3].map(() => client(folder, children)))
  await Promise.all([c, ...others].map((x, i) => runLoop(x, i, Math.ceil(n / 4))))
  for (let i = 0; i < Number(arg('--loops', 100)); i++) {
    const listing = text(await c.call('new_page', { url }))
    const pageId = Number(listing.match(/(\d+): [^\n]*\[selected\]/)?.[1]); assert(pageId > 1)
    const cancel = c.cancelWait(pageId)
    await sleep(20)
    cancel()
    const start = performance.now()
    const pages = text(await c.call('close_page', { pageId })); assert.equal(pages.split('\n').length, 2)
    assert(performance.now() - start < 3000, 'cancellation was not observed')
  }
  console.log('PASS stress single and parallel', n * 5, 'per mode, cancellation and tab cleanup')
}
async function lifetime(c, folder, children) {
  const act = async (name, args = {}, error = false) => text(await c.call(name, { pageId: 1, ...args }, error))
  await act('navigate_page', { url: url + '?a', initScript: 'window.injected=42', timeout: 5000 })
  assert.match(await act('evaluate_script', { function: '()=>window.injected' }), /42/)
  await act('navigate_page', { url: url + '?b', timeout: 5000 })
  assert.match(await act('navigate_page', { type: 'back', timeout: 5000 }), /\?a/)
  assert.match(await act('navigate_page', { type: 'forward', timeout: 5000 }), /\?b/)
  const snap = await act('take_snapshot')
  await act('click', { uid: locate(snap, '名前') })
  await act('evaluate_script', { function: `()=>{window.onbeforeunload=()=>true}` })
  await act('navigate_page', { type: 'reload', handleBeforeUnload: 'dismiss', timeout: 5000 })
  await act('hover', { uid: locate(snap, '名前') })
  await act('click', { uid: locate(snap, '名前') })
  await act('navigate_page', { type: 'reload', handleBeforeUnload: 'accept', timeout: 5000 })
  await act('click', { uid: locate(snap, '送信') }, true)
  await act('evaluate_script', { function: `()=>{window.open('${url}?popup');return true}` })
  await until('popup', async () => (await act('list_pages')).includes('?popup'))
  const second = await client(folder, children)
  assert.doesNotMatch(text(await second.call('list_pages')), /\?popup/)
  const secondUrl = url + '?second'
  await second.call('navigate_page', { pageId: 1, url: secondUrl })
  const childSnap = text(await second.call('take_snapshot', { pageId: 1 }))
  await act('click', { uid: locate(childSnap, '送信') }, true)
  assert(!(await act('list_pages')).includes('?second'))
  const uid = locate(await act('take_snapshot'), '名前')
  await act('evaluate_script', { function: '()=>{document.querySelector("input").remove()}' })
  await act('fill', { uid, value: 'bad' }, true)
  await act('take_snapshot', { filePath: '../invalid-path.txt' }, true)
  await act('wait_for', { text: ['does-not-exist'], timeout: 40 }, true)
  await act('evaluate_script', { function: '()=>{window.once=(window.once||0)+1;return new Promise(r=>setTimeout(r,2000))}', timeout: 150 }, true)
  assert.match(await act('evaluate_script', { function: '()=>window.once' }), /1/)
  const kept = text(await second.call('new_page', { url: url + '?keep', keepOpen: true }))
  assert.match(kept, /\?keep/)
  c.child.stdin.end(); await once(c.child, 'exit')
  const remaining = text(await second.call('list_pages'))
  assert(remaining.includes(secondUrl))
  const { port } = JSON.parse(fs.readFileSync(path.join(folder, 'state.json')))
  await until('retire only owned pages', async () => {
    const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()
    return targets.filter(t => t.url.startsWith(url)).length === 2
  })
  second.child.stdin.end(); await once(second.child, 'exit')
  await until('preserve only requested tab', async () => {
    const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()
    return targets.filter(t => t.url.startsWith(url)).map(t => t.url).join('') === url + '?keep'
  })
  console.log('PASS history, expiry, interrupted call, reconnect, popup, ownership and keepOpen')
}
async function run(cold) {
  const folder = fs.mkdtempSync(path.join(dir, 'apb-test-')), children = []
  try {
    const start = performance.now()
    const c = await client(folder, children)
    assert(!fs.existsSync(path.join(folder, 'profile')))
    if (cold) {
      assert.match(text(await c.call('list_pages')), /1:/)
      return performance.now() - start
    }
    await sample(c)
    if (argv.includes('--bench')) await bench(c, folder)
    if (argv.includes('--stress')) await stress(c, folder, children)
    if (argv.includes('--full')) await complete(c, folder)
    if (argv.includes('--diagnostics')) await diagnostics(c, folder)
    if (argv.includes('--lifetime')) await lifetime(c, folder, children)
  } finally { await cleanup(folder, children) }
}
try {
  if (argv.includes('--cold')) {
    const ms = []
    for (let i = 0; i < Number(arg('--cold', 30)); i++)ms.push(await run(true))
    console.log('COLD', JSON.stringify({ product, visible, legacy, count: ms.length, ms: stats(ms) }))
  } else await run(false)
} finally { http.close() }
