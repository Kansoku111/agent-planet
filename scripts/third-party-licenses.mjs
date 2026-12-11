// Generates THIRD_PARTY_LICENSES.md for a release package: every third-party Rust crate
// linked into agent-planet.exe (x86_64-pc-windows-msvc) and every third-party npm package
// bundled into web/dist, along with their verbatim license and notice texts.
//
//   node scripts/third-party-licenses.mjs [--out <file>]
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const LICENSE_FILE = /^(license|copying|unlicense|notice)([._-].*)?$|^.*[-_]license(\.[^.]+)?$/i

function normalizeText(text) {
  return text.replace(/^\uFEFF/, '').replace(/\r\n?/g, '\n').trim()
}

function readLicenseTexts(dir, extraFile = null) {
  if (!fs.existsSync(dir)) return []
  const names = new Set(
    fs.readdirSync(dir, { withFileTypes: true })
      .filter((entry) => entry.isFile() && LICENSE_FILE.test(entry.name))
      .map((entry) => entry.name),
  )
  if (extraFile) {
    const resolved = path.resolve(dir, extraFile)
    if (fs.existsSync(resolved) && fs.statSync(resolved).isFile()) {
      names.add(path.relative(dir, resolved))
    }
  }
  const texts = []
  for (const name of [...names].sort((a, b) => a.localeCompare(b))) {
    const content = normalizeText(fs.readFileSync(path.join(dir, name), 'utf8'))
    if (content) texts.push(content)
  }
  return texts
}

function cleanRepoUrl(raw) {
  if (!raw) return ''
  const value = typeof raw === 'string' ? raw : raw.url ?? ''
  if (!value) return ''
  let url = value.trim().replace(/^git\+/, '').replace(/\.git$/, '')
  if (url.startsWith('git://')) url = `https://${url.slice(6)}`
  if (url.startsWith('github:')) url = `https://github.com/${url.slice(7)}`
  if (/^https?:\/\//.test(url)) return url
  return ''
}

function collectRustCrates(root) {
  const raw = execFileSync(
    'cargo',
    ['metadata', '--format-version', '1', '--filter-platform', 'x86_64-pc-windows-msvc'],
    { cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 },
  )
  const meta = JSON.parse(raw)
  const pkgById = new Map(meta.packages.map((pkg) => [pkg.id, pkg]))
  const nodeById = new Map(meta.resolve.nodes.map((node) => [node.id, node]))
  const server = meta.packages.find((pkg) => pkg.name === 'ad-server')
  if (!server) throw new Error('ad-server was not found in cargo metadata')

  const seen = new Set()
  const queue = [server.id]
  while (queue.length > 0) {
    const id = queue.shift()
    if (seen.has(id)) continue
    seen.add(id)
    const node = nodeById.get(id)
    if (!node) continue
    for (const dep of node.deps) {
      // Only normal dependencies are linked into the binary; dev/build deps stay behind.
      if (dep.dep_kinds.some((kind) => kind.kind === null)) {
        queue.push(dep.pkg)
      }
    }
  }

  const byKey = new Map()
  for (const id of seen) {
    const pkg = pkgById.get(id)
    if (!pkg || pkg.source === null) continue
    const key = `${pkg.name}@${pkg.version}`
    if (byKey.has(key)) continue
    const dir = path.dirname(pkg.manifest_path)
    const texts = readLicenseTexts(dir, pkg.license_file)
    if (texts.length === 0) {
      throw new Error(`Rust crate ${pkg.name} ${pkg.version} has no license file in ${dir}`)
    }
    byKey.set(key, {
      name: pkg.name,
      version: pkg.version,
      license: pkg.license || pkg.license_file || 'See license text',
      repository: cleanRepoUrl(pkg.repository) || cleanRepoUrl(pkg.homepage) || `https://crates.io/crates/${pkg.name}`,
      texts,
    })
  }
  return [...byKey.values()].sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version))
}

function findUiImportRoots(webSrcDir) {
  const roots = new Set()
  const walk = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) {
        walk(full)
      } else if (/\.(ts|tsx|js|jsx|css)$/.test(entry.name)) {
        const text = fs.readFileSync(full, 'utf8')
        for (const match of text.matchAll(/(?:from|import)\s+['"]([^'"]+)['"]/g)) {
          const spec = match[1]
          if (spec.startsWith('.') || spec.startsWith('/')) continue
          const name = spec.startsWith('@') ? spec.split('/').slice(0, 2).join('/') : spec.split('/')[0]
          roots.add(name)
        }
      }
    }
  }
  walk(webSrcDir)
  return [...roots].sort()
}

