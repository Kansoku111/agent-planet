// Improving a skill or a project's AGENTS.md (docs/spec/features.md 2.4): the server writes
// the material and answers the request text; this opens a new task of the kind the user
// picked with the text in its message field. Nothing is sent until the user sends it.
import { composerDraftKey, getDraft, newComposerInUse, setDraft } from './drafts'
import { unsentFate, type UnsentKind } from './improve-unsent'
import { getState, navigate, request, setState, startAgyTask, startCodexTask, startTerminal, subscribe, toast } from './store'

export type Audit = 'skills.audit' | 'agentsMd.audit'
export type ImproveKind = 'rpi' | 'cl' | 'gp' | 'ag'

export const IMPROVE_KINDS: { id: ImproveKind; label: string }[] = [
  { id: 'rpi', label: '通常' },
  { id: 'cl', label: 'CL' },
  { id: 'gp', label: 'GP' },
  { id: 'ag', label: 'AG' },
]

/**
 * CL, GP and AG tasks exist once opened. One opened here and left with its request unsent
 * and untouched is removed, so that it does not stay in the list.
 */
const unsent = new Map<string, { kind: UnsentKind; prompt: string }>()
/** Tasks of `unsent` the user began to send from (a CL task takes it only once Claude Code is up). */
const sending = new Set<string>()
let watching = false

/** A send from the task's field began; called by the task views. */
export function noteImproveSend(id: string) {
  if (unsent.has(id)) sending.add(id)
}

const draftKey = (kind: UnsentKind, id: string) =>
  `${kind === 'cl' ? 'terminal' : kind === 'gp' ? 'codex' : 'agy'}:${id}`

function watch() {
  if (watching) return
  watching = true
  subscribe(() => {
    if (!unsent.size) return
    const state = getState()
    const route = state.route
    for (const [id, { kind, prompt }] of [...unsent]) {
      const task = kind === 'cl'
        ? state.server?.terminals.find((entry) => entry.id === id)
        : kind === 'gp'
          ? state.server?.codexTasks?.find((entry) => entry.id === id)
          : state.server?.agyTasks?.find((entry) => entry.id === id)
      const turns = kind === 'gp' ? state.codexTurns[id]?.length : kind === 'ag' ? state.agyTurns[id]?.length : 0
      const fate = unsentFate({
        kind, task, turns: turns ?? 0, draft: getDraft(draftKey(kind, id)), prompt,
        shown: 'id' in route && route.id === id, sending: sending.has(id),
      })
      if (fate === 'wait') continue
      unsent.delete(id)
      sending.delete(id)
      if (fate === 'forget') continue
      setDraft(draftKey(kind, id), '')
      const method = kind === 'cl' ? 'terminal.remove' : kind === 'gp' ? 'codex.task.remove' : 'agy.task.remove'
      void request(method, kind === 'cl' ? { terminalId: id } : { taskId: id }).catch(() => {})
    }
  })
}

/** The model an ordinary task used last: the latest of the user's own tasks. */
function lastRpiChoice() {
  const threads = getState().server?.threads ?? []
  const own = threads.filter((thread) => !thread.team && !thread.preset && !thread.ab && thread.model)
  return own.reduce<(typeof own)[number] | undefined>((latest, thread) => (!latest || thread.updatedAt > latest.updatedAt ? thread : latest), undefined)
}

function canOpenImproveTask(kind: ImproveKind) {
  if (kind !== 'rpi' || !newComposerInUse()) return true
  toast('新規タスクの入力欄が使用中のため、依頼を開けません')
  return false
}

/** With no target, improve this project's AGENTS.md. Audits use the workspace only to start the task. */
export async function openImproveTask(kind: ImproveKind, workspace: string, target?: { file: string; target: string } | Audit) {
  // Preparing the request writes material on the server. Avoid it for an occupied
  // field, and check again in case the user started a draft while we waited.
  if (!canOpenImproveTask(kind)) return
  const { prompt } = typeof target === 'string'
    ? await request<{ prompt: string }>(target, {})
    : target
      ? await request<{ prompt: string }>('skills.improve', { workspace, file: target.file, target: target.target })
      : await request<{ prompt: string }>('agentsMd.improve', { workspace })
  if (!canOpenImproveTask(kind)) return
  setState({ settingsOpen: null })
  if (kind === 'rpi') {
    const last = lastRpiChoice()
    setState((state) => ({
      draft: { ...state.draft, workspace, ...(last ? { model: last.model, effort: last.effort } : {}) },
    }))
    setDraft(composerDraftKey(), prompt)
    navigate({ view: 'home' })
    return
  }
  const id = kind === 'cl'
    ? await startTerminal(workspace, undefined, prompt)
    : kind === 'gp'
      ? await startCodexTask(workspace, undefined, prompt)
      : await startAgyTask(workspace, undefined, prompt)
  if (!id) return
  unsent.set(id, { kind, prompt })
  watch()
}
