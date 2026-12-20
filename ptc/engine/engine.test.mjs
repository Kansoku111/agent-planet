// Contract of the PTC engine as the Rust host will use it (PROTOCOL.md): spoken to directly over
// stdio, with sh answered by the host. No model and no network.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import readline from 'node:readline'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ptc-engine-test-'))
const { NODE_TEST_CONTEXT, ...env } = process.env
const engine = spawn(process.execPath, [path.join(import.meta.dirname, 'worker.mjs')], { cwd: dir, env: { ...env, PTC_ENGINE_SHELL_HOST: '1' }, stdio: ['pipe', 'pipe', 'inherit'] })
const lines = readline.createInterface({ input: engine.stdout })
const waiting = []
const shellCalls = []
const recallCalls = []
const stray = []
let replyTo = (call) => ({ callId: call.callId, output: 'ran: ' + call.command })
let recallReplyTo = (call) => ({ callId: call.callId, ok: true, output: 'recalled ' + call.action })
lines.on('line', (line) => {
  // Each protocol line starts with a newline of its own, so that text a cell wrote to fd 1 directly
  // stays on a line apart, which the host shows as such.
  if (!line) return
  let message
  try { message = JSON.parse(line) } catch { stray.push(line); return }
  if (message.call === 'sh') { shellCalls.push(message); engine.stdin.write(JSON.stringify(replyTo(message)) + '\n'); return }
  if (message.call === 'recall') { recallCalls.push(message); engine.stdin.write(JSON.stringify(recallReplyTo(message)) + '\n'); return }
  waiting.shift()(message)
})
const next = () => new Promise((resolve) => waiting.push(resolve))
let id = 0
const run = async (code, data) => { const reply = next(); engine.stdin.write(JSON.stringify({ id: ++id, code, data }) + '\n'); return reply }
const runRecall = async (code, data) => { const reply = next(); engine.stdin.write(JSON.stringify({ id: ++id, code, data, recall: true }) + '\n'); return reply }
const ready = next()
// The engine's working directory cannot be removed on Windows until it has exited.
test.after(async () => { const exited = new Promise((r) => engine.once('exit', r)); engine.stdin.end(); await exited; fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 }) })

