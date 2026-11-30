// Process trees on Windows without trusting ParentProcessId alone. Windows reuses process ids, and a
// process keeps the id of a parent that has exited, so a plain walk (taskkill /T, or the lab's first
// tracker) adopts processes of whoever got a reused id. In series s2 that ended a dsh run running
// beside this harness twice. A process counts as a child only if its parent, with the same creation
// time, was alive when the child was created.
import { execFile } from 'node:child_process'

export function snapshot() {
  return new Promise((resolve) => {
    execFile('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', "(Get-Date).Ticks; Get-CimInstance Win32_Process | ForEach-Object { '{0} {1} {2}' -f $_.ProcessId, $_.ParentProcessId, $_.CreationDate.Ticks }"], { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024, windowsHide: true }, (error, stdout) => {
      const processes = new Map()
      const lines = error ? [] : stdout.split(/\r?\n/)
      const now = Number(lines.shift())
      for (const line of lines) {
        const [pid, parent, created] = line.trim().split(' ').map(Number)
        if (pid) processes.set(pid, { parent, created })
      }
      resolve({ now, processes })
    })
  })
}

/** Follows the tree under rootPid; finish() ends its surviving descendants (not the root). */
export function trackDescendants(rootPid, everyMs = 10_000) {
  const seen = new Map() // pid -> creation ticks
  const aliveAt = new Map() // pid -> last snapshot time it was alive with that creation time
  let scanning = Promise.resolve()
  const scan = async () => {
    const { now, processes } = await snapshot()
    if (!seen.has(rootPid) && processes.has(rootPid)) seen.set(rootPid, processes.get(rootPid).created)
    for (const [pid, created] of seen) if (processes.get(pid)?.created === created) aliveAt.set(pid, now)
    for (let grew = true; grew;) {
      grew = false
      for (const [pid, { parent, created }] of processes) {
        if (seen.has(pid) || !seen.has(parent)) continue
        if (created < seen.get(parent) || !(created <= (aliveAt.get(parent) ?? -1))) continue
        seen.set(pid, created); aliveAt.set(pid, now)
        grew = true
      }
    }
    return processes
  }
  const timer = setInterval(() => { scanning = scanning.then(scan).catch(() => {}) }, everyMs)
  timer.unref()
  scanning = scan().catch(() => {})
  return {
    async finish() {
      clearInterval(timer)
      await scanning
      const processes = await scan().catch(() => new Map())
      let ended = 0
      for (const [pid, created] of seen) {
        if (pid === rootPid || processes.get(pid)?.created !== created) continue
        try { process.kill(pid); ended++ } catch {}
      }
      return ended
    },
  }
}

/** Ends a live process and its descendants, checked the same way. */
export async function killTree(rootPid) {
  const { processes } = await snapshot()
  const root = processes.get(rootPid)
  if (!root) return 0
  const tree = new Map([[rootPid, root.created]])
  for (let grew = true; grew;) {
    grew = false
    for (const [pid, { parent, created }] of processes) {
      if (tree.has(pid) || !tree.has(parent) || created < tree.get(parent)) continue
      tree.set(pid, created); grew = true
    }
  }
  let ended = 0
  for (const pid of [...tree.keys()].reverse()) { try { process.kill(pid); ended++ } catch {} }
  return ended
}
