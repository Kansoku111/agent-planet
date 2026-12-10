// When a CL, GP or AG task opened for an improvement is removed again (improve.ts): only
// when it never ran and its request still sits untouched in its field. Kept free of the
// store so that Node can test it.

export type UnsentKind = 'cl' | 'gp' | 'ag'

export interface UnsentView {
  kind: UnsentKind
  /** The task's summary; undefined once it is gone. */
  task: { status?: string; state?: string; activity?: string } | undefined
  /** Turns the window holds for it. */
  turns: number
  /** What its message field holds now, and the request put there. */
  draft: string
  prompt: string
  /** Whether it is the task on screen. */
  shown: boolean
  /** Whether a send from its field began: the field keeps the request until the task takes it. */
  sending: boolean
}

/** `forget`: it ran, was edited or is gone, so it stays; `wait`: still on screen; `remove`: left as opened. */
export function unsentFate({ kind, task, turns, draft, prompt, shown, sending }: UnsentView): 'forget' | 'wait' | 'remove' {
  if (!task || sending || turns > 0 || draft !== prompt) return 'forget'
  const ran = kind === 'cl'
    ? task.activity !== 'idle'
    : kind === 'gp'
      ? task.status !== 'idle'
      : task.state === 'running' || !['', 'idle'].includes(task.status ?? '')
  if (ran) return 'forget'
  return shown ? 'wait' : 'remove'
}
