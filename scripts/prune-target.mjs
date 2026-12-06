// Keeps target/ from filling the drive. Cargo never removes old build outputs, and every
// agent builds into a target folder of its own (AGENTS.md), so it once reached 127 GB.
//
//   - A target folder under target/ that no build has written to for IDLE_DAYS is removed,
//     and so is target/debug. target/release is never touched: the shortcut starts the app
//     from there.
//   - The folder this build uses (CARGO_TARGET_DIR, else target/) is emptied when its debug
//     part is past CAP_GB. Cargo rebuilds it from scratch (a few minutes); picking out which
//     old outputs are still needed is not worth guessing at.
//
// `npm run check` runs this first; `npm run prune` runs it alone.
import fs from 'node:fs'
import path from 'node:path'

const IDLE_DAYS = 5
const CAP_GB = 20
const DAY = 24 * 60 * 60 * 1000

/** Each line says what was removed; nothing when there was nothing to do. */
export function pruneTarget(root, targetDir = process.env.CARGO_TARGET_DIR || 'target') {
  const target = path.join(root, 'target')
  const current = path.resolve(root, targetDir)
  const done = []
  if (!fs.existsSync(target)) return done

  // Named folders are the ones cargo made: they hold its CACHEDIR.TAG.
  const folders = fs
    .readdirSync(target, { withFileTypes: true })
    .filter((entry) => entry.isDirectory() && entry.name !== 'release')
    .map((entry) => path.join(target, entry.name))
    .filter((dir) => path.basename(dir) === 'debug' || fs.existsSync(path.join(dir, 'CACHEDIR.TAG')))
  for (const dir of folders) {
    if (dir === current || dir === path.join(current, 'debug')) continue
    const idle = (Date.now() - lastWrite(dir)) / DAY
    if (idle < IDLE_DAYS) continue
    const size = gigabytes(dir)
    fs.rmSync(dir, { recursive: true, force: true })
    done.push(`removed ${path.relative(root, dir)} (${size} GB, unused for ${Math.floor(idle)} days)`)
  }

  const debug = path.join(current, 'debug')
  if (fs.existsSync(debug)) {
    const size = gigabytes(debug)
    if (size > CAP_GB) {
      fs.rmSync(debug, { recursive: true, force: true })
      done.push(`removed ${path.relative(root, debug)} (${size} GB, over ${CAP_GB} GB): this build starts from scratch`)
    }
  }
  return done
}

// A build that compiles anything adds files to these, which moves their times.
function lastWrite(dir) {
  const places = [dir]
  for (const profile of ['', 'debug', 'release']) {
    for (const part of ['', 'deps', '.fingerprint', 'incremental']) places.push(path.join(dir, profile, part))
  }
  return Math.max(...places.map((place) => fs.statSync(place, { throwIfNoEntry: false })?.mtimeMs ?? 0))
}

function gigabytes(dir) {
  let bytes = 0
  const pending = [dir]
  while (pending.length) {
    const at = pending.pop()
    for (const entry of fs.readdirSync(at, { withFileTypes: true })) {
      const file = path.join(at, entry.name)
      if (entry.isDirectory()) pending.push(file)
      else bytes += fs.statSync(file, { throwIfNoEntry: false })?.size ?? 0
    }
  }
  return Math.round((bytes / 1024 ** 3) * 10) / 10
}

if (import.meta.filename === path.resolve(process.argv[1] ?? '')) {
  const lines = pruneTarget(path.resolve(import.meta.dirname, '..'))
  console.log(lines.length ? lines.join('\n') : 'target/: nothing to remove')
}
