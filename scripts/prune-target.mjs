// Keeps target/ from filling the drive. Cargo never removes old build outputs, and every
// agent builds into a target folder of its own (AGENTS.md), so it once reached 127 GB.
//
//   - A target folder directly under this checkout's target/ that no build has written to for
//     IDLE_DAYS is removed, and so is target/debug. target/release (the shortcut starts the app
//     from there) and the folder this build uses are never removed, nor anything a link leads to.
//   - A folder is renamed before it is deleted, so cargo never finds one half deleted. Windows
//     allows that rename even while a program in the folder runs; the files it holds stay behind
//     under the new name and go on a later run. A build that starts in a folder idle that long in
//     the same moment can fail once; it builds again the next time.
//   - The folder this build uses is only reported when its debug part is past CAP_GB.
//
// Nothing here fails the caller: what cannot be removed is reported and tried again next time.
// `npm run check` runs this first; `npm run prune` runs it alone.
import fs from 'node:fs'
import path from 'node:path'

const IDLE_DAYS = 5
const CAP_GB = 20
const DAY = 24 * 60 * 60 * 1000
const REMOVING = '.removing'

/** Each line says what was removed or needs a look; nothing when there was nothing to do. */
export function pruneTarget(root, targetDir = process.env.CARGO_TARGET_DIR || 'target') {
  const done = []
  try {
    const target = real(path.join(root, 'target'))
    if (!target) return done
    const current = real(path.resolve(root, targetDir)) ?? path.resolve(root, targetDir)
    const kept = new Set(['release', 'tmp'].map((name) => same(path.join(target, name))))
    kept.add(same(current))
    kept.add(same(path.join(current, 'debug')))

    for (const entry of fs.readdirSync(target, { withFileTypes: true })) {
      // A junction or link is not followed: what it leads to may be outside target/.
      if (!entry.isDirectory() || entry.isSymbolicLink()) continue
      const dir = path.join(target, entry.name)
      if (kept.has(same(dir))) continue
      if (entry.name.endsWith(REMOVING)) {
        remove(dir, entry.name, done)
        continue
      }
      if (entry.name !== 'debug' && !fs.existsSync(path.join(dir, 'CACHEDIR.TAG'))) continue
      const idle = (Date.now() - lastWrite(dir)) / DAY
      if (idle < IDLE_DAYS) continue
      const size = gigabytes(dir)
      const moved = `${dir}.${Date.now()}${REMOVING}`
      try {
        fs.renameSync(dir, moved)
      } catch (error) {
        done.push(`kept target/${entry.name}: ${error.message}`)
        continue
      }
      if (remove(moved, entry.name, done)) {
        done.push(`removed target/${entry.name} (${size} GB, unused for ${Math.floor(idle)} days)`)
      }
    }

    const debug = path.join(current, 'debug')
    if (fs.existsSync(debug)) {
      const size = gigabytes(debug)
      if (size > CAP_GB) done.push(`${debug} is ${size} GB: cargo clean empties it`)
    }
  } catch (error) {
    done.push(`could not tidy target/: ${error.message}`)
  }
  return done
}

function remove(dir, name, done) {
  try {
    fs.rmSync(dir, { recursive: true, force: true })
    return true
  } catch (error) {
    done.push(`could not finish removing target/${name}: ${error.message}`)
    return false
  }
}

function real(dir) {
  try {
    return fs.realpathSync.native(dir)
  } catch {
    return undefined
  }
}

// Windows names files without regard to case.
function same(dir) {
  const full = path.resolve(dir)
  return process.platform === 'win32' ? full.toLowerCase() : full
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
      if (entry.isDirectory() && !entry.isSymbolicLink()) pending.push(file)
      else if (entry.isFile()) bytes += fs.statSync(file, { throwIfNoEntry: false })?.size ?? 0
    }
  }
  return Math.round((bytes / 1024 ** 3) * 10) / 10
}

if (import.meta.filename === path.resolve(process.argv[1] ?? '')) {
  const lines = pruneTarget(path.resolve(import.meta.dirname, '..'))
  console.log(lines.length ? lines.join('\n') : 'target/: nothing to remove')
}
