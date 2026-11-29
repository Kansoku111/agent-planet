// Opens the built UI against a freshly built ad-server in a headless browser and fails on console
// errors, failed requests, or a `hello` frame that does not match web/src/types.ts.
//
//   npm run build && cargo build -p ad-server --bins --example fake-claude-server && node scripts/ui-smoke.mjs
//
// Options: --bin <ad-server executable>  --web-dist <built UI>  --out <folder for screenshots>
// The server gets a temporary data folder and a free port; it and the browser are stopped at the end.
// The CL task it opens runs the fake claude; the real one is never run.
import { execFile } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { promisify } from 'node:util'
import { builds, isolatedEnv, openBrowser, option, removeScratch, root, startServer, stopServer, until } from './browser.mjs'

const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'ad-ui-smoke-'))
const out = option('--out', path.join(scratch, 'screenshots'))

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
let server = null
let browser = null

try {
  const { binary, webDist } = builds()
  fs.mkdirSync(out, { recursive: true })
  const env = isolatedEnv(path.join(scratch, 'user'))
  const fake = path.join(path.dirname(binary), 'examples', `fake-claude-server${path.extname(binary)}`)
  if (!fs.existsSync(fake)) throw new Error(`build the fake claude first (see the top of this file): ${fake} is missing`)
  env.AGENT_DESK_PI_CLAUDE = fake
  server = await startServer({ binary, webDist, home: path.join(scratch, 'home'), env })
  browser = await openBrowser(scratch, problems)
  const { evaluate, settle, rpc, click } = browser
  const shot = (name) => browser.shot(out, name)
  const need = async (selector, text) => {
    if (!await click(selector, text)) problems.push(`nothing to click: ${selector}${text ? ` "${text}"` : ''}`)
    await settle()
  }
  const escape = async () => {
    await browser.press('Escape', 'Escape', 27)
    await settle()
  }
  /** Closes whatever dialog is open, and fails when the page itself is gone. */
  const closeDialog = async () => {
    if (await evaluate(`Boolean(document.querySelector('[role="dialog"]'))`)) await escape()
    if (!await evaluate(`Boolean(document.querySelector('.app .sidebar'))`)) problems.push('the app is no longer on screen')
    if (await evaluate(`Boolean(document.querySelector('[role="dialog"]'))`)) problems.push('a dialog did not close')
  }

  await browser.open(server.url)
  await until('the home screen', () => evaluate(`Boolean(document.querySelector('.home .home-composer textarea'))`))
  await settle()
  await shot('home')
  const homeText = await evaluate('document.body.innerText')
  fs.writeFileSync(path.join(out, 'home.txt'), homeText.replaceAll(scratch, '<scratch>'))
  if (await evaluate('location.search.includes("t=")')) problems.push('the token stayed in the address')

  await need('.onboarding button')
  // The dialog's code is loaded on first use.
  await until('the settings dialog', () => evaluate(`Boolean(document.querySelector('.settings-tabs [role="tab"]'))`), 10_000).catch(() => {})
  await settle()
  const tabs = await evaluate(`[...document.querySelectorAll('.settings-tabs [role="tab"]')].map((tab) => tab.textContent.trim())`)
  if (tabs.length !== 10) problems.push(`expected 10 settings tabs, got ${tabs.length}`)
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

  if (!rpc.hello) problems.push('no hello frame')
  else {
    const typeErrors = await typeCheckHello(rpc.hello)
    if (typeErrors) problems.push(`hello does not match AppState in web/src/types.ts:\n${typeErrors}`)
  }
  // A refusal is expected only from the stubs listed as Unavailable; none of these steps saves anything.
  for (const failure of rpc.refused) problems.push(`request refused: ${failure}`)

  console.log(`requests answered: ${[...rpc.called].sort().join(', ')}`)
  console.log(`screenshots: ${out}`)
} catch (error) {
  problems.push(error.stack ?? String(error))
} finally {
  await browser?.close()
  await stopServer(server, problems)
  await removeScratch(scratch, out, ['home', 'user', 'browser', 'hello.ts', 'tsconfig.json'])
}

if (problems.length) {
  console.error(`FAILED (${problems.length})\n- ${problems.join('\n- ')}`)
  process.exit(1)
}
console.log('ok: no console errors, no failed requests, hello matches AppState')
