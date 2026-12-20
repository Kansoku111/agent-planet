// Opens the built UI against a freshly built ad-server in a headless browser and fails on console
// errors, failed requests, or a `hello` frame that does not match web/src/types.ts.
//
//   npm run build && cargo build -p ad-server --bins --example fake-claude-server && node scripts/ui-smoke.mjs
//
// Options: --bin <ad-server executable>  --web-dist <built UI>  --out <folder for screenshots>
// The server gets a temporary data folder and a free port; it and the browser are stopped at the end.
// The CL and AG tasks it opens run the fake claude (which also plays `agy`), and the GP task the
// scripted Codex app-server of crates/ad-codex/tests; the real ones are never run. A CL turn must
// show as finished only with its answer, also when it ends while the page is hidden.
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
  env.AGENT_PLANET_CLAUDE = fake
  env.AGENT_PLANET_AGY = fake
  // The fake writes the conversation file the CL chat reads only under CLAUDE_CONFIG_DIR.
  env.CLAUDE_CONFIG_DIR = path.join(env.USERPROFILE, '.claude')
  env.FAKE_AGY_PUBLIC_MODELS = '1'
  const skillDir = path.join(env.USERPROFILE, '.codex', 'skills', 'smoke-skill')
  fs.mkdirSync(skillDir, { recursive: true })
  fs.writeFileSync(path.join(skillDir, 'SKILL.md'), '---\nname: smoke-skill\ndescription: Smoke test skill\n---\nThis is the smoke test skill body.\n')
  // GP: the scripted app-server. Only the presence of codex-home/auth.json says "signed in
  // before" (nothing is read from it); the fake answers the account itself.
  const fakeCodex = path.join(root, 'crates', 'ad-codex', 'tests', 'fake', 'app-server.mjs')
  const codexArgs = [fakeCodex, '--log', path.join(scratch, 'codex.log'), '--control', path.join(scratch, 'codex-control.json')]
  const codex = path.join(scratch, process.platform === 'win32' ? 'codex.cmd' : 'codex.sh')
  fs.writeFileSync(codex, process.platform === 'win32'
    ? `@"${process.execPath}" ${codexArgs.map((arg) => `"${arg}"`).join(' ')} %*\r\n`
    : `#!/bin/sh\nexec "${process.execPath}" ${codexArgs.map((arg) => `'${arg}'`).join(' ')} "$@"\n`, { mode: 0o755 })
  env.AGENT_PLANET_CODEX = codex
  fs.mkdirSync(path.join(scratch, 'home', 'codex-home'), { recursive: true })
  fs.writeFileSync(path.join(scratch, 'home', 'codex-home', 'auth.json'), '{}')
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

  const setInput = (selector, value) => evaluate(`(() => { const field = document.querySelector(${JSON.stringify(selector)}); const set = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value').set; set.call(field, ${JSON.stringify(value)}); field.dispatchEvent(new Event('input', { bubbles: true })) })()`)
  // Presets only append to the draft. Exercise editing from the menu with a narrow viewport.
  const presetButton = 'button[aria-label="指示文プリセット"]'
  const presetItem = '.prompt-preset-row [role="menuitem"]'
  await need('button[aria-label="サイドバーを閉じる"]')
  const desktop = await evaluate('({width: innerWidth, height: innerHeight})')
  await browser.send('Emulation.setDeviceMetricsOverride', { width: 375, height: 812, deviceScaleFactor: 1, mobile: true })
  await need(presetButton)
  if (!await evaluate(`document.querySelectorAll('.menu-scroll .prompt-preset-row').length === 6 && document.querySelector('.home').scrollWidth <= innerWidth`)) problems.push('initial presets or phone layout')
  await shot('presets-mobile')
  await need(presetItem, '追加')
  await setInput('.prompt-preset-fields input', 'テスト用')
  await setInput('.prompt-preset-fields textarea', '一行目\n二行目')
  await evaluate(`(() => { const select = document.querySelector('.prompt-preset-fields select'); select.selectedIndex = 1; select.dispatchEvent(new Event('change', { bubbles: true })) })()`)
  await need('.modal-actions button', '保存')
  await browser.send('Emulation.setDeviceMetricsOverride', { ...desktop, deviceScaleFactor: 1, mobile: false })
  await need('button[aria-label="サイドバーを開く"]')
  await setInput('.home-composer textarea', '下書き')
  await need(presetButton)
  await need('[aria-label="テスト用 をお気に入りに追加"]')
  if (!await evaluate(`document.querySelector('.prompt-preset-row')?.innerText.includes('テスト用') && document.querySelector('.menu-heading')?.innerText.includes('お気に入り')`)) problems.push('favorite preset not first')
  await need(presetItem, 'テスト用')
  if (await evaluate(`document.querySelector('.home-composer textarea')?.value`) !== '下書き\n一行目\n二行目') problems.push('preset overwrote or sent the home draft')
  await setInput('.home-composer textarea', '')
  await need(presetButton)
  await need(presetItem, '管理')
  await need('.prompt-preset-list button', 'テスト用My PC')
  await setInput('.prompt-preset-fields input', '改名')
  await need('.modal-actions button', '保存')
  await need('.prompt-preset-list button', '改名My PC')
  await need('.prompt-preset-delete')
  await need('.modal-actions button', '削除')
  if (await evaluate(`document.querySelector('.prompt-preset-list')?.innerText.includes('改名')`)) problems.push('preset was not deleted')
  await closeDialog()

  await need('.onboarding button')
  // The dialog's code is loaded on first use.
  await until('the settings dialog', () => evaluate(`Boolean(document.querySelector('.settings-tabs [role="tab"]'))`), 10_000).catch(() => {})
  await settle()
  const tabs = await evaluate(`[...document.querySelectorAll('.settings-tabs [role="tab"]')].map((tab) => tab.textContent.trim())`)
  if (tabs.length !== 11) problems.push(`expected 11 settings tabs, got ${tabs.length}`)
  for (const [index, label] of tabs.entries()) {
    await need('.settings-tabs [role="tab"]', label)
    if (label === '情報') {
      await until('the installed agy version in Settings', () => evaluate(`[...document.querySelectorAll('.update-row')].some(row => row.innerText.includes('Antigravity（agy）') && row.innerText.includes('1.5.20'))`))
    }
    if (label === '一般') {
      const picker = `document.querySelector('.settings-section select:has(option[value="brave"])')`
      if (await evaluate(`${picker}?.value`) !== 'auto') problems.push('missing automatic browser selection')
      await evaluate(`${picker}.value='brave'; ${picker}.dispatchEvent(new Event('change',{bubbles:true}))`)
      await until('Brave selected', () => evaluate(`${picker}?.value==='brave'`))
    }
    await shot(`settings-${index}`)
    if (label === 'モデル') {
      const [first, second, third] = rpc.hello.catalog.models.filter(model => model.provider === 'openai-codex')
      const size = `document.querySelector('.context-size select')`
      const rows = `Array.from(document.querySelectorAll('.context-size .ab-model-controls'), row => [row.querySelector('button').textContent, row.querySelector('select').value])`
      const reopenModels = async () => {
        await need('.settings-tabs [role="tab"]', '一般')
        await need('.settings-tabs [role="tab"]', 'モデル')
      }
      const changeSize = async (value, field = size) => {
        await evaluate(`${field}.value = ${JSON.stringify(value)}; ${field}.dispatchEvent(new Event('change', { bubbles: true }))`)
        await until('the selected context size to change', () => evaluate(`${field}.value === ${JSON.stringify(value)}`))
      }
      await need('.context-size .ab-picker')
      await need('[role="menu"] .menu-label', first.name)
      const options = await evaluate(`[...${size}.options].map(o => o.value)`)
      if (!options.includes('128000') || options.some(n => Number(n) > first.maxContextWindow)) problems.push(`ChatGPT context options: ${options}`)
      await changeSize('128000')
      await need('.context-size .account-head button')
      await need('.context-size .ab-model-controls:last-child .ab-picker')
      if (await evaluate(`[...document.querySelectorAll('[role="menu"] .menu-label')].some(el => el.textContent === ${JSON.stringify(first.name)})`)) problems.push('context picker offers a duplicate model')
      await need('[role="menu"] .menu-label', second.name)
      const last = `document.querySelector('.context-size .ab-model-controls:last-child select')`
      if (await evaluate(`${last}.value !== ''`)) problems.push('context size leaked to a different model')
      await changeSize('64000', last)
      await reopenModels()
      const saved = await evaluate(rows)
      if (saved.length !== 2 || !saved.some(([name, size]) => name.endsWith(first.name) && size === '128000') || !saved.some(([name, size]) => name.endsWith(second.name) && size === '64000')) problems.push(`saved context rows: ${JSON.stringify(saved)}`)
      await shot('model-context')
      const toggleVisibility = (model) => need(`input[aria-label="${model.name} をモデルピッカーに表示"]`)
      await need('.model-visibility-toggle')
      await toggleVisibility(second)
      await toggleVisibility(third)
      await need('.model-visibility-toggle')
      if (!await evaluate(`${rows}.length === 1 && ${size}.value === '128000'`)) problems.push('a hidden model still has a context row')
      await need('.context-size .ab-picker')
      if (await evaluate(`[...document.querySelectorAll('[role="menu"] .menu-label')].some(el => el.textContent === ${JSON.stringify(third.name)})`)) problems.push('context picker offers a hidden model')
      await escape()
      await need('.model-visibility-toggle')
      await toggleVisibility(second)
      await toggleVisibility(third)
      await need('.model-visibility-toggle')
      if (!await evaluate(`${rows}.some(([name, value]) => name.endsWith(${JSON.stringify(second.name)}) && value === '64000')`)) problems.push('showing a model lost its context size')
      await need(`.context-size button[aria-label="ChatGPT / ${second.name} の設定を削除"]`)
      await reopenModels()
      if (!await evaluate(`${rows}.length === 1 && ${size}.value === '128000'`)) problems.push('removing a context row changed another model')
      await need('.provider-visibility summary')
      const toggleProvider = (name) => need('.provider-visibility label', name)
      await toggleProvider('Command Code')
      await toggleProvider('Claude API')
      await shot('provider-visibility')
      await toggleProvider('ChatGPT')
      if (!await evaluate(`document.querySelector('.context-size .ab-picker').disabled`)) problems.push('hidden provider still offers context settings')
      await toggleProvider('ChatGPT')
      if (await evaluate(`${size}.value !== '128000'`)) problems.push('provider filter reset a context size')
      await changeSize('')
      await need('.settings-section .ab-model-grid .ab-picker')
      const menu = await evaluate(`document.querySelector('[role="menu"]').innerText`)
      if (!menu.includes('Claude Code') || menu.includes('Command Code')) problems.push(`filtered workflow menu: ${menu}`)
      await escape()
    }
  }
  await closeDialog()

  await need('.home-composer button[title="モデル（ホイールで切り替え）"]')
  const filteredMenu = await evaluate(`document.querySelector('[role="menu"]').innerText`)
  if (!filteredMenu.includes('ChatGPT') || /Command Code|Claude（API）|API キーを設定/.test(filteredMenu)) problems.push(`filtered home menu: ${filteredMenu}`)
  await escape()

  // The team dialog, the new-task buttons of "My PC", and the composer's menus.
  await need('.tm-button')
  await shot('team-start')
  // The leader's Antigravity models: each model once, its levels in the level picker (AGY lists
  // one model per level). Nothing is saved: the dialog is closed without starting.
  await need('.team-leader-picker .ab-picker')
  const leaderMenu = await evaluate(`[...document.querySelectorAll('.menu-scroll')].map((menu) => menu.innerText).join('\\n')`)
  if (leaderMenu.includes('Command Code')) problems.push('hidden Command Code placeholder in team picker')
  if ((leaderMenu.match(/^Gemini Test$/gm) ?? []).length !== 1 || /\((High|Low)\)/.test(leaderMenu)) problems.push(`the leader's Antigravity models: ${JSON.stringify(leaderMenu)}`)
  await evaluate(`[...document.querySelectorAll('.menu-scroll [role^=menuitem], .menu-scroll button')].find((item) => item.textContent.trim() === 'Gemini Test')?.click()`)
  await settle()
  await need('.team-leader-picker .ab-effort')
  const leaderLevels = await evaluate(`[...document.querySelectorAll('[role="menu"] [role^="menuitem"]')].map((item) => item.textContent.trim())`)
  if (leaderLevels.join() !== '低,高') problems.push(`the levels of the leader's Gemini Test: ${JSON.stringify(leaderLevels)}`)
  await escape()
  // The child models: duplicating an AGY model at another level hides the level already taken by the other row.
  await need('.team-models .account-head button', 'モデルを選択')
  await evaluate(`[...document.querySelectorAll('.menu-scroll [role^=menuitem], .menu-scroll button')].find((item) => item.textContent.trim() === 'Gemini Test')?.click()`)
  await settle()
  await escape()
  await need('.team-model-row .team-model-duplicate')
  await need('.team-model-row .ab-effort')
  const rowLevels = await evaluate(`[...document.querySelectorAll('[role="menu"] [role^="menuitem"]')].map((item) => item.textContent.trim())`)
  if (rowLevels.join() !== '低') problems.push(`the duplicated row's available levels for Gemini Test: ${JSON.stringify(rowLevels)}`)
  await escape()
  // A starred tag is saved at once and offered to the other rows (and later teams).
  await need('.team-model-row .team-role-button')
  await evaluate(`(() => {
    const input = document.querySelector('.team-role-edit input')
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, 'レビュー')
    input.dispatchEvent(new Event('input', { bubbles: true }))
  })()`)
  await settle()
  await need('.team-role-edit .team-role-star')
  await until('the starred tag', () => evaluate(`document.querySelector('.team-role-star')?.getAttribute('aria-pressed') === 'true'`), 5_000).catch(() => {})
  await shot('team-role-starred')
  await escape()
  await evaluate(`document.querySelectorAll('.team-model-row')[1]?.querySelector('.team-role-button')?.click()`)
  await settle()
  await need('.team-role-starred .team-role-chip', 'レビュー')
  const rowTags = await evaluate(`[...document.querySelectorAll('.team-model-row .team-role-chip')].map((chip) => chip.textContent.trim())`)
  if (rowTags.join() !== 'レビュー,レビュー') problems.push(`the rows' tags after picking a starred one: ${JSON.stringify(rowTags)}`)
  await closeDialog()
  // Settings lists the starred tag, and renaming it keeps it starred.
  await need('.sidebar-bottom .nav-button')
  await need('.settings-tabs [role="tab"]', 'エージェントチーム')
  if (!await evaluate(`Boolean(document.querySelector('.mode-section-head[aria-expanded="true"]'))`)) problems.push('the team settings section should start expanded')
  await need('.team-tags .team-tag-row')
  await evaluate(`(() => {
    const input = document.querySelector('.team-tag-edit input')
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, '指摘')
    input.dispatchEvent(new Event('input', { bubbles: true }))
  })()`)
  await settle()
  await shot('team-tags-edit')
  await need('.team-tag-edit .button.primary', '保存')
  await until('the renamed tag', () => evaluate(`[...document.querySelectorAll('.team-tags .team-tag-row')].map((row) => row.innerText.trim()).join() === '指摘'`), 5_000)
    .catch(() => problems.push('the starred tag was not renamed in Settings'))
  await shot('team-tags')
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

  // GP and AG tasks are laid out as a CL task: the field mid-screen until something is said and
  // then in the column, the task's state and actions in the header, rows aligned with CL's.
  const layout = () => evaluate(`(() => {
    const view = document.querySelector('.agent-view')
    const row = document.querySelector('.task-group .thread-row.active .thread-button')
    return {
      fresh: view?.classList.contains('fresh') ?? null,
      docked: Boolean(view?.querySelector('.dock .column > .composer')),
      state: view?.querySelector('.main-header .terminal-status')?.textContent.trim() ?? null,
      actions: Boolean(view?.querySelector('.main-header button[aria-label="その他の操作"]')),
      mark: view?.querySelector('.main-header .cl-mark')?.textContent ?? null,
      rowPadding: row ? getComputedStyle(row).paddingLeft : null,
    }
  })()`)
  const expectLayout = async (what, want) => {
    const got = await layout()
    for (const [key, value] of Object.entries(want)) if (got[key] !== value) problems.push(`${what}: ${key} is ${JSON.stringify(got[key])}, expected ${JSON.stringify(value)}`)
  }
  const fillDraft = (text) => evaluate(`(() => { const field = document.querySelector('.agent-view .composer textarea'); const set = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set; set.call(field, ${JSON.stringify(text)}); field.dispatchEvent(new Event('input', { bubbles: true })) })()`)
  const send = async (text) => {
    await fillDraft(text)
    await settle()
    await need('.agent-view .send-button')
  }
  const picker = 'button[aria-label="モデルと推論の深さ"]'
  const pickerText = () => evaluate(`document.querySelector('${picker}')?.innerText.replace(/\\s+/g, ' ').trim() ?? ''`)
  /** Picks an entry of the open model menu's column (0: models, 1: levels). */
  const pick = (column, label) => evaluate(`(() => {
    const items = [...(document.querySelectorAll('.terminal-picker-columns .menu-scroll')[${column}]?.querySelectorAll('[role=menuitem], [role=menuitemradio], button') ?? [])]
    const item = items.find((entry) => entry.textContent.trim() === ${JSON.stringify(label)})
    item?.click()
    return Boolean(item)
  })()`)

  // An Rpi task leading a team starts with its TM mark too: it lines up like the others.
  const markedRow = await evaluate(`(() => {
    const button = document.createElement('button')
    button.className = 'thread-button'
    button.innerHTML = '<span class="cl-mark tm-mark small">TM</span><span class="thread-title">x</span>'
    document.querySelector('.task-group').appendChild(button)
    const padding = getComputedStyle(button).paddingLeft
    button.remove()
    return padding
  })()`)
  if (markedRow !== '10px') problems.push(`a row that starts with a mark: padding ${markedRow}, expected 10px`)

  await need('.ag-button')
  await until('the AG task', () => evaluate(`document.querySelector('.agent-view .main-header .cl-mark')?.textContent === 'AG'`))
  await settle()
  await expectLayout('a new AG task', { fresh: true, docked: true, state: '待機中', actions: true, mark: 'AG', rowPadding: '10px' })
  await shot('ag-new')
  // AGY lists a model once per level; the menu shows the model once and its levels apart.
  await need(picker)
  const columns = await evaluate(`[...document.querySelectorAll('.terminal-picker-columns .menu-scroll')].map((column) => column.innerText)`)
  if (!columns[0]?.includes('Gemini Test') || columns[0].includes('(High)') || columns[0].includes('(Low)')) problems.push(`the AG models: ${JSON.stringify(columns[0])}`)
  if (!await pick(0, 'Gemini Test')) problems.push('the AG model menu has no Gemini Test')
  await settle()
  const levels = await evaluate(`document.querySelectorAll('.terminal-picker-columns .menu-scroll')[1]?.innerText ?? ''`)
  if (!levels.includes('低') || !levels.includes('高')) problems.push(`the levels of Gemini Test: ${JSON.stringify(levels)}`)
  if (!await pick(1, '高')) problems.push('no level 高 to pick')
  await until('the AG model to be saved', async () => /Gemini Test.*高/.test(await pickerText())).catch((error) => problems.push(error.message))
  await settle()
  const agyVisibility = 'input[aria-label="Antigravity Gemini Test をモデルピッカーに表示"]'
  const changeAgyVisibility = async (visible) => {
    await need('.sidebar-bottom .nav-button')
    await need('.settings-tabs [role="tab"]', 'モデル')
    await need('.model-visibility-toggle')
    await until('the AG model visibility setting', () => evaluate(`document.querySelector(${JSON.stringify(agyVisibility)})?.checked === ${!visible}`))
    await need(agyVisibility)
    await until('the AG model visibility to be saved', () => evaluate(`document.querySelector(${JSON.stringify(agyVisibility)})?.checked === ${visible}`))
    await closeDialog()
  }
  await changeAgyVisibility(false)
  if (!/Gemini Test.*高/.test(await pickerText())) problems.push('Hiding the AG model changed the current model or level')
  await need(picker)
  const hiddenAgy = await evaluate(`document.querySelector('.terminal-picker-columns .menu-scroll')?.innerText ?? ''`)
  if (hiddenAgy.includes('Gemini Test') || !hiddenAgy.includes('AGY の既定')) problems.push(`the hidden AG model menu: ${JSON.stringify(hiddenAgy)}`)
  await escape()
  await fillDraft('AG')
  await need(`.agent-view ${presetButton}`)
  await need(presetItem, '原因調査のみ')
  if (!await evaluate(`document.querySelector('.agent-view textarea')?.value.startsWith('AG\\nまだ修正')`)) problems.push('preset lost the AG draft')
  await fillDraft('hello')
  await need('.agent-view button[aria-label="Skills"]')
  await until('the AG skills list', () => evaluate(`document.querySelector('.skill-picker-row')?.textContent.includes('smoke-skill')`))
  await need('.skill-picker-row [role="menuitem"]')
  await until('the skill and original draft', () => evaluate(`document.querySelector('.agent-view textarea')?.value === '/smoke-skill hello'`))
  await need('.agent-view button[aria-label="Skills"]')
  await need('.skill-picker-row [aria-label="smoke-skill をお気に入りに追加"]')
  await need('.agent-view .send-button')
  await until('the selected skill reaching AGY', () => evaluate(`document.querySelector('.agent-view')?.innerText.includes('This is the smoke test skill body.')`))
  await settle()
  await expectLayout('an AG task after a turn', { fresh: false, docked: true, state: '待機中', mark: 'AG' })
  await shot('ag-turn')
  await need('.agent-view .main-header button[aria-label="サイドチャット"]')
  await until('the AG side chat field', () => evaluate(`Boolean(document.querySelector('.side-chat-panel textarea'))`))
  await setInput('.side-chat-panel textarea', 'What happened?')
  await need('.side-chat-panel .send-button')
  await until('the AG side answer', () => evaluate(`document.querySelector('.side-chat-panel .agent-text')?.innerText.includes('What happened?') || document.querySelector('.side-chat-panel .side-chat-turns')?.innerText.includes('echo:')`))
  await need('.side-chat-panel button[aria-label="パネルを閉じる"]')
  // 「セッションのデータ」: the skill the turn loaded; AGY does not report compactions.
  await need('.agent-view .main-header button', '開く')
  await need('[role="menuitem"]', 'セッションのデータ')
  await until('the AG session data', () => evaluate(`document.querySelector('.session-data-panel')?.innerText.includes('smoke-skill')`)).catch((error) => problems.push(error.message))
  if (await evaluate(`document.querySelector('.session-data-panel')?.innerText.includes('圧縮')`)) problems.push('the AG session data counts compactions')
  await shot('ag-session-data')
  await need('.session-data-panel button[aria-label="閉じる"]')
  await changeAgyVisibility(true)
  await need(picker)
  await until('the restored AG model in the picker', () => evaluate(`document.querySelector('.terminal-picker-columns .menu-scroll')?.innerText.includes('Gemini Test')`))
  await escape()
  await need('.agent-view .main-header button', '開く')
  await need('[role="menuitem"]', '独立レビュー')
  await until('review options from the AG task', () => evaluate(`document.querySelector('[role="dialog"] h2')?.textContent === '独立レビュー'`))
  await closeDialog()
  // Away and back via a hit in the saved conversation, not just a title match.
  await need('.new-task-button')
  await need('.sidebar button[aria-label="会話履歴を検索"]')
  await until('focus on the history search field', () => evaluate(`document.activeElement === document.querySelector('.history-search input')`))
  await setInput('.history-search input', 'This is the smoke test skill body')
  await need('.history-search button[type="submit"]')
  await until('the AG history hit', () => evaluate(`document.querySelector('.history-search button.history-hit')?.textContent.includes('This is the smoke test skill body')`)).catch(async (error) => {
    const details = await evaluate(`({ text: document.querySelector('.history-search')?.innerText, query: document.querySelector('.history-search input')?.value, alerts: [...document.querySelectorAll('[role=alert]')].map(node => node.innerText) })`)
    throw new Error(`${error.message}: ${JSON.stringify(details)}, requests=${[...rpc.called].join(',')}, refusals=${rpc.refused}`)
  })
  await need('.history-search button.history-hit')
  await until('the AG task again', () => evaluate(`document.querySelector('.agent-view .main-header .cl-mark')?.textContent === 'AG'`)).catch((error) => problems.push(error.message))
  await settle()
  if (!/Gemini Test.*高/.test(await pickerText())) problems.push(`the AG model after coming back: ${JSON.stringify(await pickerText())}`)
  // The mode too; then a new AG task starts as this one was left.
  await need('.agent-view button[aria-label^="モード"]')
  await evaluate(`[...document.querySelectorAll('[role="menu"] [role^="menuitem"]')].find((item) => item.textContent.trim() === '計画のみ')?.click()`)
  await until('the AG mode to be saved', () => evaluate(`Boolean(document.querySelector('.agent-view button[aria-label="モード: 計画のみ"]'))`)).catch((error) => problems.push(error.message))
  await need('.ag-button')
  await until('a second AG task', () => evaluate(`document.querySelector('.agent-view.fresh .main-header .cl-mark')?.textContent === 'AG'`)).catch((error) => problems.push(error.message))
  await settle()
  const startedWith = { model: await pickerText(), mode: await evaluate(`document.querySelector('.agent-view button[aria-label^="モード"]')?.getAttribute('aria-label')`) }
  if (!/Gemini Test.*高/.test(startedWith.model) || startedWith.mode !== 'モード: 計画のみ') problems.push(`a new AG task starts with ${JSON.stringify(startedWith)}, not the last choice`)
  // A skill starred on one AG task is ready to insert on the next, without opening the menu.
  await until('the AG favorite', () => evaluate(`Boolean(document.querySelector('.agent-view button[aria-label="smoke-skill を入力"]'))`))
  await need('.agent-view button[aria-label="smoke-skill を入力"]')
  await until('the favorite inserted in the new AG task', () => evaluate(`document.querySelector('.agent-view textarea')?.value === '/smoke-skill '`))
  await need(picker)
  if (!await pick(0, 'Gemini 4 Neon')) problems.push('no priced model in the AG picker')
  await escape()
  await until('the priced AG model', async () => /Gemini 4 Neon/.test(await pickerText()))
  await send('check the API equivalent')
  await until('the AG API equivalent below the reply', () => evaluate(`document.querySelector('.agent-view .usage-cost')?.textContent.includes('$')`))
  await until('the AG context ring', () => evaluate(`Boolean(document.querySelector('.agent-view .composer-right .usage svg'))`)).catch((error) => problems.push(error.message))

  await need('.gp-button')
  await until('the GP task', () => evaluate(`document.querySelector('.agent-view .main-header .cl-mark')?.textContent === 'GP' && !document.querySelector('.agent-view .turn')`))
  await settle()
  await expectLayout('a new GP task', { fresh: true, docked: true, state: '待機中', actions: true, mark: 'GP', rowPadding: '10px' })
  await shot('gp-new')
  await send('hello')
  await until('the GP reply', () => evaluate(`document.querySelector('.agent-view')?.innerText.includes('Hello from the fake.')`)).catch((error) => problems.push(error.message))
  await until('the GP context ring', () => evaluate(`Boolean(document.querySelector('.agent-view .composer-right .usage svg'))`)).catch((error) => problems.push(error.message))
  await settle()
  await expectLayout('a GP task after a turn', { fresh: false, docked: true, state: '待機中', mark: 'GP' })
  await shot('gp-turn')
  await need('.new-task-button')

  // CL: the summary saying Claude Code stopped arrives at once, the answer with a read, and a
  // hidden page reads nothing on its own. A finished turn must never show (with its usage line)
  // before its answer. Hidden is played by overriding document.hidden; the fake ends an
  // `approve` turn with "approved" once Yes is chosen.
  await need('.cl-button')
  const clField = '.terminal-view textarea[aria-label="Claude に送るメッセージ"]'
  await until('the CL chat', () => evaluate(`Boolean(document.querySelector(${JSON.stringify(clField)}))`))
  await evaluate(`(() => {
    window.smokeHidden = false
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => window.smokeHidden })
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => window.smokeHidden ? 'hidden' : 'visible' })
    window.smokeEarly = []
    new MutationObserver(() => {
      const turn = [...document.querySelectorAll('.terminal-chat .turn')].at(-1)
      if (turn && window.smokeAsked && turn.innerText.includes(window.smokeAsked) && !turn.querySelector('.working') && !turn.innerText.includes('approved')) window.smokeEarly.push(window.smokeAsked)
    }).observe(document.body, { subtree: true, childList: true, characterData: true })
  })()`)
  const yes = `[...document.querySelectorAll('.terminal-dialog-option')].find((button) => button.textContent.includes('Yes'))`
  const finishTurn = async (asked, hidden) => {
    await evaluate(`window.smokeAsked = ${JSON.stringify(asked)}`)
    await setInput(clField, asked)
    await need('.terminal-view button[aria-label="送信"]')
    await until(`the approval for "${asked}"`, () => evaluate(`Boolean(${yes})`))
    if (hidden) await evaluate(`window.smokeHidden = true; document.dispatchEvent(new Event('visibilitychange'))`)
    await evaluate(`${yes}.click()`)
    await until(`the answer to "${asked}"`, () => evaluate(`(() => {
      const turn = [...document.querySelectorAll('.terminal-chat .turn')].at(-1)
      return Boolean(turn && !turn.querySelector('.working') && turn.innerText.includes('approved'))
    })()`), 10_000).catch((error) => problems.push(error.message))
    if (hidden) await evaluate(`window.smokeHidden = false; document.dispatchEvent(new Event('visibilitychange'))`)
  }
  await finishTurn('approve while shown', false)
  await finishTurn('approve while hidden', true)
  const early = await evaluate('window.smokeEarly')
  if (early.length) problems.push(`a CL turn showed as finished before its answer: ${JSON.stringify([...new Set(early)])}`)
  await settle()
  await shot('cl-turn')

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
  await removeScratch(scratch, out, ['home', 'user', 'browser', 'hello.ts', 'tsconfig.json', 'codex.cmd', 'codex.sh', 'codex.log', 'codex-control.json'])
}

if (problems.length) {
  console.error(`FAILED (${problems.length})\n- ${problems.join('\n- ')}`)
  process.exit(1)
}
console.log('ok: no console errors, no failed requests, hello matches AppState')
