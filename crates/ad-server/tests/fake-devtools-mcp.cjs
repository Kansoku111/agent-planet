// A stand-in for chrome-devtools-mcp: an MCP server on stdio with one tool, which says how
// the server was started. It touches no browser.
const readline = require('node:readline')

const send = (message) => console.log(JSON.stringify({ jsonrpc: '2.0', ...message }))

readline.createInterface({ input: process.stdin }).on('line', (line) => {
  const { id, method, params } = JSON.parse(line)
  if (id === undefined) return
  if (method === 'initialize') {
    const serverInfo = { name: 'fake-devtools', version: '0' }
    return send({ id, result: { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo } })
  }
  if (method === 'tools/list') {
    return send({ id, result: { tools: [{ name: 'navigate_page', inputSchema: { type: 'object' } }] } })
  }
  if (method === 'tools/call') {
    const started = {
      args: process.argv.slice(2),
      statistics: process.env.CHROME_DEVTOOLS_MCP_NO_USAGE_STATISTICS,
      updates: process.env.CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS,
    }
    return send({ id, result: { content: [{ type: 'text', text: JSON.stringify(started) }] } })
  }
  send({ id, result: {} })
})
