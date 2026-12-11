// Packs release/AgentPlanet-<version>-windows-x64.zip: what an install holds, as the app's
// own update takes it (crates/ad-server/src/ops/update). The release build and the UI are made
// first (into a staging folder so the live web/dist is never overwritten). The npm packages
// (the bundled Codex and two MCP servers) are not included: `launch` and the update install
// them from package-lock.json.
//   node scripts/pack-release.mjs [--skip-build] [--exe <ad-server.exe>] [--dist <folder>]
//                                 [--out <folder>] [--tag v<version>]
// CARGO_TARGET_DIR is honored. With --exe nothing is built by cargo.
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { generateThirdPartyLicenses } from './third-party-licenses.mjs'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const fail = (message) => {
  console.error(`pack-release: ${message}`)
  process.exit(1)
}

const args = process.argv.slice(2)
const options = {
  skipBuild: false,
  exe: null,
  dist: null,
  out: path.join(root, 'release'),
  tag: null,
}
for (let i = 0; i < args.length; i += 1) {
  const value = () => args[(i += 1)] ?? fail(`${args[i - 1]} needs a value`)
  if (args[i] === '--skip-build') options.skipBuild = true
  else if (args[i] === '--exe') options.exe = path.resolve(value())
  else if (args[i] === '--dist') options.dist = path.resolve(value())
  else if (args[i] === '--out') options.out = path.resolve(value())
  else if (args[i] === '--tag') options.tag = value()
  else fail(`unknown option: ${args[i]}`)
}

if (process.platform !== 'win32') fail('only the Windows package is made')

// The version the program reports: the workspace's. The update compares it with the release's.
const cargo = fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8')
const version = /^\[workspace\.package\][^[]*?^version\s*=\s*"([^"]+)"/ms.exec(cargo)?.[1]
if (!version) fail('Cargo.toml has no [workspace.package] version')
if (options.tag && options.tag !== `v${version}`) fail(`tag ${options.tag} does not match version ${version}`)

const stage = path.join(options.out, 'stage')
const app = path.join(stage, 'AgentPlanet')
const stagedDist = path.join(stage, 'ui')
fs.rmSync(stage, { recursive: true, force: true })
fs.mkdirSync(path.join(app, 'scripts'), { recursive: true })

// Keep the build machine's user profile path (e.g. C:\Users\<name>\.cargo) out of panic messages
// and C assertions compiled into agent-planet.exe.
function releaseBuildEnv() {
  const env = { ...process.env }
  const prefixes = []
  const addPrefix = (dir, mapped) => {
    if (!dir) return
    const resolved = path.resolve(dir)
    const slash = resolved.replace(/\\/g, '/')
    prefixes.push([resolved, mapped])
    if (slash !== resolved) prefixes.push([slash, mapped])
  }
  const home = process.env.USERPROFILE || process.env.HOME
  const cargoHome = process.env.CARGO_HOME || (home ? path.join(home, '.cargo') : null)
  addPrefix(cargoHome, '/cargo')
  addPrefix(home, '/user')

  if (prefixes.length > 0) {
    const rustArgs = env.CARGO_ENCODED_RUSTFLAGS
      ? env.CARGO_ENCODED_RUSTFLAGS.split('\x1f').filter(Boolean)
      : env.RUSTFLAGS
        ? env.RUSTFLAGS.split(/\s+/).filter(Boolean)
        : []
    for (const [from, to] of prefixes) {
      rustArgs.push(`--remap-path-prefix=${from}=${to}`)
    }
    delete env.RUSTFLAGS
    env.CARGO_ENCODED_RUSTFLAGS = rustArgs.join('\x1f')

    // MSVC /d1trimfile:<prefix> strips the prefix from __FILE__ and __FILEW__ in C/C++ crates
    // (such as aws-lc-sys and ring). Use trailing separators so the trimmed path is relative.
    const trimPrefixes = new Set()
    for (const [from] of prefixes) {
      trimPrefixes.add(from.endsWith('\\') || from.endsWith('/') ? from : `${from}${from.includes('\\') ? '\\' : '/'}`)
    }
    const msvcMap = [...trimPrefixes].map((from) => `/d1trimfile:${from}`).join(' ')
    env.CFLAGS = env.CFLAGS ? `${env.CFLAGS} ${msvcMap}` : msvcMap
    env.CXXFLAGS = env.CXXFLAGS ? `${env.CXXFLAGS} ${msvcMap}` : msvcMap
  }
  return env
}

if (!options.skipBuild) {
  const run = (file, argv, extra = {}) => execFileSync(file, argv, { cwd: root, stdio: 'inherit', ...extra })
  // Build into a staging folder instead of web/dist, which a running source checkout may serve live.
  if (!options.dist) {
    run(process.execPath, [
      path.join('node_modules', 'vite', 'bin', 'vite.js'),
      'build',
      '--config',
      'web/vite.config.ts',
      '--outDir',
      stagedDist,
      '--emptyOutDir',
    ])
  }
  if (!options.exe) run('cargo', ['build', '--release', '-p', 'ad-server'], { env: releaseBuildEnv() })
}
const target = path.resolve(root, process.env.CARGO_TARGET_DIR || 'target')
const exe = options.exe ?? path.join(target, 'release', 'ad-server.exe')
if (!fs.existsSync(exe)) fail(`the program is missing: ${exe}`)
const dist = options.dist ?? (options.skipBuild ? path.join(root, 'web', 'dist') : stagedDist)
if (!fs.existsSync(path.join(dist, 'index.html'))) fail(`built UI is missing: ${dist}`)

const copy = (from, to) => fs.cpSync(from, path.join(app, to), { recursive: true, preserveTimestamps: true })
copy(exe, 'agent-planet.exe')
copy(dist, path.join('web', 'dist'))
// The PTC engine (docs/ptc.md): found beside the program (crates/ad-ptc's Locator). Its one
// package, acorn, is in package.json's dependencies, so the install's `npm ci --omit=dev` brings
// it. The tests stay behind.
fs.cpSync(path.join(root, 'ptc'), path.join(app, 'ptc'), {
  recursive: true,
  preserveTimestamps: true,
  filter: (source) => !source.endsWith('.test.mjs'),
})
for (const file of [
  'AgentPlanet.cmd', 'LICENSE', 'README.md', 'THIRD_PARTY_NOTICES.md', 'package.json', 'package-lock.json',
  path.join('scripts', 'launch.vbs'), path.join('scripts', 'install-shortcut.ps1'),
]) {
  copy(path.join(root, file), file)
}
fs.writeFileSync(path.join(app, 'THIRD_PARTY_LICENSES.md'), generateThirdPartyLicenses(root), 'utf8')
fs.writeFileSync(
  path.join(app, 'release.json'),
  `${JSON.stringify({ name: 'agent-planet', version, builtAt: new Date().toISOString() }, null, 2)}\n`,
)

const zip = path.join(options.out, `AgentPlanet-${version}-windows-x64.zip`)
fs.rmSync(zip, { force: true })
// bsdtar (Windows 10 and later) writes a zip when the name ends in .zip.
const tar = path.join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'tar.exe')
execFileSync(tar, ['-a', '-c', '-f', zip, '-C', stage, 'AgentPlanet'], { stdio: 'inherit' })
fs.rmSync(stage, { recursive: true, force: true })

const hash = createHash('sha256').update(fs.readFileSync(zip)).digest('hex')
console.log(`${zip} (${(fs.statSync(zip).size / 1024 / 1024).toFixed(1)} MB)`)
console.log(`sha256: ${hash}`)
