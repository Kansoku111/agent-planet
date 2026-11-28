// A dependency-free MCP server for ad-mcp's tests. It speaks stdio by default
// and Streamable HTTP with --http, and can misbehave on request.
//
//   node mcp-test-server.mjs [--http [--port N] [--sse] [--require-header n:v]]
//     [--exit-on-start] [--hang-init] [--fail-file PATH] [--pid-file PATH]
//     [--noise] [--page-size N] [--instructions TEXT] [--no-tools]
//     [--modern-only] [--grandchild] [--grandchild-holds-stdout] [--ignore-eof]
//     [--tool NAME]...
import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { existsSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { createInterface } from 'node:readline'

const argv = process.argv.slice(2)
const flag = (name) => argv.includes(name)
const option = (name) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : undefined)
const options = (name) => argv.flatMap((value, i) => (value === name ? [argv[i + 1]] : []))

if (flag('--exit-on-start')) {
  process.stderr.write(`cannot start: missing setting (token ${process.env.TEST_API_KEY ?? 'none'})\n`)
  process.exit(3)
}
if (option('--fail-file') && existsSync(option('--fail-file'))) {
  process.stderr.write('fail file present\n')
  process.exit(4)
}
if (option('--pid-file')) writeFileSync(option('--pid-file'), String(process.pid))

// Outlives its parent unless the whole process tree is killed. Ignoring stdio
// keeps it from holding the protocol pipes open, unless a test asks for that.
const holdsStdout = flag('--grandchild-holds-stdout')
const grandchild = flag('--grandchild') || holdsStdout
  ? spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {
    stdio: holdsStdout ? ['ignore', 'inherit', 'ignore'] : 'ignore',
    // On Windows, Node kills attached children itself when it exits, which
    // would hide whether the client kills the tree. Elsewhere `detached` would
    // move the child out of the process group.
    detached: process.platform === 'win32',
    windowsHide: true,
  })
  : null
grandchild?.unref()

// Valid 1x1 PNG.
const PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhWMjWAAAAABJRU5ErkJggg=='
const object = (properties = {}) => ({ type: 'object', properties })
const text = (value) => ({ content: [{ type: 'text', text: String(value) }] })

const tools = [
  { name: 'echo', description: 'Returns its text', inputSchema: object({ text: { type: 'string' } }) },
  { name: 'readonly', description: 'Marked read-only', inputSchema: object(), annotations: { readOnlyHint: true } },
  ...['env', 'cwd', 'pid', 'grandchild', 'args', 'headers', 'image', 'mixed', 'bad_image', 'unknown_content',
    'structured', 'fail', 'rpc_error', 'slow', 'cancelled', 'crash', 'add_tool', 'expire_session', 'dot.name',
    ...options('--tool')].map((name) => ({ name, description: name, inputSchema: object() })),
]

const cancelled = []
const running = new Map()

/** Returns a result, a promise of one, or undefined for "never answer". */
function callTool(id, name, args, context) {
  switch (name) {
    case 'echo': return text(args.text ?? '')
    case 'env': return text(process.env[args.name] ?? '(unset)')
    case 'cwd': return text(process.cwd())
    case 'pid': return text(process.pid)
    case 'grandchild': return text(grandchild?.pid ?? '(none)')
    case 'args': return text(JSON.stringify(argv))
    case 'headers': return text(context.headers?.[args.name] ?? '(unset)')
    case 'image': return { content: [{ type: 'image', mimeType: 'image/png', data: PNG }] }
    case 'mixed': return {
      content: [
        { type: 'text', text: 'before' },
        { type: 'image', mimeType: 'image/png', data: PNG },
        { type: 'text', text: 'after' },
        { type: 'resource_link', name: 'doc', uri: 'file:///doc.txt' },
        { type: 'audio', mimeType: 'audio/wav', data: 'AAAA' },
      ],
    }
    case 'bad_image': return { content: [{ type: 'image', mimeType: 'image/png', data: 'AAAA' }] }
    case 'unknown_content': return { content: [{ type: 'text', text: 'known' }, { type: 'hologram', data: 'x' }] }
    case 'structured': return { ...text('{"n":1}'), structuredContent: { n: 1 } }
    case 'fail': return { ...text('the tool failed'), isError: true }
    case 'rpc_error': throw Object.assign(new Error('bad parameters'), { code: -32602 })
    case 'slow': return new Promise((resolve) => {
      const timer = setTimeout(() => { running.delete(id); resolve(text('slept')) }, args.ms ?? 10_000)
      running.set(id, { name, stop: () => { clearTimeout(timer); resolve(undefined) } })
    })
    case 'cancelled': return text(JSON.stringify(cancelled))
    case 'crash':
      process.stderr.write('crashing on request\n')
      return process.exit(1)
    case 'add_tool':
      tools.push({ name: 'extra', description: 'added later', inputSchema: object() })
      context.notify({ jsonrpc: '2.0', method: 'notifications/tools/list_changed' })
      return text('added')
    case 'expire_session':
      context.expireSessions?.()
      return text('expired')
    case 'extra': return text('extra')
    default:
      if (tools.some((tool) => tool.name === name)) return text(`called ${name}`)
      throw Object.assign(new Error(`unknown tool ${name}`), { code: -32602 })
  }
}

