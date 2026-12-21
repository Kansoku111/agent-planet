// Which team, and which side chat, an opened task belongs to. Kept free of React and browser
// globals so the Node tests can load it.
import type { TeamSummary, ThreadSummary } from './types'

/** The team that leads or has as a child the task. */
export function teamForTask(teams: TeamSummary[] | undefined, taskId: string): TeamSummary | undefined {
  return teams?.find((team) => team.leaderId === taskId || team.children.some((child) => child.taskId === taskId))
}

type ThreadSideChatSource = Pick<ThreadSummary, 'id' | 'workspace' | 'team' | 'ab' | 'preset'>

/**
 * A team's side chat covers the whole team from its leader or any child; an ordinary task keeps
 * its own; delegated work (a team's or a preset's) has none.
 */
export function sideChatForThread(
  thread: ThreadSideChatSource,
  team: TeamSummary | undefined,
): { kind: 'team'; id: string; workspace: string } | { kind: 'thread'; id: string; workspace: string } | null {
  if (team) return { kind: 'team', id: team.id, workspace: team.workspace }
  if (!thread.team && !thread.ab && !thread.preset) return { kind: 'thread', id: thread.id, workspace: thread.workspace }
  return null
}
