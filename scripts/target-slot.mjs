// Picks the shared cargo target slot for an agent's name: one of target/w1 .. target/w4.
// Agents used to build into a folder named after themselves (target/<name>, 8-17 GB each), and
// the names alone filled the drive. A few fixed slots bound that: two agents given the same slot
// only wait for each other on cargo's build lock, and prune-target.mjs caps their total size.
//
//   CARGO_TARGET_DIR=$(node scripts/target-slot.mjs <name>) cargo test -p ad-config -j 4
//
// The same name always gets the same slot. The hash is written out here (FNV-1a 32-bit over the
// name's UTF-8, then a final scramble like murmur3's) so that a Node or platform update cannot
// move everyone to another slot, and names that differ in one character do not land side by side.
import path from 'node:path'

export const SLOTS = ['w1', 'w2', 'w3', 'w4']

/** `target/w1` .. `target/w4`: always the same slot for the same name. */
export function targetSlot(name) {
  let hash = 0x811c9dc5
  for (const byte of Buffer.from(name.trim(), 'utf8')) {
    hash = Math.imul(hash ^ byte, 0x01000193) >>> 0
  }
  hash ^= hash >>> 16
  hash = Math.imul(hash, 0x85ebca6b) >>> 0
  hash ^= hash >>> 13
  hash = Math.imul(hash, 0xc2b2ae35) >>> 0
  hash ^= hash >>> 16
  return path.posix.join('target', SLOTS[(hash >>> 0) % SLOTS.length])
}

if (import.meta.filename === path.resolve(process.argv[1] ?? '')) {
  const name = process.argv[2]?.trim()
  if (!name) {
    console.error('usage: node scripts/target-slot.mjs <name>')
    process.exit(1)
  }
  console.log(targetSlot(name))
}