function collectUiPackages(root) {
  const lock = JSON.parse(fs.readFileSync(path.join(root, 'package-lock.json'), 'utf8'))
  const roots = findUiImportRoots(path.join(root, 'web', 'src'))
  const seen = new Set()
  const queue = roots.map((name) => `node_modules/${name}`)
  while (queue.length > 0) {
    const pkgPath = queue.shift()
    if (seen.has(pkgPath)) continue
    const entry = lock.packages[pkgPath]
    if (!entry) continue
    seen.add(pkgPath)
    for (const group of [entry.dependencies, entry.optionalDependencies]) {
      if (!group) continue
      for (const dep of Object.keys(group)) {
        let cur = pkgPath
        let found = null
        while (true) {
          const candidate = cur ? `${cur}/node_modules/${dep}` : `node_modules/${dep}`
          if (lock.packages[candidate]) {
            found = candidate
            break
          }
          const idx = cur.lastIndexOf('/node_modules/')
          if (idx === -1) {
            if (lock.packages[`node_modules/${dep}`]) found = `node_modules/${dep}`
            break
          }
          cur = cur.slice(0, idx)
        }
        if (found) queue.push(found)
      }
    }
  }

  const byKey = new Map()
  for (const pkgPath of seen) {
    const entry = lock.packages[pkgPath]
    const name = pkgPath.split('node_modules/').pop()
    const key = `${name}@${entry.version}`
    if (byKey.has(key)) continue
    const dir = path.join(root, pkgPath)
    const manifestPath = path.join(dir, 'package.json')
    const manifest = fs.existsSync(manifestPath) ? JSON.parse(fs.readFileSync(manifestPath, 'utf8')) : {}
    const texts = readLicenseTexts(dir)
    if (texts.length === 0) {
      throw new Error(`UI package ${name} ${entry.version} has no license file in ${dir}`)
    }
    byKey.set(key, {
      name,
      version: entry.version,
      license: entry.license || manifest.license || 'See license text',
      repository: cleanRepoUrl(manifest.repository) || cleanRepoUrl(manifest.homepage) || `https://www.npmjs.com/package/${name}`,
      texts,
    })
  }
  return [...byKey.values()].sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version))
}

function renderTable(label, items) {
  const rows = [
    `| ${label} | Version | License | Repository |`,
    '|---|---:|---|---|',
    ...items.map((item) => `| \`${item.name}\` | ${item.version} | \`${item.license}\` | <${item.repository}> |`),
  ]
  return rows.join('\n')
}

export function generateThirdPartyLicenses(root) {
  const crates = collectRustCrates(root)
  const ui = collectUiPackages(root)

  // Group identical license/notice texts so standard texts are not repeated hundreds of times,
  // while every distinct copyright notice and license file is preserved verbatim.
  const groups = new Map()
  const record = (kind, item) => {
    const id = `${item.name} ${item.version} (${kind})`
    for (const text of item.texts) {
      let list = groups.get(text)
      if (!list) {
        list = new Set()
        groups.set(text, list)
      }
      list.add(id)
    }
  }
  for (const item of crates) record('Rust', item)
  for (const item of ui) record('Web UI', item)

  const sortedGroups = [...groups.entries()]
    .map(([text, ids]) => ({ text, ids: [...ids].sort() }))
    .sort((a, b) => b.ids.length - a.ids.length || a.ids[0].localeCompare(b.ids[0]))

  const sections = [
    '# Third-Party Dependency Licenses',
    '',
    'This file lists the third-party libraries compiled into `agent-planet.exe` and bundled into `web/dist/` in this release. Source code derived from other projects and separately installed npm tools are documented in `THIRD_PARTY_NOTICES.md`.',
    '',
    `## Rust crates (${crates.length})`,
    '',
    renderTable('Crate', crates),
    '',
    `## Web UI packages (${ui.length})`,
    '',
    renderTable('Package', ui),
    '',
    '## License and Notice Texts',
    '',
  ]

  for (let i = 0; i < sortedGroups.length; i += 1) {
    const { text, ids } = sortedGroups[i]
    const fence = text.includes('````') ? '`````' : text.includes('```') ? '````' : '```'
    sections.push(`### ${i + 1}. ${ids.join(', ')}`, '', `${fence}text`, text, fence, '')
  }

  return `${sections.join('\n')}\n`
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url))) {
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
  const args = process.argv.slice(2)
  let out = null
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === '--out' && args[i + 1]) out = path.resolve(args[++i])
    else {
      console.error(`unknown option: ${args[i]}`)
      process.exit(1)
    }
  }
  const content = generateThirdPartyLicenses(root)
  if (out) {
    fs.mkdirSync(path.dirname(out), { recursive: true })
    fs.writeFileSync(out, content, 'utf8')
    console.log(`${out} (${(Buffer.byteLength(content) / 1024).toFixed(1)} KB)`)
  } else {
    process.stdout.write(content)
  }
}
