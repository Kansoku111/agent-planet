import { useEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { ArrowUpRight, ChevronRight, Loader2 } from 'lucide-react'
import { act, navigate, openCreatedTask, toast, useStore, type CreatedTask } from '../store'
import type { AppState, TaskPresetSource } from '../types'
import { codexTaskModels, effortModel, harnessCustoms } from '../model-selection'
import { nearestEffort, pickableEfforts } from '../util'
import { Modal } from './Modal'
import { ModelPicker, EffortPicker } from './Pickers'
import { ClaudeModelPicker } from './TerminalPickers'
import { AgyModelPicker } from './AgyModelPicker'
import { CodexModelPicker } from './CodexModelPicker'
import { Markdown } from './Markdown'
import './Handoff.css'

type Kind = TaskPresetSource['kind']
type Choice = { model: string | null; effort: string | null }

function tasks(server: AppState, kind: Kind) {
  switch (kind) {
    case 'thread': return server.threads
    case 'terminal': return server.terminals
    case 'agy': return server.agyTasks ?? []
    case 'codex': return server.codexTasks ?? []
  }
}

function current(server: AppState, source: TaskPresetSource): Choice {
  const task = tasks(server, source.kind).find((t) => t.id === source.id)!
  if ('modelInUse' in task) return { model: task.custom ?? task.modelInUse ?? task.model, effort: task.effortInUse ?? task.effort }
  return { model: ('custom' in task && task.custom) || task.model, effort: 'effort' in task ? task.effort : null }
}

function Picker({ kind, server, choice, change }: { kind: Kind; server: AppState; choice: Choice; change: (next: Choice) => void }) {
  const { model, effort } = choice
  switch (kind) {
    case 'thread': return <>
      <ModelPicker custom portal value={model} onChange={(model) => {
        const key = effortModel(server.settings, model) ?? model
        const levels = pickableEfforts(server.catalog.effortsByModel[key] ?? []).map((e) => e.value)
        change({ model, effort: levels.length ? nearestEffort(effort || 'medium', levels) : '' })
      }} />
      <EffortPicker portal model={model} value={effort ?? ''} onChange={(effort) => change({ model, effort })} />
    </>
    case 'terminal': return <ClaudeModelPicker portal model={model} effort={effort} customs={harnessCustoms(server, 'claude').filter((entry) => entry.ready)}
      note="両方を選ぶか、外側を押すと反映します。" onChange={(patch) => change({ ...choice, ...patch })} />
    case 'codex': return <CodexModelPicker task={choice} models={codexTaskModels(server, model)} disabled={false}
      onChange={async (next) => { change(next); return true }} />
    case 'agy': {
      const custom = model?.startsWith('custom:') ? model : null
      return <AgyModelPicker custom={custom} value={custom ? null : model} disabled={false}
        onChange={(model) => change({ model, effort: null })} onCustom={(model) => change({ model, effort: null })} />
    }
  }
}

export function HandoffDialog({ source, onClose }: { source: TaskPresetSource; onClose: () => void }) {
  const server = useStore((state) => state.server)!
  const [choice, change] = useState(() => current(server, source))
  const [busy, setBusy] = useState(false)
  const mounted = useRef(true)
  useEffect(() => { mounted.current = true; return () => { mounted.current = false } }, [])
  const start = async () => {
    if (busy) return
    setBusy(true)
    const result = await act<CreatedTask>('handoff.create', { source, choice })
    if (!mounted.current) {
      if (result) toast('新しいセッションに引き継ぎました', 'success')
      return
    }
    setBusy(false)
    if (result) { onClose(); openCreatedTask(result) }
  }
  return createPortal(<Modal title="新しいセッションに引き継ぐ" width={420} onClose={onClose}>
    <div className="modal-body handoff-model">
      {busy ? <span role="status"><Loader2 size={15} className="spin" /> 引き継ぎ文を作成中…</span>
        : <Picker kind={source.kind} server={server} choice={choice} change={change} />}
    </div>
    <div className="modal-actions">
      <button type="button" className="button" onClick={onClose}>{busy ? '閉じる' : 'キャンセル'}</button>
      {!busy && <button type="button" className="button primary" onClick={() => void start()}>引き継ぐ</button>}
    </div>
  </Modal>, document.body)
}

type Props = { kind: Kind; task: { id: string; handoffFrom?: string } }

export function PreviousSession({ kind, task }: Props) {
  const exists = useStore((state) => task.handoffFrom && state.server && tasks(state.server, kind).some((t) => t.id === task.handoffFrom))
  const [open, setOpen] = useState(false)
  const [text, setText] = useState<string>()
  const from = task.handoffFrom
  if (!from) return null
  const toggle = async () => {
    setOpen(!open)
    if (!open && !text) {
      const note = await act<{ text: string }>('handoff.get', { source: { kind, id: task.id } })
      if (note) setText(note.text)
      else setOpen(false)
    }
  }
  return <div className="handoff-note">
    <div className="handoff-row">
      <button type="button" className="button ghost" aria-expanded={open} onClick={() => void toggle()}>
        <ChevronRight size={14} className={open ? 'chev open' : 'chev'} />引き継ぎ内容
      </button>
      {exists && <button type="button" className="link-button" onClick={() => navigate({ view: kind, id: from })}>前のセッション <ArrowUpRight size={13} /></button>}
    </div>
    {open && <div className="handoff-text">{text ? <Markdown text={text} /> : '読み込み中…'}</div>}
  </div>
}

export function NextSessions({ kind, task }: Props) {
  const server = useStore((state) => state.server)
  const following = server && tasks(server, kind).filter((t) => t.handoffFrom === task.id)
  if (!following?.length) return null
  return <div className="handoff-next">{following.map((next) => <button key={next.id} type="button" className="link-button" title={next.title}
    onClick={() => navigate({ view: kind, id: next.id })}>引き継ぎ先を開く{following.length > 1 && `：${next.title}`} <ArrowUpRight size={13} /></button>)}</div>
}
