import { useEffect, useState, type ReactNode } from 'react'
import { FolderOpen, Loader2, MoreHorizontal, PanelLeftOpen, Pencil, Square, Trash2 } from 'lucide-react'
import { setState, useStore } from '../store'
import type { TaskPresetSource, TeamSummary } from '../types'
import { workspaceLabel } from '../util'
import { ConfirmDialog } from './Modal'
import { Dropdown, MenuItem } from './Popover'
import { RenameInput } from './RenameInput'
import { OpenInMenu } from './ThreadView'

export type AgentTaskState = 'idle' | 'running' | 'approval' | 'error'
const LABEL: Record<AgentTaskState, string> = { idle: '待機中', running: '作業中', approval: '承認待ち', error: 'エラー' }

/**
 * The header of a task another agent runs (GP, AG), laid out as a CL task's: its mark (TM when it
 * leads a team), the name (double-click to rename), folder and state, then its tools, "開く" and
 * the task's actions. One component, so these views cannot drift apart again.
 */
export function AgentTaskHeader({ mark, markClass = '', title, workspace, state, team, leads, tools, openTask, onRename, onStop, onRemove }: {
  mark: string
  markClass?: string
  title: string
  workspace: string
  state: AgentTaskState
  team?: TeamSummary
  leads: boolean
  tools?: ReactNode
  openTask?: TaskPresetSource
  /** Omitted for team children and legacy workers whose titles cannot be changed here. */
  onRename?: (title: string) => unknown
  /** Present while the task works. */
  onStop?: () => void
  /** Omitted for team children and legacy workers that cannot be removed on their own. */
  onRemove?: () => void
}) {
  const sidebarOpen = useStore((store) => store.sidebarOpen)
  const myPc = useStore((store) => store.server?.app.myPc)
  const names = useStore((store) => store.server?.settings.projectNames)
  const [renaming, setRenaming] = useState(false)
  const [removing, setRemoving] = useState(false)
  const [draft, setDraft] = useState(title)
  // Not while the name is edited: a title the server sends would replace what is being typed.
  useEffect(() => { if (!renaming) setDraft(title) }, [title, renaming])
  const save = async () => {
    setRenaming(false)
    if (onRename && draft.trim() && draft.trim() !== title) await onRename(draft.trim())
  }
  const hasActions = Boolean(onRename || onStop || onRemove)
  return <header className="main-header">
    <div className="header-left">
      {!sidebarOpen && <button type="button" className="icon-button" aria-label="サイドバーを開く" title="サイドバーを開く (Ctrl+B)" onClick={() => setState({ sidebarOpen: true })}><PanelLeftOpen size={16} /></button>}
      {leads ? <span className="cl-mark tm-mark" title="エージェントチームのリーダー">TM</span> : <span className={`cl-mark ${markClass}`} aria-hidden="true">{mark}</span>}
      {renaming && onRename
        ? <RenameInput className="title-input" label="タスク名" value={draft} saved={title} onChange={setDraft} onSave={save} onCancel={() => setRenaming(false)} />
        : <h1 className="thread-heading" onDoubleClick={onRename ? () => setRenaming(true) : undefined} title={title}>{title || '新しいタスク'}</h1>}
      <span className="header-chip" title={workspace}><FolderOpen size={13} />{workspaceLabel(workspace, myPc, names)}</span>
      <span className={`header-chip terminal-status ${state}`}>{state === 'running' && <Loader2 size={12} className="spin" />}{LABEL[state]}</span>
    </div>
    <div className="header-right">
      {tools}
      <OpenInMenu workspace={workspace} task={openTask} session />
      {hasActions && <Dropdown placement="bottom" align="right" width={200} trigger={({ toggle }) => (
        <button type="button" className="icon-button" aria-label="その他の操作" onClick={toggle}><MoreHorizontal size={16} /></button>
      )}>{(close) => <>
        {onRename && <MenuItem icon={<Pencil size={14} />} label="名前を変更" onSelect={() => { close(); setRenaming(true) }} />}
        {onStop && <MenuItem icon={<Square size={14} />} label="停止" onSelect={() => { close(); onStop() }} />}
        {onRemove && <MenuItem icon={<Trash2 size={14} />} label={leads ? 'チームを削除' : '削除'} description={leads ? 'リーダーと子のタスクをすべて削除します' : undefined} danger
          onSelect={() => { close(); if (leads) setRemoving(true); else onRemove() }} />}
      </>}</Dropdown>}
    </div>
    {removing && onRemove && <ConfirmDialog title="チームを削除しますか？"
      body={<p>リーダーと子 {team?.children.length ?? 0} 人のタスクと、報告の記録を削除します。この操作は元に戻せません。実行中の作業は停止します。</p>}
      confirmLabel="チームを削除" danger onClose={() => setRemoving(false)} onConfirm={onRemove} />}
  </header>
}

/** As in a CL task: while the task works and nothing is typed, the send button stops it. */
export function StopButton({ onStop }: { onStop: () => void }) {
  return <button type="button" className="send-button stop" title="停止" aria-label="停止" onPointerDown={(event) => event.preventDefault()} onClick={onStop}><Square size={12} fill="currentColor" /></button>
}
