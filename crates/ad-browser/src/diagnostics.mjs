// One request on stdin. Use only the pinned package's local analysis routines, not its MCP server.
import fs from 'node:fs/promises'
import { pathToFileURL } from 'node:url'
import path from 'node:path'
let data = ''
for await (const chunk of process.stdin.setEncoding('utf8')) data += chunk
const req = JSON.parse(data)
const load = name => import(pathToFileURL(path.join(req.base, name)))
async function audit() {
  const { puppeteer } = await load('third_party/index.js')
  const { lighthouseAudit } = await load('tools/lighthouse.js')
  const browser = await puppeteer.connect({ browserWSEndpoint: req.url, defaultViewport: null })
  try {
    const target = browser.targets().find(t => t.type() === 'page' && t._targetId === req.target)
    const page = await target?.page()
    if (!page) throw Error('Audit target closed')
    const params = { mode: req.mode ?? 'navigation', device: req.device ?? 'desktop', outputDirPath: req.dir }
    let report
    // The separate CDP session is discarded here. Rust reapplies the caller's overrides.
    const request = { params, page: { pptrPage: page, restoreEmulation: async () => { } } }
    const response = { attachLighthouseResult: value => { report = value } }
    const context = {
      saveFile: async (bytes, base, ext) => {
        const filename = base + ext
        await fs.writeFile(filename, bytes, { flag: 'wx' })
        return { filename }
      },
    }
    await lighthouseAudit({}).handler(request, response, context)
    return JSON.stringify(report)
  } finally { await browser.disconnect() }
}
async function trace() {
  const { overrideDevToolsGlobals } = await load('devtools/DevtoolsUtils.js')
  overrideDevToolsGlobals({ loadResource: async () => null })
  const { parseRawTraceBuffer, getTraceSummary, getInsightOutput } = await load('processors/PerformanceTrace.js')
  const result = await parseRawTraceBuffer(await fs.readFile(req.file), { cpuThrottling: req.cpu ?? 1, networkThrottling: req.network ?? undefined })
  if (result.error) throw Error(result.error)
  if (req.action !== 'performance_analyze_insight') return getTraceSummary(result)
  const { output, error } = getInsightOutput(result, req.set, req.insight)
  if (error) throw Error(error)
  return output
}
try {
  process.stdout.write(JSON.stringify({ output: await (req.action === 'lighthouse_audit' ? audit() : trace()) }))
} catch (error) {
  process.stdout.write(JSON.stringify({ error: error.message }))
}
