import type { AgyTaskSummary, CodexTaskSummary, TerminalSummary, ThreadSummary } from './types'

export const VISIBLE_ROWS = 3
export const MAX_ROWS = 10

/** Mixed tasks in one project: pinned first, then most recently used. */
export function groupRows(group: { threads: ThreadSummary[]; terminals: TerminalSummary[]; codex?: CodexTaskSummary[]; agy?: AgyTaskSummary[] }) {
  return [
    ...group.threads.map((thread) => ({ id: thread.id, updatedAt: thread.updatedAt, pinned: Boolean(thread.pinned), thread, terminal: null, codex: null, agy: null })),
    ...group.terminals.map((terminal) => ({ id: terminal.id, updatedAt: terminal.updatedAt, pinned: Boolean(terminal.pinned), thread: null, terminal, codex: null, agy: null })),
    ...(group.codex ?? []).map((codex) => ({ id: codex.id, updatedAt: codex.updatedAt, pinned: Boolean(codex.pinned), thread: null, terminal: null, codex, agy: null })),
    ...(group.agy ?? []).map((agy) => ({ id: agy.id, updatedAt: agy.updatedAt, pinned: Boolean(agy.pinned), thread: null, terminal: null, codex: null, agy })),
  ].sort((a, b) => Number(b.pinned) - Number(a.pinned) || b.updatedAt - a.updatedAt)
}

/** Pins never use up the recent-task quota or disappear behind the row cap. */
export function visibleRows(rows: ReturnType<typeof groupRows>, expanded: boolean, searching: boolean, activeId: string | null) {
  if (searching) return rows
  const limit = expanded ? MAX_ROWS : VISIBLE_ROWS
  let recent = 0
  return rows.filter((row) => row.pinned || ++recent <= limit || row.id === activeId)
}
