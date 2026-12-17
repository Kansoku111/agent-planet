// Keeps target/ from filling the drive. Cargo never removes old build outputs, and agents build
// into a few shared slots under target/ (target/w1..w4, scripts/target-slot.mjs; AGENTS.md), so
// target/ once reached 127 GB.
//
//   - A target folder directly under this checkout's target/ that no build has written to for
//     IDLE_DAYS is removed, and so is target/debug. target/release (the shortcut starts the app
//     from there) and the folder this build uses are never removed, nor anything a link leads to.
//   - When the folders directly under target/ (target/release, target/tmp and links aside) add up
//     to more than TOTAL_CAP_GB, the least recently written are removed first until the rest
//     fits. The folder this build uses is counted too but never removed, and so is a folder
//     written in the last ACTIVE_HOURS: another agent is likely building in it right now.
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
const TOTAL_CAP_GB = 40
const ACTIVE_HOURS = 2
const DAY = 24 * 60 * 60 * 1000
const REMOVING = '.removing'

/**
 * Each line says what was removed or needs a look; nothing when there was nothing to do.
 * `totalCapGb` is a parameter so a test can try the total cap with small folders.
 */
export function pruneTarget(root, targetDir = process.env.CARGO_TARGET_DIR || 'target', { totalCapGb = TOTAL_CAP_GB } = {}) {
  const done = []
  try {
    const target = real(path.join(root, 'target'))
    if (!target) return done
    const current = real(path.resolve(root, targetDir)) ?? path.resolve(root, targetDir)
    // Not build slots: never removed and not counted toward the total.
    const ignored = new Set(['release', 'tmp'].map((name) => same(path.join(target, name))))
    // The folder this build uses stays even before cargo has written CACHEDIR.TAG into it.
    const kept = new Set([...ignored, same(current), same(path.join(current, 'debug'))])
    // Folders directly under target/ that are build slots and survived the idle rule.
    const places = []

    for (const entry of fs.readdirSync(target, { withFileTypes: true })) {
      // A junction or link is not followed: what it leads to may be outside target/.
      if (!entry.isDirectory() || entry.isSymbolicLink()) continue
      const dir = path.join(target, entry.name)
      if (entry.name.endsWith(REMOVING)) {
        remove(dir, entry.name, done)
        continue
      }
      if (!kept.has(same(dir)) && entry.name !== 'debug' && !fs.existsSync(path.join(dir, 'CACHEDIR.TAG'))) continue
      const wrote = lastWrite(dir)
      const bytes = bytesIn(dir)
      const idle = (Date.now() - wrote) / DAY
      if (kept.has(same(dir)) || idle < IDLE_DAYS) {
        const removable = !kept.has(same(dir))
        if (!ignored.has(same(dir))) places.push({ name: entry.name, dir, wrote, bytes, removable })
        continue
      }
      const moved = `${dir}.${Date.now()}${REMOVING}`
      try {
        fs.renameSync(dir, moved)
      } catch (error) {
        done.push(`kept target/${entry.name}: ${error.message}`)
        places.push({ name: entry.name, dir, wrote, bytes, removable: true })
        continue
      }
      if (remove(moved, entry.name, done)) {
        done.push(`removed target/${entry.name} (${toGb(bytes)} GB, unused for ${Math.floor(idle)} days)`)
      }
    }

    const cap = totalCapGb * 1024 ** 3
    let total = places.reduce((sum, place) => sum + place.bytes, 0)
    places.sort((a, b) => a.wrote - b.wrote || a.name.localeCompare(b.name))
    for (const place of places) {
      if (total <= cap) break
      if (!place.removable || Date.now() - place.wrote < ACTIVE_HOURS * 60 * 60 * 1000) continue
      const moved = `${place.dir}.${Date.now()}${REMOVING}`
      try {
        fs.renameSync(place.dir, moved)
      } catch (error) {
        done.push(`kept target/${place.name}: ${error.message}`)
        continue
      }
      if (!remove(moved, place.name, done)) continue
      done.push(`removed target/${place.name} (${toGb(place.bytes)} GB, target/ over ${totalCapGb} GB)`)
      total -= place.bytes
    }
    if (total > cap) done.push(`target/ keeps ${toGb(total)} GB: over the ${totalCapGb} GB total with nothing more to remove`)

    const debug = path.join(current, 'debug')
    if (fs.existsSync(debug)) {
      const size = toGb(bytesIn(debug))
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

function bytesIn(dir) {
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
  return bytes
}

const toGb = (bytes) => Math.round((bytes / 1024 ** 3) * 10) / 10

if (import.meta.filename === path.resolve(process.argv[1] ?? '')) {
  const lines = pruneTarget(path.resolve(import.meta.dirname, '..'))
  console.log(lines.length ? lines.join('\n') : 'target/: nothing to remove')
}