test('starts with version 2', async () => {
  assert.deepEqual(await ready, { ready: true, version: 2 })
})
test('names survive between cells; the reply carries the cell id', async () => {
  await run('const a = 40; function f(x) { return x + 2 }')
  assert.deepEqual(await run('f(a)'), { id: 2, ok: true, output: '42', ops: {} })
})
test('a thrown error is ok: false and keeps earlier names', async () => {
  const reply = await run('const kept = 1; missing.x')
  assert.equal(reply.ok, false)
  assert.match(reply.output, /^ReferenceError: missing is not defined/)
  assert.equal((await run('kept')).output, '1')
})
test('data arrives without JavaScript quoting', async () => {
  assert.equal((await run('data.t', { t: 'a`${b}\\c' })).output, 'a`${b}\\c')
})
test('sh goes to the host with an absolute cwd, and its reply returns into the running cell', async () => {
  const reply = await run('const r = await sh("git status", { timeout: 9, cwd: "sub" }); r.toUpperCase()')
  assert.equal(reply.output, 'RAN: GIT STATUS')
  const call = shellCalls.at(-1)
  assert.deepEqual({ command: call.command, timeout: call.timeout, cwd: call.cwd }, { command: 'git status', timeout: 9, cwd: path.join(dir, 'sub') })
  assert.equal(call.sandbox_permissions, undefined)
  assert.equal(call.justification, undefined)
})
test('a request for a wider mode carries the mode and its reason as given', async () => {
  replyTo = (call) => ({ callId: call.callId, output: '[not run: refused]' })
  const code = 'await sh("npm install", { sandbox_permissions: "danger-full-access", justification: "cache outside the folder" })'
  assert.equal((await run(code)).output, '[not run: refused]')
  const call = shellCalls.at(-1)
  assert.equal(call.sandbox_permissions, 'danger-full-access')
  assert.equal(call.justification, 'cache outside the folder')
})
test('nested instructions: reads notify once and a first write waits for the host', async () => {
  const target = path.join(dir, 'rules', 'x.fixture'), rule = path.join('rules', 'AGENTS.md')
  fs.mkdirSync(path.dirname(target))
  fs.writeFileSync(path.join(dir, rule), 'child rule')
  fs.writeFileSync(target, 'original')
  const cell = (code, seen = []) => {
    const reply = next()
    engine.stdin.write(JSON.stringify({ id: ++id, code, data: target, instructionWatch: { names: ['AGENTS.md'], maxBytes: 4096, seen } }) + '\n')
    return reply
  }
  const read = await cell('await Promise.all([view(data), read(data), fs.promises.readFile(data)]); fs.readFileSync(data, "utf8")')
  assert.deepEqual(read.instructionFiles, [rule])
  for (const code of ["await write(data, 'x')", "await edit(data, 'original', 'x')", "await editLines(data, 1, 1, 'x')", "fs.writeFileSync(data, 'x')", "await fsp.writeFile(data, 'x')"]) {
    const blocked = await cell(code)
    assert.equal(blocked.ok, false)
    assert.deepEqual(blocked.instructionFiles, [rule])
    assert.equal(fs.readFileSync(target, 'utf8'), 'original')
  }
  const done = await cell("await write(data, 'updated')", [rule])
  assert.equal(done.ok, true)
  assert.equal(done.instructionFiles, undefined)
  assert.equal(fs.readFileSync(target, 'utf8'), 'updated')
})
test('files written by a cell land in the working directory', async () => {
  await run('await write("out/x.txt", "hi")')
  assert.equal(fs.readFileSync(path.join(dir, 'out', 'x.txt'), 'utf8'), 'hi')
})
test('mapping read over files reads their whole contents; explicit line ranges still work', async () => {
  const files = ['a.txt', 'b.txt', 'c.txt']
  const contents = files.map((file) => `first in ${file}\nsecond\nthird`)
  files.forEach((file, i) => fs.writeFileSync(path.join(dir, file), contents[i]))
  assert.deepEqual((await run('JSON.stringify(await Promise.all(data.map(read)))', files)).output, JSON.stringify(contents))
  assert.equal((await run('await read(data, 2, 1)', files[2])).output, 'second')
})
test('a string cut inside an emoji still makes a parseable reply', async () => {
  const reply = await run("'a\u{1F600}b'.slice(0, 2)")
  assert.equal(reply.output, 'a�')
})
test('text written to fd 1 directly stays off the protocol line', async () => {
  assert.equal((await run("fs.writeSync(1, 'abc'); 'done'")).output, 'done')
  assert.deepEqual(stray.splice(0), ['abc'])
})
test('declarations keep their parentheses and win over getter globals', async () => {
  assert.equal((await run('const x = (1, 2); x')).output, '2')
  await run("const crypto = require('node:crypto'); const { a: [b] = [7] } = {}")
  assert.equal((await run('[typeof crypto.createHash, b].join()')).output, 'function,7')
  await run('function f() { return 1 } f = () => 2')
  assert.equal((await run('f()')).output, '2')
})
test('a cell declaring process does not break sh', async () => {
  replyTo = (call) => ({ callId: call.callId, output: call.cwd })
  assert.equal((await run("const process = 1; await sh('cd')")).output, dir)
  await run("globalThis.process = require('node:process')")
})
test('what a timer prints or throws after its call returned shows with the next call', async () => {
  await run("setTimeout(() => { console.log('late'); throw new Error('later') }, 10); const alive = 1")
  await new Promise((r) => setTimeout(r, 200))
  const output = (await run('alive')).output
  assert.match(output, /^\[printed after the previous call returned:\]\nlate\n\[uncaught exception\] Error: later/)
  assert.match(output, /\[this call:\]\n1$/)
})
for (const [name, code] of [
  ['edit', "await edit(data, 'n=1', 'n=2')"],
  ['editLines', "await editLines(data, 2, 2, 'n=2')"],
]) {
  test(`${name} refuses invalid UTF-8 without changing any bytes`, async () => {
    const file = `${name}-sjis.txt`
    const original = Buffer.from('name=\x82\xa0\r\nn=1\r\n', 'latin1') // あ in Shift_JIS
    fs.writeFileSync(path.join(dir, file), original)
    const reply = await run(code, file)
    assert.deepEqual(fs.readFileSync(path.join(dir, file)), original, reply.output)
    assert.equal(reply.ok, false)
    assert.match(reply.output, /not valid UTF-8/)
    assert.equal(reply.changes, undefined)
  })
  test(`${name} keeps a UTF-8 BOM, a literal U+FFFD and CRLF`, async () => {
    const file = `${name}-utf8.txt`
    fs.writeFileSync(path.join(dir, file), '\uFEFFname=あ\uFFFD\r\nn=1\r\n')
    const reply = await run(code, file)
    assert.equal(reply.ok, true, reply.output)
    assert.deepEqual(fs.readFileSync(path.join(dir, file)), Buffer.from('\uFEFFname=あ\uFFFD\r\nn=2\r\n'))
  })
}
test('edit refuses an empty oldText and removes whole lines matched ignoring indentation', async () => {
  fs.writeFileSync(path.join(dir, 'e.txt'), 'a\nb\n')
  assert.match((await run("await edit('e.txt', '', 'x')")).output, /oldText is empty/)
  assert.match((await run("await edit('e.txt', '  ', 'x')")).output, /text not found/)
  assert.equal(fs.readFileSync(path.join(dir, 'e.txt'), 'utf8'), 'a\nb\n')
  fs.writeFileSync(path.join(dir, 'd.txt'), 'f() {\n    one()\n    two()\n}\n')
  assert.match((await run("await edit('d.txt', data.old, '')", { old: '\tone()\n' })).output, /ignoring indentation/)
  assert.equal(fs.readFileSync(path.join(dir, 'd.txt'), 'utf8'), 'f() {\n    two()\n}\n')
})
test('edit and write report available data keys when given undefined', async () => {
  fs.writeFileSync(path.join(dir, 'k.txt'), 'hello\n')
  const miss = await run("await edit('k.txt', data.missing, data.next)", { old: 'hello', next: 'world' })
  assert.equal(miss.ok, false)
  assert.match(miss.output, /oldText and newText must be strings \(got undefined, string; data keys: old, next\)/)
  const noData = await run("await write('k.txt', data?.body)")
  assert.equal(noData.ok, false)
  assert.match(noData.output, /text must be a string \(got undefined; data is undefined\)/)
  const arr = await run("await edit('k.txt', data.old, 'x')", [['hello', 'world']])
  assert.equal(arr.ok, false)
  assert.match(arr.output, /data is an array of length 1/)
  const nonUndef = await run("await edit('k.txt', 123, 'x')", { old: 'hello' })
  assert.equal(nonUndef.ok, false)
  assert.match(nonUndef.output, /got number, string\)/)
  assert.doesNotMatch(nonUndef.output, /data keys/)
})
test('a failing cell lists files already modified in that call', async () => {
  fs.writeFileSync(path.join(dir, 'm2.txt'), 'one\ntwo\n')
  const failed = await run("await write('m1.txt', 'a'); await edit('m2.txt', 'one', 'ONE'); await edit('m2.txt', 'two', 'TWO'); await edit('m2.txt', 'missing', 'x')")
  assert.equal(failed.ok, false)
  assert.match(failed.output, /\[files already modified in this call: m1\.txt, m2\.txt\]/)
  const ok = await run("await write('m3.txt', 'ok')")
  assert.equal(ok.ok, true)
  assert.doesNotMatch(ok.output, /files already modified/)
  const cleanFail = await run("await edit('m2.txt', 'missing', 'x')")
  assert.equal(cleanFail.ok, false)
  assert.doesNotMatch(cleanFail.output, /files already modified/)
})
test('the reply lists the files a cell changed through write, edit and editLines, with their diffs', async () => {
  const body = Array.from({ length: 30 }, (_, i) => 'line ' + (i + 1))
  fs.writeFileSync(path.join(dir, 'c1.txt'), body.join('\r\n') + '\r\n')
  fs.writeFileSync(path.join(dir, 'c2.txt'), 'same\n')
  const reply = await run([
    "await edit('c1.txt', 'line 3\\n', 'three\\n')",
    "await editLines('c1.txt', 25, 26, 'twenty-five')",
    "await write('sub/c3.txt', 'new\\nfile\\n')",
    "await write('c2.txt', 'same\\n')",
    "'done'",
  ].join('; '))
  assert.equal(reply.output, 'done')
  assert.deepEqual(reply.changes, [
    {
      path: path.join(dir, 'c1.txt'),
      diff: [
        '@@ -1,6 +1,6 @@', ' line 1', ' line 2', '-line 3', '+three', ' line 4', ' line 5', ' line 6',
        '@@ -22,8 +22,7 @@', ' line 22', ' line 23', ' line 24', '-line 25', '-line 26', '+twenty-five', ' line 27', ' line 28', ' line 29',
      ].join('\n'),
      added: 2,
      removed: 3,
    },
    { path: path.join(dir, 'sub', 'c3.txt'), diff: '@@ -0,0 +1,2 @@\n+new\n+file', added: 2, removed: 0, created: true },
  ])
  // c2.txt was written with the text it had, so it is not listed; a cell that writes nothing has no changes.
  assert.equal((await run("await read('c1.txt', 1, 1)")).changes, undefined)
})
test('ops counts every helper call the cell made, also inside its own functions, loops and failures', async () => {
  fs.writeFileSync(path.join(dir, 'ops.txt'), 'a\nb\n')
  // Not a source file name, so the fs reads take none of the notes a later test counts on.
  fs.writeFileSync(path.join(dir, 'ops.dat'), 'x')
  // A function declared in one cell and called in a later one counts in the later one.
  await run("const twice = async (f) => { await view(f, 1, 1); await view(f, 2, 1) }")
  const reply = await run([
    "await twice('ops.txt')",
    "for (const f of ['ops.txt', 'ops.txt']) await read(f)",
    "await Promise.all([grep('a', { path: 'ops.txt' }), find('ops.*')])",
    "await edit('ops.txt', 'b', 'c')",
    "await sh('echo x')",
    "await fsp.readFile('ops.dat', 'utf8'); require('fs').writeFileSync('ops2.dat', 'x')",
    "await edit('ops.txt', 'missing', 'y').catch(() => {})",
    "'ok'",
  ].join('; '))
  assert.equal(reply.output, 'ok')
  assert.deepEqual(reply.ops, { view: 2, read: 2, grep: 1, find: 1, edit: 2, sh: 1, fsRead: 1, fsWrite: 1 })
  // The helpers' own reads (view rereads through read, edit reads its file) are not counted again.
  assert.deepEqual((await run("await view('ops.txt')")).ops, { view: 1 })
  // What ran before a throw is counted.
  const failed = await run("await read('ops.txt'); missing.x; await read('ops.txt')")
  assert.equal(failed.ok, false)
  assert.deepEqual(failed.ops, { read: 1 })
})
test('a cell that throws still lists what it changed, and a large diff is cut while its counts stay exact', async () => {
  fs.writeFileSync(path.join(dir, 'big.txt'), '')
  const failed = await run("await write('big.txt', data.join('\\n')); missing.x", Array.from({ length: 1000 }, (_, i) => 'row ' + i))
  assert.equal(failed.ok, false)
  const [change] = failed.changes
  assert.deepEqual({ added: change.added, removed: change.removed, truncated: change.truncated, created: change.created }, { added: 1000, removed: 0, truncated: true, created: undefined })
  assert.equal(change.diff.split('\n').length, 400)
})
test('find lists files as relative paths and skips node_modules, target, dist and junctions', async () => {
  fs.mkdirSync(path.join(dir, 'nav/src/deep'), { recursive: true }); fs.mkdirSync(path.join(dir, 'nav/node_modules/x'), { recursive: true }); fs.mkdirSync(path.join(dir, 'nav/dist'), { recursive: true }); fs.mkdirSync(path.join(dir, 'nav/target'), { recursive: true })
  fs.writeFileSync(path.join(dir, 'nav/src/deep/a.ts'), 'export const CONDEMN = 1\n// two\nfunction condemn() {}\n')
  fs.writeFileSync(path.join(dir, 'nav/src/b.js'), "const x = 'CONDEMN_WILL'\n")
  fs.writeFileSync(path.join(dir, 'nav/node_modules/x/i.js'), 'CONDEMN_WILL\n')
  fs.writeFileSync(path.join(dir, 'nav/dist/d.js'), 'CONDEMN_WILL\n')
  fs.writeFileSync(path.join(dir, 'nav/target/t.js'), 'CONDEMN_WILL\n')
  fs.mkdirSync(path.join(dir, 'outside'), { recursive: true }); fs.writeFileSync(path.join(dir, 'outside/o.js'), 'CONDEMN_WILL\n')
  fs.symlinkSync(path.join(dir, 'outside'), path.join(dir, 'nav/linked'), process.platform === 'win32' ? 'junction' : 'dir')
  assert.equal((await run("(await find('*.{ts,js}', {path: 'nav'})).join('|')")).output, 'nav/src/b.js|nav/src/deep/a.ts')
  assert.equal((await run("(await find('*.js', 'nav')).join('|')")).output, 'nav/src/b.js')
  assert.equal((await run("(await find(/a\\.ts$/, {path: 'nav'})).join('|')")).output, 'src/deep/a.ts'.replace(/^/, 'nav/'))
  assert.equal((await run("(await find('src\\\\deep\\\\*.ts', {path: 'nav'})).length")).output, '1')
  assert.match((await run("await find(undefined, {path: 'nav', all: true})")).output, /nav\/dist\/d\.js[\s\S]*\(5 files\)$/)
  assert.match((await run("(await find('nav')).length")).output, /^2\n\[note: nav is a folder, so it was listed/)
})
test('grep returns matches that print as file:line: text and can be computed with', async () => {
  const shown = await run("await grep('condemn', {path: 'nav', ignoreCase: true})")
  assert.equal(shown.output, "nav/src/b.js:1: const x = 'CONDEMN_WILL'\nnav/src/deep/a.ts:1: export const CONDEMN = 1\nnav/src/deep/a.ts:3: function condemn() {}\n(3 matches in 2 files)")
  assert.equal((await run("(await grep(/CONDEMN/g, 'nav')).map((m) => m.file + '#' + m.line).join(' ')")).output, 'nav/src/b.js#1 nav/src/deep/a.ts#1')
  assert.match((await run("await grep('condemn', {path: 'nav/src/deep/a.ts', context: 1})")).output, /^nav\/src\/deep\/a\.ts-2- \/\/ two\nnav\/src\/deep\/a\.ts:3: function condemn\(\) \{\}/)
  const capped = await run("const g1 = await grep('C', {path: 'nav', max: 1}); g1.join('|') + ' ' + g1.total + ' ' + Object.keys(g1).length")
  assert.match(capped.output, /^nav\/src\/b\.js:1: const x = 'CONDEMN_WILL' 2 1\n\[note: 1 more matches than the 1 returned \(\.total is 2\); per file: nav\/src\/b\.js 1, nav\/src\/deep\/a\.ts 1\]$/)
  fs.writeFileSync(path.join(dir, 'x.lock'), 'ad-ptc 1\n')
  assert.match((await run("await grep('ad-ptc', {path: 'x.lock'})")).output, /\(1 match in 1 file\)$/)
})
test('a string pattern that does not compile is searched with its parentheses, or all of it, as plain text', async () => {
  // 'condemn\(|CONDEMN =' in a cell is the string "condemn(|CONDEMN =".
  const parens = await run("await grep('condemn\\(|CONDEMN =', {path: 'nav/src/deep/a.ts'})")
  assert.equal(parens.ok, true)
  assert.match(parens.output, /^nav\/src\/deep\/a\.ts:1: export const CONDEMN = 1\nnav\/src\/deep\/a\.ts:3: function condemn\(\) \{\}\n\(2 matches in 1 file\)\n\[note: the pattern is not a regular expression \(Unterminated group\), so \( and \) were searched as plain characters; /)
  fs.writeFileSync(path.join(dir, 'plain.txt'), 'a[1 (x\nb\n')
  const plain = await run("await grep('a[1 (', {path: 'plain.txt'})")
  assert.match(plain.output, /^plain\.txt:1: a\[1 \(x\n\(1 match in 1 file\)\n\[note: the pattern is not a regular expression \([^)]+\), so it was searched as plain text; /)
  // A RegExp, and a string that compiles, are searched as given.
  assert.doesNotMatch((await run("await grep(/condemn\\(/, {path: 'nav/src/deep/a.ts'})")).output, /note:/)
})
test('view numbers lines and editLines replaces, inserts, appends and refuses lines out of range', async () => {
  fs.writeFileSync(path.join(dir, 'v.txt'), 'one\r\ntwo\r\nthree\r\n')
  assert.equal((await run("await view('v.txt', 2, 1)")).output, 'v.txt (lines 2-2 of 3)\n2: two')
  assert.match((await run("await view('v.txt', 9, 2)")).output, /has 3 lines; nothing in lines 9-10/)
  assert.match((await run("await editLines('v.txt', 2, 2, 'TWO\\nTWO2')")).output, /lines 2-2 replaced by 2 lines; the file now has 4 lines/)
  assert.match((await run("await editLines('v.txt', 1, 0, 'zero')")).output, /inserted before line 1/)
  await run("await editLines('v.txt', 6, 5, 'end')")
  assert.equal(fs.readFileSync(path.join(dir, 'v.txt'), 'utf8'), 'zero\r\none\r\nTWO\r\nTWO2\r\nthree\r\nend\r\n')
  const bad = await run("await editLines('v.txt', 9, 12, 'x')")
  assert.equal(bad.ok, false)
  assert.match(bad.output, /lines 9-12 are not in v\.txt/)
})
test('static imports and export in a cell run as await import() and plain declarations, keeping line numbers', async () => {
  fs.writeFileSync(path.join(dir, 'm.mjs'), 'export const a = 1\nexport default 2\n')
  assert.equal((await run("import d, { a as b } from './m.mjs'\nimport * as ns from './m.mjs'\nimport './m.mjs'\nd + b + ns.a")).output, '4')
  assert.equal((await run('b + d')).output, '3')
  assert.equal((await run("import { readFileSync } from 'node:fs'\nexport function twice(x) { return 2 * x }\ntwice(readFileSync('m.mjs', 'utf8').length)")).output, '72')
  assert.equal((await run('twice(3)')).output, '6')
  const bad = await run("import {\n  a\n} from './m.mjs'\nnull.x")
  assert.equal(bad.ok, false)
  assert.match(bad.output, /4:/)
  assert.match((await run('import x from')).output, /SyntaxError/)
})
test('a shell search or file dump gets a short note about find, grep and view, a few times, outside the value', async () => {
  const first = await run("const shOut = await sh('Get-ChildItem -Recurse . | Select-String foo'); shOut")
  assert.match(first.output, /\n\[note: find\(glob, \{path\}\) and grep\(pattern, \{path, glob\}\)/)
  assert.equal((await run('shOut.includes("[note")')).output, 'false')
  assert.doesNotMatch((await run("await sh('rg --type ts foo; git commit -m \"fix type error\"')")).output, /\[note:/)
  assert.doesNotMatch((await run("await sh('echo fail | Select-String fail')")).output, /\[note:/)
  await run("await sh('Get-Content a.txt')"); await run("await sh('cat a.txt')")
  assert.doesNotMatch((await run("await sh('Get-Content a.txt')")).output, /\[note:/)
})
test('past max, find returns the first files and notes the rest per folder', async () => {
  for (let i = 0; i < 5; i++) { fs.mkdirSync(path.join(dir, 'big/f' + (i % 2)), { recursive: true }); fs.writeFileSync(path.join(dir, 'big/f' + (i % 2), i + '.txt'), 'x') }
  const shown = await run("const fl = await find('*', {path: 'big', max: 2}); fl.length + ' ' + fl.total + ' ' + fl.join(' ')")
  assert.equal(shown.output, '2 5 big/f0/0.txt big/f0/2.txt\n[note: 3 more files matched than the 2 returned (.total is 5); by folder: big/ 5]')
})
test('reading an unchanged file whole again, with read or view, notes it; a changed file or a range does not', async () => {
  fs.writeFileSync(path.join(dir, 'r.txt'), 'one\ntwo\n')
  assert.doesNotMatch((await run("(await read('r.txt')).length")).output, /note/)
  await run('1')
  assert.match((await run("(await read('r.txt', 1)).length")).output, /\[note: r\.txt has not changed since you read it 2 calls ago\]$/)
  assert.doesNotMatch((await run("(await read('r.txt', 2, 1)).length")).output, /note/)
  assert.match((await run("(await view('r.txt')).length")).output, /2 calls ago/)
  await run("await edit('r.txt', 'two', 'TWO')")
  assert.doesNotMatch((await run("(await read('r.txt')).length")).output, /note/)
})
test('a search over a folder larger than its budget stops and says where', async () => {
  const { spawnSync } = await import('node:child_process')
  const out = spawnSync(process.execPath, ['--input-type=module', '-e', "const F = await import(process.argv[1]); F.setNoteSink((t) => console.log('NOTE ' + t)); const g = await F.grep('zzz', {path: '.'}); console.log('total ' + g.total)", 'file:///' + path.join(import.meta.dirname, 'files.js').replace(/\\/g, '/')], { cwd: dir, env: { ...env, PTC_ENGINE_SEARCH_MS: '-1' }, encoding: 'utf8' })
  assert.match(out.stdout, /NOTE the search stopped after 0 s inside \.\/ with 0 files searched so far; pass path/)
  assert.match(out.stdout, /total 0/)
})
test('write keeps the \\r\\n of a file it replaces when the new text has \\n alone', async () => {
  fs.writeFileSync(path.join(dir, 'w.txt'), 'a\r\nb\r\n')
  assert.match((await run("await write('w.txt', 'a\\nB\\n')")).output, /\(3 lines, \\r\\n kept\)$/)
  assert.equal(fs.readFileSync(path.join(dir, 'w.txt'), 'utf8'), 'a\r\nB\r\n')
  await run("await write('w2.txt', 'x\\ny\\n')")
  assert.equal(fs.readFileSync(path.join(dir, 'w2.txt'), 'utf8'), 'x\ny\n')
})
test('fs reads of a source file name the helpers a few times; fs writes show in the changes and note mixed line endings', async () => {
  fs.writeFileSync(path.join(dir, 'src1.ts'), 'one\r\ntwo\r\n')
  const first = await run("const t1 = await fsp.readFile('src1.ts', 'utf8'); t1.length")
  assert.match(first.output, /^10\n\[note: src1\.ts has \\r\\n line endings: read\(file\) gives its text with \\n alone, view\(file, fromLine, lineCount\) gives numbered lines/)
  assert.equal((await run('t1.includes("[note")')).output, 'false')
  // Not a source file: no note.
  assert.equal((await run("(await fsp.readFile('x.lock', 'utf8')).length")).output, '9')
  assert.match((await run("require('node:fs').readFileSync('src1.ts', 'utf8').length")).output, /\[note: /)
  assert.match((await run("(await require('fs/promises').readFile('src1.ts')).length")).output, /\[note: /)
  // Three notes per engine.
  assert.equal((await run("fs.readFileSync('src1.ts', 'utf8').length")).output, '10')
  const wrote = await run("await fsp.writeFile('src1.ts', 'one\\r\\nTWO\\nthree\\n'); 'ok'")
  assert.match(wrote.output, /^ok\n\[note: src1\.ts had \\r\\n line endings; the text written ends 2 lines with \\n alone \(write, edit and editLines keep \\r\\n\)\]$/)
  assert.deepEqual(wrote.changes.map((c) => [path.basename(c.path), c.added, c.removed]), [['src1.ts', 2, 1]])
  const sync = await run("fs.writeFileSync('src2.ts', 'new\\n'); 'ok'")
  assert.equal(sync.output, 'ok')
  assert.deepEqual(sync.changes.map((c) => [path.basename(c.path), c.created]), [['src2.ts', true]])
})
test('a cell that declares a helper name keeps it for that call only, and says so', async () => {
  fs.writeFileSync(path.join(dir, 'h.txt'), 'a\nb\n')
  assert.match((await run("const view = 'mine'; view.length")).output, /^4\n\[note: view is a helper, so it is the helper again from the next call, also inside functions this call defined; keep this call's value under another name\]$/)
  assert.equal((await run("await view('h.txt', 2, 1)")).output, 'h.txt (lines 2-2 of 2)\n2: b')
  assert.equal((await run("const fs = require('fs'); const fsp = require('node:fs/promises'); const path = require('node:path'); typeof fs.readFileSync")).output, 'function')
  assert.match((await run("function read() { return 1 } const path = 'x'; read()")).output, /^1\n\[note: read, path are helpers, so they are the helper again/)
  assert.equal((await run("[typeof path.join, (await read('h.txt')).length].join()")).output, 'function,4')
  // Another object under a module's name is news; the module itself again is not.
  assert.match((await run("const path = require('path').posix; path.sep")).output, /^\/\n\[note: path is a helper/)
  assert.equal((await run('path.sep')).output, path.sep)
})
test('a helper name that cannot be set back is said, and the engine keeps answering', async () => {
  const stuck = await run("Object.defineProperty(globalThis, 'editLines', { value: 1, configurable: false }); 'set'")
  assert.match(stuck.output, /^set\n\[note: editLines could not be set back to the helper\]$/)
  assert.equal((await run('1 + 1')).output, '2')
})
test('a missing path gets the nearest one that exists', async () => {
  fs.mkdirSync(path.join(dir, 'near/作業場/game/logic'), { recursive: true })
  fs.writeFileSync(path.join(dir, 'near/作業場/game/logic/hand.ts'), 'x\n')
  const typo = await run("await read('near/作業场/game/logic/hand.ts')")
  assert.equal(typo.ok, false)
  assert.match(typo.output, /^Error: ENOENT[\s\S]*\n\[note: did you mean near\/作業場\/game\/logic\/hand\.ts\?\]$/)
  assert.match((await run("await fsp.readFile('near/作業場/game/hand.ts', 'utf8')")).output, /\[note: did you mean near\/作業場\/game\/logic\/hand\.ts\?\]$/)
  // A search goes on past a place that is not there: the rest of the call still runs.
  const search = await run("console.log(await grep('x', {path: 'near/作業场'})); console.log((await find('*.ts', ['near/nowhere', 'near'])).join('|')); (await grep('x', {path: ''})).total > 0")
  assert.equal(search.ok, true)
  assert.match(search.output, /^\(0 matches in 0 files\)\nnear\/作業場\/game\/logic\/hand\.ts\ntrue\n\[note: no such file or folder: near\/作業场; did you mean near\/作業場\? \(nothing was searched there; [^\n]*\]\n\[note: no such file or folder: near\/nowhere \(nothing was searched there; /)
  assert.doesNotMatch((await run("await read('near/nothing-like-it.ts')")).output, /did you mean/)
  // Another version is not a typo, and a program that did not start is not a path.
  fs.writeFileSync(path.join(dir, 'near/v1.md'), 'x\n')
  assert.doesNotMatch((await run("await read('near/v2.md')")).output, /did you mean/)
  assert.doesNotMatch((await run("require('child_process').execFileSync('neaar')")).output, /did you mean/)
})
test('triple quotes and a missing data argument get a note on how to pass text', async () => {
  const quotes = await run("const old = '''a\nb'''; old")
  assert.equal(quotes.ok, false)
  assert.match(quotes.output, /^SyntaxError[\s\S]*\[note: JavaScript has no ''' or """ strings: pass multi-line text in the data argument/)
  const none = await run("await write('nodata.txt', data.text)")
  assert.match(none.output, /^TypeError[\s\S]*\[note: this call was sent without a data argument, so data is undefined/)
  // With data, or without either mistake, nothing is added.
  assert.doesNotMatch((await run('data.missing.x', { text: 'a' })).output, /without a data argument/)
  assert.doesNotMatch((await run('const s = "a')).output, /JavaScript has no/)
})
test('a mostly \\n file keeps \\n through write and edit, and a binary write is not in the changes', async () => {
  fs.writeFileSync(path.join(dir, 'mix.ts'), 'line1\nline2\nconst s = "a\r\nb"\nline4\n')
  await run("await write('mix.ts', 'line1\\nline2\\nline3\\n')")
  assert.equal(fs.readFileSync(path.join(dir, 'mix.ts'), 'utf8'), 'line1\nline2\nline3\n')
  fs.writeFileSync(path.join(dir, 'mix2.ts'), 'a\nb\nc = "x\r\ny"\nd\n')
  await run("await edit('mix2.ts', 'b\\n', 'B\\n')")
  assert.equal(fs.readFileSync(path.join(dir, 'mix2.ts'), 'utf8'), 'a\nB\nc = "x\r\ny"\nd\n')
  const bin = await run("fs.writeFileSync('img.png', Buffer.from([137, 80, 0, 1])); 'ok'")
  assert.equal(bin.output, 'ok')
  assert.equal(bin.changes, undefined)
})

test('without recall: true a cell has no recall and the reply carries no unclipped copy', async () => {
  const reply = await run("typeof recall + ' ' + typeof globalThis.recall")
  assert.equal(reply.output, 'undefined undefined')
  assert.equal(reply.fullOutput, undefined)
  assert.equal(reply.fullOutputIncomplete, undefined)
  await run("const recall = 'mine'")
  assert.equal((await run('recall')).output, 'mine')
  assert.equal((await run("delete globalThis.recall; 1")).output, '1')
})
test('recall asks the host with its arguments, resolves to its text, and counts in ops', async () => {
  recallCalls.length = 0
  const reply = await runRecall("const a = await recall.search('foo', 2); const b = await recall.search(); const c = await recall.errors(); const d = await recall.read('abc', 3, 5, 1); const e = await recall.read('abc'); const f = await recall.image('abc'); const g = await recall.image('abc', 2); [typeof a, a, b, c, d, e, f, g].join('|')")
  assert.equal(reply.ok, true)
  assert.equal(reply.output, 'string|recalled search|recalled search|recalled errors|recalled read|recalled read|recalled image|recalled image')
  assert.deepEqual(recallCalls.map(({ call, callId, ...args }) => args), [
    { action: 'search', query: 'foo', offset: 2 },
    { action: 'search', query: '', offset: 0 },
    { action: 'errors', offset: 0 },
    { action: 'read', id: 'abc', from: 3, count: 5, offset: 1 },
    { action: 'read', id: 'abc', from: 1, offset: 0 },
    { action: 'image', id: 'abc', index: 1 },
    { action: 'image', id: 'abc', index: 2 },
  ])
  assert.equal(reply.ops.recall, 7)
  // Not clipped, so the text is whole and nothing more is sent.
  assert.equal(reply.fullOutput, undefined)
  assert.equal(reply.fullOutputIncomplete, undefined)
})
test('a text of the host is an ordinary string, and a failure rejects with its reason', async () => {
  recallReplyTo = (call) => call.action === 'errors' ? { callId: call.callId, ok: false, output: 'no such result' } : { callId: call.callId, ok: true, output: 'line1\nline2' }
  const reply = await runRecall("const t = await recall.read('x'); let m; try { await recall.errors() } catch (e) { m = e.message }; [t.split('\\n').length, m].join('|')")
  assert.equal(reply.output, '2|no such result')
  recallReplyTo = (call) => ({ callId: call.callId, ok: true, output: 'recalled ' + call.action })
})
test('recall arguments are checked before the host is asked, and the attempt still counts', async () => {
  recallCalls.length = 0
  const reply = await runRecall("const out = []; for (const f of [() => recall.read(5), () => recall.read('a', 0), () => recall.read('a', 1, 0), () => recall.search(7), () => recall.errors(-1), () => recall.image('a', 1.5), () => recall.read()]) { try { await f(); out.push('ok') } catch (e) { out.push(e.name) } } out.join()")
  assert.equal(reply.output, 'TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError')
  assert.equal(recallCalls.length, 0)
  assert.equal(reply.ops.recall, 7)
})
test('recall is refused in a call without recall: true, even though the name stays', async () => {
  const reply = await run("let m; try { await recall.search('x') } catch (e) { m = e.message }; m")
  assert.equal(reply.output, 'recall is not available in this call')
  assert.equal(reply.ops.recall, 1)
})
test('a clipped output comes whole beside the clipped one, up to a megabyte, and a short one is not sent twice', async () => {
  const big = await runRecall("console.log('x'.repeat(40000)); 'tail'")
  assert.match(big.output, /characters cut/)
  assert.equal(big.fullOutput, 'x'.repeat(40000) + '\ntail')
  assert.equal(big.fullOutputIncomplete, undefined)
  // 400,000 characters of 3 bytes each are over the limit in bytes, not in characters.
  const wide = await runRecall("'あ'.repeat(400000)")
  assert.equal(wide.fullOutput, undefined)
  assert.equal(wide.fullOutputIncomplete, true)
  assert.match(wide.output, /characters cut/)
  const huge = await runRecall("'y'.repeat(2000000)")
  assert.equal(huge.fullOutputIncomplete, true)
  assert.equal(huge.fullOutput, undefined)
  const thrown = await runRecall("console.log('w'.repeat(35000)); throw new Error('boom')")
  assert.equal(thrown.ok, false)
  assert.match(thrown.fullOutput, /^w+\nError: boom/)
  // Short: whole already.
  const short = await runRecall("'ok'")
  assert.equal(short.fullOutput, undefined)
  assert.equal(short.fullOutputIncomplete, undefined)
})

test('only recall cells trace indirect read/view inputs and their actual source lines', async () => {
  fs.writeFileSync(path.join(dir, 'resolved.txt'), 'one\r\ntwo\nthree\n')
  await run("const inputsForTrace = ['resolved.txt']")
  const code = 'await read(inputsForTrace[0], 2, 20)'
  assert.equal((await run(code)).sources, undefined)
  assert.equal((await runRecall("await read('resolved.txt', 2, 20)")).sources, undefined)
  const read = await runRecall(code)
  assert.deepEqual(read.sources, [{ op: 'read', path: 'resolved.txt', from: 2, to: 3 }])
  assert.equal(read.output, 'two\nthree\n')
  assert.deepEqual(read.ops, { read: 1 })
  fs.writeFileSync(path.join(dir, 'other.txt'), 'another file')
  const mixed = await runRecall("await view(inputsForTrace[0], 2, 1); await read('other.txt'); await read(inputsForTrace[0], 3)")
  assert.deepEqual(mixed.sources, [
    { op: 'view', path: 'resolved.txt', from: 2, to: 2 },
    { op: 'read', path: 'resolved.txt', from: 3, to: 3 },
  ])
  const many = await runRecall('await Promise.all(Array(12).fill(inputsForTrace[0]).map(read))')
  assert.equal(many.sources.length, 4)
  assert.ok(many.sources.every(s => s.from === 1 && s.to === 3))
  assert.equal((await runRecall('42')).sources, undefined)
})

test('an indirect script can identify its printed target but never forwards a command line', async () => {
  const previous = replyTo
  replyTo = call => ({ callId: call.callId, exitCode: 2, output: 'pipeline oak\n[exit 2]' })
  try {
    await run("const scriptTrace = ['node check.mjs oak', 'node check.mjs hidden', 'node check.mjs --key hidden', 'node ../outside.js', 'node check.mjs; echo hidden']")
    const checked = await runRecall('await sh(scriptTrace[0])')
    assert.equal(checked.output, 'pipeline oak\n[exit 2]')
    assert.deepEqual(checked.sources, [{ op: 'node', path: 'check.mjs', exit: 2, target: 'oak' }])
    assert.deepEqual((await runRecall('await sh(scriptTrace[1])')).sources, [{ op: 'node', path: 'check.mjs', exit: 2 }])
    for (const i of [2, 3, 4]) assert.equal((await runRecall(`await sh(scriptTrace[${i}])`)).sources, undefined)
    assert.equal((await runRecall("await sh('node check.mjs oak')")).sources, undefined)
  } finally { replyTo = previous }
})
