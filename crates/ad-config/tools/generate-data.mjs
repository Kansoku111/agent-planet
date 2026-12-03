// Regenerates the old-app tables in ../data/ without touching manually sourced tables.
//
//   node generate-data.mjs <old app folder>
//
// models.json is a trimmed copy of the model data of pi-ai (MIT), the catalog
// the old app's runtime used. The other files are the old app's own tables.
// See ../NOTICE.md.
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

const oldApp = process.argv[2]
if (!oldApp) throw new Error('usage: node generate-data.mjs <old app folder>')

const dataDir = fileURLToPath(new URL('../data/', import.meta.url))
const piAi = join(oldApp, 'node_modules/@deepseek-ai/dsh-llm-pi-ai/node_modules/@earendil-works/pi-ai')
const read = (path) => JSON.parse(readFileSync(path, 'utf8'))
const version = read(join(piAi, 'package.json')).version

// The APIs this app speaks. Google's is not one of them.
const APIS = {
  'anthropic-messages': 'messages',
  'openai-codex-responses': 'responses',
  'openai-responses': 'responses',
  'openai-completions': 'chat',
}

const providers = {}
for (const provider of ['anthropic', 'openai-codex', 'openai', 'opencode-go']) {
  const byApi = read(join(piAi, `dist/providers/data/${provider}.json`))
  const models = []
  for (const [api, entries] of Object.entries(byApi)) {
    if (!APIS[api]) continue
    for (const model of Object.values(entries)) {
      if (model.type !== 'chat') continue
      const { input, output, cacheRead, cacheWrite, cacheWrite1h, tiers } = model.cost
      models.push({
        id: model.id,
        name: model.name,
        api: APIS[api],
        reasoning: model.reasoning,
        ...(model.thinkingLevelMap ? { thinkingLevelMap: model.thinkingLevelMap } : {}),
        images: model.input.includes('image'),
        contextWindow: model.contextWindow,
        maxTokens: model.maxTokens,
        cost: { input, output, cacheRead, cacheWrite, cacheWrite1h, tiers },
        ...(model.compat?.allowEmptySignature ? { allowEmptySignature: true } : {}),
      })
    }
  }
  providers[provider] = models.sort((a, b) => a.id.localeCompare(b.id, 'en'))
}

// One model per line keeps later regenerations readable as diffs.
const lines = Object.entries(providers).map(([provider, models]) =>
  `    ${JSON.stringify(provider)}: [\n${models.map((m) => `      ${JSON.stringify(m)}`).join(',\n')}\n    ]`)
writeFileSync(join(dataDir, 'models.json'),
  `{\n  "source": ${JSON.stringify(`pi-ai ${version}`)},\n  "providers": {\n${lines.join(',\n')}\n  }\n}\n`)

for (const name of ['command-code-efforts.json', 'command-code-output-limits.json', 'command-code-pricing.json', 'deepseek-pricing.json']) {
  writeFileSync(join(dataDir, name), readFileSync(join(oldApp, 'server', name), 'utf8').replace(/\r\n/g, '\n'))
}
console.log(Object.fromEntries(Object.entries(providers).map(([k, v]) => [k, v.length])))
