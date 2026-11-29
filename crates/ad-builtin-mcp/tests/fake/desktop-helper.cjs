// A stand-in for desktop-helper.ps1: the same JSON lines, and no screen.
// node desktop-helper.cjs <log> [silent]
const fs = require('node:fs')
const readline = require('node:readline')

const [log, mode] = process.argv.slice(2)
fs.appendFileSync(log, 'started\n')
if (mode !== 'silent') {
  console.log('Add-Type output that is not a message')
  console.log(JSON.stringify({ ready: true }))
}

const displays = [
  { Index: 0, Name: 'main', Primary: true, X: 0, Y: 0, Width: 2560, Height: 1440 },
  { Index: 1, Name: 'side', Primary: false, X: 2560, Y: 0, Width: 1280, Height: 800 },
]
const windows = [
  {
    Handle: 42,
    Title: 'Calc — 計算',
    Process: 'CalculatorApp',
    Minimized: false,
    Focused: true,
    X: 2600,
    Y: 40,
    Width: 400,
    Height: 600,
  },
]

readline.createInterface({ input: process.stdin }).on('line', (line) => {
  fs.appendFileSync(log, line + '\n')
  const request = JSON.parse(line)
  const send = (reply) => console.log(JSON.stringify({ id: request.id, ...reply }))
  const done = (result) => send({ ok: true, result })
  switch (request.cmd) {
    case 'displays':
      return done({ items: displays })
    case 'windows':
      return done({ items: windows })
    case 'capture': {
      const { x, y, width, height, outWidth, outHeight, cursor } = request
      const seen = `${x},${y} ${width}x${height} -> ${outWidth}x${outHeight} cursor=${cursor}`
      return done({ data: Buffer.from(seen).toString('base64') })
    }
    case 'focus':
      return done({ focused: true })
    case 'keyForChar':
      return done({ vk: 187, shift: true })
    case 'type':
      if (request.text === 'crash') process.exit(3)
      if (request.text === 'hang') return
      if (request.text === 'refuse') return send({ ok: false, error: '入力できません' })
      return done(null)
    case 'move':
    case 'click':
    case 'drag':
    case 'scroll':
    case 'keys':
      return done(null)
    default:
      return send({ ok: false, error: `Unknown command: ${request.cmd}` })
  }
})