/** The response message for a request, or undefined if none is to be sent. */
async function handle(message, context) {
  const { id, method, params = {} } = message
  if (id === undefined) {
    if (method === 'notifications/cancelled') {
      const call = running.get(params.requestId)
      if (call) {
        cancelled.push({ tool: call.name, reason: params.reason })
        running.delete(params.requestId)
        call.stop()
      }
    }
    return undefined
  }
  if (method === undefined) return undefined
  const modern = flag('--modern-only')
  const complete = modern ? { resultType: 'complete' } : {}
  const capabilities = flag('--no-tools') ? {} : { tools: { listChanged: true } }
  const serverInfo = { name: 'ad-mcp-test', version: '1.0.0' }
  const instructions = option('--instructions')
  const reply = (result) => ({ jsonrpc: '2.0', id, result })
  const error = (code, text) => ({ jsonrpc: '2.0', id, error: { code, message: text } })
  try {
    switch (method) {
      case 'initialize':
        if (flag('--hang-init')) return undefined
        if (modern) return error(-32601, 'initialize is not supported')
        return reply({ protocolVersion: params.protocolVersion, capabilities, serverInfo, instructions })
      case 'server/discover':
        if (!modern) return error(-32601, 'Method not found')
        return reply({
          ...complete, supportedVersions: ['2026-07-28'], capabilities, instructions, ttlMs: 0, cacheScope: 'private',
          _meta: { 'io.modelcontextprotocol/serverInfo': serverInfo },
        })
      case 'ping': return reply({})
      case 'tools/list': {
        const size = Number(option('--page-size') ?? tools.length)
        const start = Number(params.cursor ?? 0)
        const nextCursor = start + size < tools.length ? String(start + size) : undefined
        const cache = modern ? { ttlMs: 0, cacheScope: 'private' } : {}
        return reply({ ...complete, ...cache, tools: tools.slice(start, start + size), nextCursor })
      }
      case 'tools/call': {
        const result = await callTool(id, params.name, params.arguments ?? {}, context)
        return result && reply({ ...complete, ...result })
      }
      default: return error(-32601, 'Method not found')
    }
  } catch (failure) {
    return error(failure.code ?? -32603, failure.message)
  }
}

function serveStdio() {
  const send = (message) => process.stdout.write(`${JSON.stringify(message)}\n`)
  if (flag('--noise')) process.stdout.write('Starting server... (this line is not JSON)\n')
  const lines = createInterface({ input: process.stdin })
  lines.on('line', async (line) => {
    const response = await handle(JSON.parse(line), { notify: send })
    if (response) send(response)
  })
  // Per the stdio transport, closing stdin asks the server to exit.
  lines.on('close', () => {
    if (flag('--ignore-eof')) setInterval(() => {}, 1000)
    else process.exit(0)
  })
}

function serveHttp() {
  const sessions = new Set()
  const required = option('--require-header')?.split(':')
  const server = createServer(async (request, response) => {
    const end = (status, body, headers = {}) => {
      response.writeHead(status, body ? { 'content-type': 'application/json', ...headers } : headers)
      response.end(body ? JSON.stringify(body) : undefined)
    }
    if (required && request.headers[required[0]] !== required[1]) {
      return end(401, { error: `unauthorized: got ${request.headers[required[0]] ?? 'nothing'}` })
    }
    const session = request.headers['mcp-session-id']
    if (request.method === 'DELETE') {
      sessions.delete(session)
      return end(200)
    }
    if (request.method !== 'POST') return end(405)
    let body = ''
    for await (const chunk of request) body += chunk
    const message = JSON.parse(body)
    const headers = {}
    if (message.method === 'initialize') {
      const created = randomUUID()
      sessions.add(created)
      headers['mcp-session-id'] = created
    } else if (message.method !== 'server/discover' && !flag('--modern-only')) {
      if (!session) return end(400, { jsonrpc: '2.0', id: null, error: { code: -32000, message: 'No session ID' } })
      if (!sessions.has(session)) return end(404, { jsonrpc: '2.0', id: null, error: { code: -32001, message: 'Session not found' } })
    }
    const notifications = []
    const context = {
      headers: request.headers,
      notify: (note) => notifications.push(note),
      expireSessions: () => sessions.clear(),
    }
    const isRequest = message.id !== undefined && message.method !== undefined
    if (!isRequest) {
      await handle(message, context)
      return end(202)
    }
    if (flag('--sse')) {
      response.writeHead(200, { 'content-type': 'text/event-stream', ...headers })
      response.flushHeaders()
      const result = await handle(message, context)
      for (const item of [...notifications, ...(result ? [result] : [])]) {
        response.write(`event: message\ndata: ${JSON.stringify(item)}\n\n`)
      }
      return response.end()
    }
    const result = await handle(message, context)
    return result ? end(200, result, headers) : end(202)
  })
  server.listen(Number(option('--port') ?? 0), '127.0.0.1', () => {
    process.stdout.write(`PORT ${server.address().port}\n`)
  })
  // The test holds our stdin; the server ends with the test even if it panics.
  process.stdin.on('end', () => process.exit(0)).resume()
}

if (flag('--http')) serveHttp()
else serveStdio()
