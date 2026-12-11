import type { AgyTaskSummary, CodexTaskSummary, TerminalSummary, ThreadSummary } from './types'

export const VISIBLE_ROWS = 3
export const MAX_ROWS = 10
export const RECENT_ROWS = 3

/** Mixed tasks in one project: pinned first, then most recently used. */
export function groupRows(group: { threads: ThreadSummary[]; terminals: TerminalSummary[]; codex?: CodexTaskSummary[]; agy?: AgyTaskSummary[] }) {
  return [
    ...group.threads.map((thread) => ({ id: thread.id, workspace: thread.workspace, updatedAt: thread.updatedAt, pinned: Boolean(thread.pinned), thread, terminal: null, codex: null, agy: null })),
    ...group.terminals.map((terminal) => ({ id: terminal.id, workspace: terminal.workspace, updatedAt: terminal.updatedAt, pinned: Boolean(terminal.pinned), thread: null, terminal, codex: null, agy: null })),
    ...(group.codex ?? []).map((codex) => ({ id: codex.id, workspace: codex.workspace, updatedAt: codex.updatedAt, pinned: Boolean(codex.pinned), thread: null, terminal: null, codex, agy: null })),
    ...(group.agy ?? []).map((agy) => ({ id: agy.id, workspace: agy.workspace, updatedAt: agy.updatedAt, pinned: Boolean(agy.pinned), thread: null, terminal: null, codex: null, agy })),
  ].sort((a, b) => Number(b.pinned) - Number(a.pinned) || b.updatedAt - a.updatedAt)
}

/** Pins never use up the recent-task quota or disappear behind the row cap. */
export function visibleRows(rows: ReturnType<typeof groupRows>, expanded: boolean, searching: boolean, activeId: string | null) {
  if (searching) return rows
  const limit = expanded ? MAX_ROWS : VISIBLE_ROWS
  let recent = 0
  return rows.filter((row) => row.pinned || ++recent <= limit || row.id === activeId)
}

/** The newest tasks across projects: working ones first, then the rest, each newest first. Pins don't count here. */
export function recentRows<T extends { updatedAt: number }>(rows: T[], working: (row: T) => boolean, count = RECENT_ROWS): T[] {
  return rows
    .map((row) => ({ row, working: working(row) }))
    .sort((a, b) => Number(b.working) - Number(a.working) || b.row.updatedAt - a.row.updatedAt)
    .slice(0, count)
    .map(({ row }) => row)
}
