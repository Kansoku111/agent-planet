import { createPortal } from 'react-dom'
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from 'react'
import {
  Archive, ArchiveRestore, ArrowLeft, Folder, FolderOpen, FolderPlus, Loader2, Monitor, MoreHorizontal, PanelLeftClose, Palette, Pencil, Plus,
  CheckSquare, ChevronDown, ChevronUp, Copy, History, Pin, PinOff, Search, Settings, Sparkles, Trash2, X,
} from 'lucide-react'
import { act, getState, isNarrow, navigate, request, setState, startAgyTask, startCodexTask, startTerminal, toast, useStore } from '../store'
import { includesTeamLeader, selectThreadRange } from '../thread-selection'
import { groupRows, recentRows, visibleRows, MAX_ROWS, VISIBLE_ROWS } from '../task-rows'
import { threadMarkdown } from '../thread-transcript'
import { ConfirmDialog, Modal } from './Modal'
import { ProjectColorDialog } from './ProjectColorDialog'
import type { AgyTaskSummary, CodexTaskSummary, TerminalSummary, ThreadSummary, Turn } from '../types'
import { copyText, parseModel, relativeTime, workspaceLabel } from '../util'
import { PROJECT_COLORS, projectColor } from '../projectColors'
import { Dropdown, MenuItem } from './Popover'
import { openProjectDialog } from './ProjectDialog'
import { teamNeedsUser, useLedTeam } from './TeamPanel'
import { presetRunActive, usePresetWorking } from './TaskPresets'
import { RenameInput } from './RenameInput'
import { HistorySearch } from './HistorySearch'
import { ImproveKindItems } from './ImproveMenu'
import { openImproveTask, type ImproveKind } from '../improve'
import { requestErrorMessage } from '../rpc-client'

const COLLAPSED_KEY = 'agentdesk.sidebar.collapsed'
const EMPTY_SELECTED: ReadonlySet<string> = new Set()

function readCollapsed(): string[] {
  try {
    const value = JSON.parse(localStorage.getItem(COLLAPSED_KEY) ?? '[]')
    return Array.isArray(value) ? value.filter((entry) => typeof entry === 'string') : []
  } catch {
    return []
  }
}

function writeCollapsed(paths: string[]) {
  try {
    localStorage.setItem(COLLAPSED_KEY, JSON.stringify(paths))
  } catch {}
}

// The sidebar unmounts when closed, so its scroll position lives here to survive reopening.
let taskTreeScroll = 0

/** Projects the user has opened up beyond the recent-task quota. */
const expandedGroups = new Set<string>()

/** Opens the composer for a new task in one project (or My PC). */
function newTaskIn(workspace: string) {
  setState((state) => ({ draft: { ...state.draft, workspace } }))
  navigate({ view: 'home' })
  setTimeout(() => document.querySelector<HTMLTextAreaElement>('.home-composer textarea')?.focus(), 30)
}

/** Copies the task's conversation as Markdown, to hand to another agent or chat. */
async function copyHistory(thread: ThreadSummary) {
  const turns = getState().turns[thread.id] ?? (await act<{ turns: Turn[] }>('thread.get', { threadId: thread.id }))?.turns
  if (!turns) return
  const model = parseModel(thread.model)
  try {
    await copyText(threadMarkdown({ ...thread, model: model ? `${model.provider} / ${model.id}` : thread.model }, turns))
    toast('履歴をコピーしました', 'success')
  } catch {
    toast('コピーできませんでした', 'error')
  }
}

/** Copies a Claude Code task's conversation, read from the file Claude Code keeps, as `copyHistory` does for a thread. */
async function copyTerminalHistory(terminal: TerminalSummary, onCopyFailed: (text: string) => void) {
  const snapshot = await act<{ turns: Turn[]; omitted: number; file: string | null }>('terminal.conversation', { terminalId: terminal.id })
  if (!snapshot) return
  if (!snapshot.turns.length) {
    toast('コピーできる会話がまだありません', 'info')
    return
  }
  let text: string
  try {
    text = threadMarkdown({ ...terminal, model: terminal.modelInUse ?? terminal.model }, snapshot.turns, { omitted: snapshot.omitted, file: snapshot.file })
  } catch {
    toast('コピーできませんでした', 'error')
    return
  }
  try {
    await copyText(text)
    toast('履歴をコピーしました', 'success')
  } catch {
    // The transcript read can outlast the browser's user-activation window.
    onCopyFailed(text)
  }
}

function CopyHistoryDialog({ text, onClose }: { text: string; onClose: () => void }) {
  const copy = () => {
    void copyText(text).then(() => {
      toast('履歴をコピーしました', 'success')
      onClose()
    }, () => toast('コピーできませんでした。本文を選択してコピーしてください', 'error'))
  }
  return <Modal title="履歴をコピー" onClose={onClose}>
    <div className="modal-body">
      <textarea className="history-copy-text" aria-label="履歴" readOnly value={text} rows={8} />
    </div>
    <div className="modal-actions">
      <button type="button" className="button primary" onClick={copy}>コピー</button>
    </div>
  </Modal>
}

const childWorking = (team: ReturnType<typeof useLedTeam>) => Boolean(team?.children.some((child) => child.state === 'running' || child.state === 'approval'))

// A team's children show in their leader's panel, not as tasks of their own.
const listedThread = (thread: ThreadSummary) => !thread.team?.childId && !thread.ab && !thread.preset
const listedCodex = (task: CodexTaskSummary) => !task.ab && (!task.team || task.team.role === 'leader')

type TaskRowData = ReturnType<typeof groupRows>[number]

/** What the row itself shows as under way: a turn, background work or a pending approval. */
function rowWorking(row: TaskRowData) {
  if (row.thread) return row.thread.status === 'running' || Boolean(row.thread.pendingApproval)
  if (row.codex) return row.codex.status === 'running' || Boolean(row.codex.pendingApproval)
  if (row.agy) return row.agy.state === 'running' || Boolean(row.agy.pendingApproval)
  const terminal = row.terminal!
  return terminal.state === 'running' && (terminal.activity === 'running' || terminal.activity === 'approval' || terminal.background > 0)
}

function groupTint(color: number) {
  const chosen = color >= 0 ? PROJECT_COLORS[color] : undefined
  return chosen
    ? { '--group-hue': chosen.hue, '--group-saturation': `${chosen.saturation}%`, '--group-lightness': `${chosen.lightness}%` } as CSSProperties
    : undefined
}

function TaskRow({ row, activeId, selection }: { row: TaskRowData; activeId: string | null; selection: ThreadSelection }) {
  const active = activeId === row.id
  if (row.thread) return <ThreadRow thread={row.thread} active={active} selection={selection} />
  if (row.codex) return <CodexRow task={row.codex} active={active} selection={selection} />
  if (row.agy) return <AgyRow task={row.agy} active={active} selection={selection} />
  return <TerminalRow terminal={row.terminal!} active={active} selection={selection} />
}

function ThreadStatus({ thread }: { thread: ThreadSummary }) {
  // A GPT team leader also shows what its children are doing, as a Claude leader does.
  const team = useLedTeam(thread.id)
  const delegating = usePresetWorking('thread', thread.id)
  if (thread.pendingApproval) return <span className="status-dot approval" title="承認待ち" />
  if (teamNeedsUser(team)) return <span className="status-dot approval" title="チームが確認を求めています" />
  if (thread.status === 'running') return <Loader2 size={13} className="spin muted" aria-label="作業中" />
  if (childWorking(team) || delegating) {
    return <Loader2 size={13} className="spin muted" aria-label="子が作業中" />
  }
  if (thread.status === 'error') return <span className="status-dot error" title="エラー" />
  return <span className="thread-time">{relativeTime(thread.updatedAt)}</span>
}

function TerminalStatus({ terminal }: { terminal: TerminalSummary }) {
  // A team's leader also shows what its children are doing: it may sleep while they work.
  const team = useLedTeam(terminal.id)
  const delegating = usePresetWorking('terminal', terminal.id)
  if (terminal.state === 'running' && terminal.activity === 'approval') return <span className="status-dot approval" title="承認待ち" />
  if (teamNeedsUser(team)) return <span className="status-dot approval" title="チームが確認を求めています" />
  if (terminal.state === 'running' && terminal.activity === 'running') return <Loader2 size={13} className="spin muted" aria-label="作業中" />
  if (terminal.state === 'running' && terminal.background > 0) return <Loader2 size={13} className="spin muted" aria-label="裏で作業中" />
  if (childWorking(team) || delegating) {
    return <Loader2 size={13} className="spin muted" aria-label="子が作業中" />
  }
  return <span className="thread-time">{relativeTime(terminal.updatedAt)}</span>
}

interface ThreadSelection {
  enabled: boolean
  selected: ReadonlySet<string>
  busy: boolean
  toggle: (id: string, range: boolean) => void
  group: (ids: string[]) => void
}

const ThreadRow = memo(function ThreadRow({ thread, active, selection }: { thread: ThreadSummary; active: boolean; selection: ThreadSelection }) {
  const leads = thread.team?.role === 'leader'
  const team = useLedTeam(thread.id)
  const [renaming, setRenaming] = useState(false)
  const [removing, setRemoving] = useState(false)
  const [title, setTitle] = useState(thread.title)
  const save = async () => {
    setRenaming(false)
    if (title.trim() && title.trim() !== thread.title) await act('thread.update', { threadId: thread.id, title: title.trim() })
  }
  return (
    <li className={`thread-row ${active ? 'active' : ''} ${selection.enabled && selection.selected.has(thread.id) ? 'selected' : ''}`}>
      {selection.enabled && (
        <input type="checkbox" className="thread-checkbox" aria-label={`${thread.title} を選択`}
          checked={selection.selected.has(thread.id)} disabled={selection.busy}
          onChange={() => {}}
          onClick={(event) => selection.toggle(thread.id, event.shiftKey)} />
      )}
      {renaming
        ? (
          <RenameInput className="rename-input" label="タスク名" value={title} saved={thread.title} onChange={setTitle} onSave={save} onCancel={() => setRenaming(false)} />
        )
        : (
          <button type="button" className="thread-button" disabled={selection.busy}
            onClick={(event) => selection.enabled || event.ctrlKey || event.metaKey || event.shiftKey
              ? selection.toggle(thread.id, event.shiftKey)
              : navigate({ view: 'thread', id: thread.id })} title={leads ? `エージェントチーム: ${thread.title}` : thread.title}>
            {leads && <span className="cl-mark tm-mark small" aria-label={team?.retiredEco ? 'エコモード' : 'エージェントチーム'}>{team?.retiredEco ? 'eco' : 'TM'}</span>}
            {thread.pinned && <Pin size={12} className="thread-pin" aria-label="ピン留め済み" />}
            <span className="thread-title">{thread.title}</span>
            <span className="thread-meta"><ThreadStatus thread={thread} /></span>
          </button>
        )}
      {!renaming && !selection.enabled && (
        <Dropdown
          placement="bottom"
          align="right"
          width={180}
          className="thread-actions"
          trigger={({ toggle }) => (
            <button type="button" className="icon-button small" aria-label="タスクの操作" onClick={toggle}>
              <MoreHorizontal size={14} />
            </button>
          )}
        >
          {(close) => (
            <>
              <MenuItem
                icon={<Pencil size={14} />}
                label="名前を変更"
                onSelect={() => {
                  close()
                  setTitle(thread.title)
                  setRenaming(true)
                }}
              />
              <MenuItem
                icon={<Copy size={14} />}
                label="履歴をコピー"
                onSelect={() => {
                  close()
                  void copyHistory(thread)
                }}
              />
              <MenuItem
                icon={thread.pinned ? <PinOff size={14} /> : <Pin size={14} />}
                label={thread.pinned ? 'ピン留めを解除' : 'ピン留め'}
                onSelect={() => {
                  close()
                  void act('thread.update', { threadId: thread.id, pinned: !thread.pinned })
                }}
              />
              <MenuItem
                icon={thread.archived ? <ArchiveRestore size={14} /> : <Archive size={14} />}
                label={thread.archived ? 'アーカイブから戻す' : 'アーカイブ'}
                onSelect={() => {
                  close()
                  void act('thread.update', { threadId: thread.id, archived: !thread.archived })
                }}
              />
              <MenuItem
                icon={<Trash2 size={14} />}
                label={leads ? 'チームを削除' : '削除'}
                hint="⌫"
                danger
                keys={['Backspace', 'Delete']}
                onSelect={() => {
                  close()
                  // Deleting a team's leader deletes its children and their reports: asked first.
                  if (leads) setRemoving(true)
                  else void act('thread.remove', { threadId: thread.id })
                }}
              />
            </>
          )}
        </Dropdown>
      )}
      {removing && (
        <ConfirmDialog title="チームを削除しますか？"
          body={<p>リーダーと子 {team?.children.length ?? 0} 人のタスクと、報告の記録を削除します。この操作は元に戻せません。実行中の作業は停止します。</p>}
          confirmLabel="チームを削除" danger
          onClose={() => setRemoving(false)} onConfirm={() => void act('thread.remove', { threadId: thread.id })} />
      )}
    </li>
  )
})

/** A Claude Code task in the list, marked "CL" ("TM" for a team's leader). */
const TerminalRow = memo(function TerminalRow({ terminal, active, selection }: { terminal: TerminalSummary; active: boolean; selection: ThreadSelection }) {
  const leads = terminal.team?.role === 'leader'
  const team = useLedTeam(terminal.id)
  const [renaming, setRenaming] = useState(false)
  const [removing, setRemoving] = useState(false)
  const [copyFallback, setCopyFallback] = useState<string | null>(null)
  const [title, setTitle] = useState(terminal.title)
  const save = async () => {
    setRenaming(false)
    if (title.trim() && title.trim() !== terminal.title) await act('terminal.update', { terminalId: terminal.id, title: title.trim() })
  }
  return (
    <li className={`thread-row terminal-row ${active ? 'active' : ''} ${selection.enabled && selection.selected.has(terminal.id) ? 'selected' : ''}`}>
      {selection.enabled && (
        <input type="checkbox" className="thread-checkbox" aria-label={`${terminal.title} を選択`}
          checked={selection.selected.has(terminal.id)} disabled={selection.busy}
          onChange={() => {}}
          onClick={(event) => selection.toggle(terminal.id, event.shiftKey)} />
      )}
      {renaming
        ? (
          <RenameInput className="rename-input" label="タスク名" value={title} saved={terminal.title} onChange={setTitle} onSave={save} onCancel={() => setRenaming(false)} />
        )
        : (
          <button type="button" className="thread-button" disabled={selection.busy}
            onClick={(event) => selection.enabled || event.ctrlKey || event.metaKey || event.shiftKey
              ? selection.toggle(terminal.id, event.shiftKey)
              : navigate({ view: 'terminal', id: terminal.id })} title={`${leads ? 'エージェントチーム' : 'Claude Code'}: ${terminal.title}`}>
            {leads
              ? <span className="cl-mark tm-mark small" aria-label={team?.retiredEco ? 'エコモード' : 'エージェントチーム'}>{team?.retiredEco ? 'eco' : 'TM'}</span>
              : <span className="cl-mark small" aria-label="Claude Code">CL</span>}
            {terminal.pinned && <Pin size={12} className="thread-pin" aria-label="ピン留め済み" />}
            <span className="thread-title">{terminal.title}</span>
            <span className="thread-meta"><TerminalStatus terminal={terminal} /></span>
          </button>
        )}
      {!renaming && !selection.enabled && (
        <Dropdown
          placement="bottom"
          align="right"
          width={180}
          className="thread-actions"
          trigger={({ toggle }) => (
            <button type="button" className="icon-button small" aria-label="タスクの操作" onClick={toggle}>
              <MoreHorizontal size={14} />
            </button>
          )}
        >
          {(close) => (
            <>
              <MenuItem
                icon={<Pencil size={14} />}
                label="名前を変更"
                onSelect={() => {
                  close()
                  setTitle(terminal.title)
                  setRenaming(true)
                }}
              />
              <MenuItem
                icon={<Copy size={14} />}
                label="履歴をコピー"
                onSelect={() => {
                  close()
                  void copyTerminalHistory(terminal, setCopyFallback)
                }}
              />
              <MenuItem
                icon={terminal.pinned ? <PinOff size={14} /> : <Pin size={14} />}
                label={terminal.pinned ? 'ピン留めを解除' : 'ピン留め'}
                onSelect={() => {
                  close()
                  void act('terminal.update', { terminalId: terminal.id, pinned: !terminal.pinned })
                }}
              />
              <MenuItem
                icon={terminal.archived ? <ArchiveRestore size={14} /> : <Archive size={14} />}
                label={terminal.archived ? 'アーカイブから戻す' : 'アーカイブ'}
                onSelect={() => {
                  close()
                  void act('terminal.update', { terminalId: terminal.id, archived: !terminal.archived })
                }}
              />
              <MenuItem
                icon={<Trash2 size={14} />}
                label={leads ? 'チームを削除' : '削除'}
                hint="⌫"
                danger
                keys={['Backspace', 'Delete']}
                onSelect={() => {
                  close()
                  // Deleting a team's leader deletes its children and their reports: asked first.
                  if (leads) setRemoving(true)
                  else void act('terminal.remove', { terminalId: terminal.id })
                }}
              />
            </>
          )}
        </Dropdown>
      )}
      {copyFallback !== null && createPortal(<CopyHistoryDialog text={copyFallback} onClose={() => setCopyFallback(null)} />, document.body)}
      {removing && (
        <ConfirmDialog title="チームを削除しますか？"
          body={<p>リーダーと子 {team?.children.length ?? 0} 人のタスクと、報告の記録を削除します。この操作は元に戻せません。実行中の作業は停止します。</p>}
          confirmLabel="チームを削除" danger
          onClose={() => setRemoving(false)} onConfirm={() => void act('terminal.remove', { terminalId: terminal.id })} />
      )}
    </li>
  )
})

const CodexRow = memo(function CodexRow({ task, active, selection }: { task: CodexTaskSummary; active: boolean; selection: ThreadSelection }) {
  const team = useLedTeam(task.id)
  const delegating = usePresetWorking('codex', task.id)
  const leads = task.team?.role === 'leader'
  const [renaming, setRenaming] = useState(false)
  const [removing, setRemoving] = useState(false)
  const [title, setTitle] = useState(task.title)
  const save = () => { setRenaming(false); if (title.trim() && title.trim() !== task.title) void act('codex.task.update', { taskId: task.id, title: title.trim() }) }
  const copy = async () => {
    const turns = getState().codexTurns[task.id] ?? (await act<{ turns: Turn[] }>('codex.task.get', { taskId: task.id }))?.turns
    if (!turns) return
    try { await copyText(threadMarkdown(task, turns)); toast('履歴をコピーしました', 'success') } catch { toast('コピーできませんでした', 'error') }
  }
  return <li className={`thread-row ${active ? 'active' : ''} ${selection.enabled && selection.selected.has(task.id) ? 'selected' : ''}`}>
    {selection.enabled && <input type="checkbox" className="thread-checkbox" aria-label={`${task.title} を選択`} checked={selection.selected.has(task.id)} disabled={selection.busy} onChange={() => {}} onClick={(event) => selection.toggle(task.id, event.shiftKey)} />}
    {renaming ? <RenameInput className="rename-input" label="タスク名" value={title} saved={task.title} onChange={setTitle} onSave={save} onCancel={() => setRenaming(false)} /> : <button type="button" className="thread-button" title={task.title} disabled={selection.busy} onClick={(event) => selection.enabled || event.ctrlKey || event.metaKey || event.shiftKey ? selection.toggle(task.id, event.shiftKey) : navigate({ view: 'codex', id: task.id })}>
      {leads ? <span className="cl-mark tm-mark small" aria-label="エージェントチーム">TM</span> : <span className="cl-mark small">GP</span>}{task.pinned && <Pin size={12} className="thread-pin" />}<span className="thread-title">{task.title}</span><span className="thread-meta">{task.pendingApproval || teamNeedsUser(team) ? <span className="status-dot approval" title="承認・確認待ち" /> : task.status === 'running' || childWorking(team) || delegating ? <Loader2 size={13} className="spin" /> : task.status === 'error' ? <span className="status-dot error" title="エラー" /> : <span className="thread-time">{relativeTime(task.updatedAt)}</span>}</span>
    </button>}
    {!renaming && !selection.enabled && <Dropdown placement="bottom" align="right" width={180} className="thread-actions" trigger={({ toggle }) => <button type="button" className="icon-button small" aria-label="GPの操作" onClick={toggle}><MoreHorizontal size={14} /></button>}>{(close) => <>
      <MenuItem icon={<Pencil size={14} />} label="名前を変更" onSelect={() => { close(); setTitle(task.title); setRenaming(true) }} />
      <MenuItem icon={<Copy size={14} />} label="履歴をコピー" onSelect={() => { close(); void copy() }} />
      <MenuItem icon={task.pinned ? <PinOff size={14} /> : <Pin size={14} />} label={task.pinned ? 'ピン留めを解除' : 'ピン留め'} onSelect={() => { close(); void act('codex.task.update', { taskId: task.id, pinned: !task.pinned }) }} />
      <MenuItem icon={task.archived ? <ArchiveRestore size={14} /> : <Archive size={14} />} label={task.archived ? 'アーカイブから戻す' : 'アーカイブ'} onSelect={() => { close(); void act('codex.task.update', { taskId: task.id, archived: !task.archived }) }} />
      <MenuItem icon={<Trash2 size={14} />} label={leads ? 'チームを削除' : '削除'} danger onSelect={() => { close(); setRemoving(true) }} />
    </>}</Dropdown>}
    {removing && <ConfirmDialog title={leads ? 'チームを削除' : 'GPタスクを削除'} body={<p>{leads ? `リーダーと子 ${team?.children.length ?? 0} 人のタスクと報告を削除します。` : '履歴を削除します。'}作業フォルダは削除しません。</p>} confirmLabel="削除" danger onClose={() => setRemoving(false)} onConfirm={() => void act('codex.task.remove', { taskId: task.id })} />}
  </li>
})

const AgyRow = memo(function AgyRow({ task, active, selection }: { task: AgyTaskSummary; active: boolean; selection: ThreadSelection }) {
  const team = useLedTeam(task.id)
  const delegating = usePresetWorking('agy', task.id)
  const leads = task.team?.role === 'leader'
  const [renaming, setRenaming] = useState(false)
  const [removing, setRemoving] = useState(false)
  const [title, setTitle] = useState(task.title)
  const save = () => { setRenaming(false); if (title.trim() && title.trim() !== task.title) void act('agy.task.update', { taskId: task.id, title: title.trim() }) }
  const copy = async () => {
    const turns = getState().agyTurns[task.id] ?? (await act<{ turns: Turn[] }>('agy.task.get', { taskId: task.id }))?.turns
    if (!turns) return
    try { await copyText(threadMarkdown(task, turns)); toast('履歴をコピーしました', 'success') } catch { toast('コピーできませんでした', 'error') }
  }
  return <li className={`thread-row ${active ? 'active' : ''} ${selection.enabled && selection.selected.has(task.id) ? 'selected' : ''}`}>
    {selection.enabled && <input type="checkbox" className="thread-checkbox" aria-label={`${task.title} を選択`} checked={selection.selected.has(task.id)} disabled={selection.busy} onChange={() => {}} onClick={(event) => selection.toggle(task.id, event.shiftKey)} />}
    {renaming ? <RenameInput className="rename-input" label="タスク名" value={title} saved={task.title} onChange={setTitle} onSave={save} onCancel={() => setRenaming(false)} /> : <button type="button" className="thread-button" title={task.title} disabled={selection.busy} onClick={(event) => selection.enabled || event.ctrlKey || event.metaKey || event.shiftKey ? selection.toggle(task.id, event.shiftKey) : navigate({ view: 'agy', id: task.id })}>
      {leads ? <span className="cl-mark tm-mark small" aria-label="エージェントチーム">TM</span> : <span className="cl-mark ag-mark small">AG</span>}{task.pinned && <Pin size={12} className="thread-pin" />}<span className="thread-title">{task.title || '新しいタスク'}</span><span className="thread-meta">{task.pendingApproval || teamNeedsUser(team) ? <span className="status-dot approval" title="承認・確認待ち" /> : task.state === 'running' || childWorking(team) || delegating ? <Loader2 size={13} className="spin" /> : task.status === 'error' ? <span className="status-dot error" title="エラー" /> : <span className="thread-time">{relativeTime(task.updatedAt)}</span>}</span>
    </button>}
    {!renaming && !selection.enabled && <Dropdown placement="bottom" align="right" width={180} className="thread-actions" trigger={({ toggle }) => <button type="button" className="icon-button small" aria-label="AGの操作" onClick={toggle}><MoreHorizontal size={14} /></button>}>{(close) => <>
      <MenuItem icon={<Pencil size={14} />} label="名前を変更" onSelect={() => { close(); setTitle(task.title); setRenaming(true) }} />
      <MenuItem icon={<Copy size={14} />} label="履歴をコピー" onSelect={() => { close(); void copy() }} />
      <MenuItem icon={task.pinned ? <PinOff size={14} /> : <Pin size={14} />} label={task.pinned ? 'ピン留めを解除' : 'ピン留め'} onSelect={() => { close(); void act('agy.task.update', { taskId: task.id, pinned: !task.pinned }) }} />
      <MenuItem icon={task.archived ? <ArchiveRestore size={14} /> : <Archive size={14} />} label={task.archived ? 'アーカイブから戻す' : 'アーカイブ'} onSelect={() => { close(); void act('agy.task.update', { taskId: task.id, archived: !task.archived }) }} />
      <MenuItem icon={<Trash2 size={14} />} label={leads ? 'チームを削除' : '削除'} danger onSelect={() => { close(); setRemoving(true) }} />
    </>}</Dropdown>}
    {removing && <ConfirmDialog title={leads ? 'チームを削除' : 'AGタスクを削除'} body={<p>{leads ? `リーダーと子 ${team?.children.length ?? 0} 人のタスクと報告を削除します。` : '履歴を削除します。'}作業フォルダは削除しません。</p>} confirmLabel="削除" danger onClose={() => setRemoving(false)} onConfirm={() => void act('agy.task.remove', { taskId: task.id })} />}
  </li>
})

interface Group {
  path: string
  label: string
  pc: boolean
  color: number
  threads: ThreadSummary[]
  terminals: TerminalSummary[]
  codex: CodexTaskSummary[]
  agy: AgyTaskSummary[]
}

const TaskGroup = memo(function TaskGroup({ group, collapsed, onToggle, expanded, onExpand, draftHere, activeId, searching, selection }: {
  group: Group
  collapsed: boolean
  onToggle: (path: string) => void
  expanded: boolean
  onExpand: (path: string) => void
  draftHere: boolean
  activeId: string | null
  searching: boolean
  selection: ThreadSelection
}) {
  const open = !collapsed || searching
  const rows = groupRows(group)
  const shownRows = visibleRows(rows, expanded, searching, activeId)
  // The button opens the rows past the first few, up to the cap.
  const more = Math.min(rows.filter((row) => !row.pinned).length, MAX_ROWS) - VISIBLE_ROWS
  const hasRows = rows.length > 0 || draftHere
  const [renaming, setRenaming] = useState(false)
  const [startingCodex, setStartingCodex] = useState(false)
  const [startingAgy, setStartingAgy] = useState(false)
  const agyInstalled = useStore((state) => state.server?.agyStatus === 'ready' || state.server?.agyStatus === 'failed')
  const [colorOpen, setColorOpen] = useState(false)
  const [hiding, setHiding] = useState(false)
  // The menu shows the kinds of task for improving AGENTS.md; `changed`: it can be put back.
  const [agentsMenu, setAgentsMenu] = useState<{ changed: boolean } | null>(null)
  const [restoringAgents, setRestoringAgents] = useState(false)
  const showAgentsMenu = async () => {
    try {
      setAgentsMenu(await request<{ changed: boolean }>('agentsMd.state', { workspace: group.path }))
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
  }
  const improveAgents = async (kind: ImproveKind) => {
    try {
      const { prompt } = await request<{ prompt: string }>('agentsMd.improve', { workspace: group.path })
      await openImproveTask(kind, group.path, prompt)
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
  }
  const restoreAgents = async () => {
    try {
      await request('agentsMd.restore', { workspace: group.path })
      toast('AGENTS.md を元に戻しました', 'success')
    } catch (reason) {
      toast(requestErrorMessage(reason), 'error')
    }
  }
  const [name, setName] = useState(group.label)
  const saveName = async () => {
    setRenaming(false)
    if (name.trim() && name.trim() !== group.label) await act('project.rename', { path: group.path, name: name.trim() })
  }
  const Icon = group.pc ? Monitor : open && hasRows ? FolderOpen : Folder
  const color = group.color
  const tint = groupTint(color)
  return (
    <section className={`task-group ${tint ? 'tinted' : ''}`} style={tint}>
      <div className="task-group-head">
        {renaming
          ? (
            <RenameInput className="rename-input" label="プロジェクト名" value={name} saved={group.label} onChange={setName} onSave={saveName} onCancel={() => setRenaming(false)} />
          )
          : (
            <button
              type="button"
              className="task-group-toggle"
              onClick={() => onToggle(group.path)}
              aria-expanded={open}
              title={group.pc ? `プロジェクトに属さないタスク（${group.path}）` : group.path}
            >
              <Icon size={15} />
              <span>{group.label}</span>
            </button>
          )}
        <div className="task-group-actions">
          {rows.length > 0 && (
            <button type="button" className="icon-button small" disabled={selection.busy}
              title="このProjectの表示中のセッションを全選択" aria-label={`${group.label} のセッションを全選択`}
              onClick={() => selection.group(shownRows.map((row) => row.id))}>
              <CheckSquare size={14} />
            </button>
          )}
          <button type="button" className="icon-button small task-start-button tm-button" title="エージェントチームを始める（リーダーや子のモデルを選んでから始めます）"
            aria-label={`${group.label} でエージェントチームを始める`} onClick={() => setState({ teamStart: group.path })}>
            TM
          </button>
          <button type="button" className="icon-button small task-start-button cl-button" title="Claude Code で新しいタスク" aria-label={`${group.label} で Claude Code を開く`}
            onClick={() => void startTerminal(group.path)}>
            CL
          </button>
          <button type="button" className="icon-button small task-start-button gp-button" title="Codex で新しいタスク" aria-label={`${group.label} で GP を始める`} disabled={startingCodex} onClick={async () => { setStartingCodex(true); try { await startCodexTask(group.path) } finally { setStartingCodex(false) } }}>GP</button>
          {agyInstalled && <button type="button" className="icon-button small task-start-button ag-button" title="Antigravity で新しいタスク" aria-label={`${group.label} で AG を始める`} disabled={startingAgy} onClick={async () => { setStartingAgy(true); try { await startAgyTask(group.path) } finally { setStartingAgy(false) } }}>AG</button>}
          <button type="button" className="icon-button small new-task-button" title="新しいタスク" aria-label={`${group.label} で新しいタスク`} onClick={() => newTaskIn(group.path)}>
            <Plus size={14} />
          </button>
          <Dropdown
            placement="bottom"
            align="right"
            width={200}
            onClose={() => setAgentsMenu(null)}
            trigger={({ toggle }) => (
              <button type="button" className="icon-button small" aria-label={`${group.label} の操作`} onClick={toggle}>
                <MoreHorizontal size={14} />
              </button>
            )}
          >
            {(close) => agentsMenu ? (
              <ImproveKindItems
                restorable={agentsMenu.changed}
                onPick={(kind) => { close(); void improveAgents(kind) }}
                onRestore={() => { close(); setRestoringAgents(true) }}
              />
            ) : (
              <>
                <MenuItem
                  icon={<Palette size={14} />}
                  label="色変更"
                  onSelect={() => { close(); setColorOpen(true) }}
                />
                {!group.pc && <MenuItem
                  icon={<Pencil size={14} />}
                  label="名前を変更"
                  onSelect={() => {
                    close()
                    setName(group.label)
                    setRenaming(true)
                  }}
                />}
                {!group.pc && (
                  <MenuItem
                    icon={<Sparkles size={14} />}
                    label="AGENTS.md を改善"
                    onSelect={() => void showAgentsMenu()}
                  />
                )}
                {!group.pc && (
                  <MenuItem
                    icon={<X size={14} />}
                    label="一覧から外す"
                    onSelect={() => { close(); setHiding(true) }}
                  />
                )}
              </>
            )}
          </Dropdown>
        </div>
      </div>
      {hiding && createPortal(
        <ConfirmDialog title="プロジェクトを一覧から外す" body={<p>セッションとフォルダは削除されません。同じフォルダを再登録すると、セッションも再表示されます。</p>}
          confirmLabel="一覧から外す" onClose={() => setHiding(false)} onConfirm={() => void act('project.hide', { path: group.path })} />,
        document.body,
      )}
      {restoringAgents && createPortal(
        <ConfirmDialog title="AGENTS.md を改善前に戻しますか？" body={<code>{group.path}</code>}
          confirmLabel="元に戻す" danger onClose={() => setRestoringAgents(false)} onConfirm={() => void restoreAgents()} />,
        document.body,
      )}
      {colorOpen && createPortal(
        <ProjectColorDialog path={group.path} label={group.label} selected={color} onClose={() => setColorOpen(false)} />,
        document.body,
      )}
      {open && hasRows && (
        <ul>
          {draftHere && (
            <li className="thread-row active draft-row">
              <button
                type="button"
                className="thread-button"
                onClick={() => document.querySelector<HTMLTextAreaElement>('.home-composer textarea')?.focus()}
              >
                <span className="thread-title">新しいタスク</span>
              </button>
            </li>
          )}
          {shownRows.map((row) => <TaskRow key={row.id} row={row} activeId={activeId} selection={selection} />)}
        </ul>
      )}
      {open && more > 0 && !searching && (
        <button type="button" className="task-more" aria-expanded={expanded} onClick={() => onExpand(group.path)}>
          {expanded ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          <span>{expanded ? '折りたたむ' : `さらに表示 (${more})`}</span>
        </button>
      )}

    </section>
  )
})

export function Sidebar() {
  const threads = useStore((state) => state.server?.threads) ?? []
  const terminals = useStore((state) => state.server?.terminals) ?? []
  const codex = useStore((state) => state.server?.codexTasks) ?? []
  const agy = useStore((state) => state.server?.agyTasks) ?? []
  const workspaces = useStore((state) => state.server?.settings.workspaces) ?? []
  const hiddenProjects = useStore((state) => state.server?.settings.hiddenProjects)
  const myPc = useStore((state) => state.server?.app.myPc) ?? ''
  const names = useStore((state) => state.server?.settings.projectNames)
  const colors = useStore((state) => state.server?.settings.projectColors)
  const accounts = useStore((state) => state.server?.accounts)
  const teams = useStore((state) => state.server?.teams)
  const presets = useStore((state) => state.server?.taskPresets)
  const updateOffered = useStore((state) => {
    const updates = state.server?.updates
    return Boolean(updates && (updates.app?.available || updates.codex.available || updates.claude.available || updates.agy.available))
  })
  const route = useStore((state) => state.route)
  const draftWorkspace = useStore((state) => state.draft.workspace)
  const [query, setQuery] = useState('')
  const [historyOpen, setHistoryOpen] = useState(false)
  const [archived, setArchived] = useState(false)
  const [collapsed, setCollapsed] = useState(readCollapsed)
  const [expandedPaths, setExpandedPaths] = useState(() => [...expandedGroups])
  const [selecting, setSelecting] = useState(false)
  const [selected, setSelected] = useState<string[]>([])
  const anchor = useRef<string | null>(null)
  const [confirming, setConfirming] = useState<string[] | null>(null)
  const [deleting, setDeleting] = useState(false)
  const tree = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    if (tree.current) tree.current.scrollTop = taskTreeScroll
  }, [])

  const needle = query.trim().toLowerCase()
  const groups = useMemo(() => {
    const shown = (task: { archived: boolean; title: string; workspace: string }) => Boolean(task.archived) === archived
      && (!needle || task.title.toLowerCase().includes(needle) || task.workspace.toLowerCase().includes(needle))
    const byWorkspace = <T extends { workspace: string }>(items: T[]) => {
      const map = new Map<string, T[]>()
      for (const item of items) {
        const list = map.get(item.workspace)
        if (list) list.push(item)
        else map.set(item.workspace, [item])
      }
      return map
    }
    const threadsByWs = byWorkspace(threads.filter((thread) => listedThread(thread) && shown(thread)))
    const terminalsByWs = byWorkspace(terminals.filter((terminal) => shown(terminal)))
    const codexByWs = byWorkspace(codex.filter((task) => listedCodex(task) && shown(task)))
    const agyByWs = byWorkspace(agy.filter((task) => shown(task)))
    // My PC first, then projects in recent-use order, then any project only a task remembers.
    const order = [myPc, ...workspaces, ...threads.map((thread) => thread.workspace), ...terminals.map((terminal) => terminal.workspace), ...codex.map((task) => task.workspace), ...agy.map((task) => task.workspace)].filter(Boolean)
    const hidden = new Set(hiddenProjects)
    const savedWorkspaces = new Set(workspaces)
    const result: Group[] = []
    for (const path of new Set(order)) {
      const pc = path === myPc
      if (!pc && hidden.has(path)) continue
      result.push({
        path,
        pc,
        label: workspaceLabel(path, myPc, names),
        color: projectColor(colors, path),
        threads: threadsByWs.get(path) ?? [],
        terminals: terminalsByWs.get(path) ?? [],
        codex: codexByWs.get(path) ?? [],
        agy: agyByWs.get(path) ?? [],
      })
    }
    const any = (group: Group) => group.threads.length > 0 || group.terminals.length > 0 || group.codex.length > 0 || group.agy.length > 0
    // Searching or browsing the archive shows only groups with matches; otherwise projects stay listed.
    return needle || archived
      ? result.filter(any)
      : result.filter((group) => group.pc || any(group) || savedWorkspaces.has(group.path))
  }, [threads, terminals, codex, agy, workspaces, hiddenProjects, myPc, names, colors, needle, archived])

  // Kept out of search and the archive view, so the top of the sidebar stays put while typing.
  const recent = useMemo(() => {
    const hidden = new Set(hiddenProjects)
    const live = (task: { archived: boolean; workspace: string }) => !task.archived && (task.workspace === myPc || !hidden.has(task.workspace))
    const rows = groupRows({
      threads: threads.filter((thread) => listedThread(thread) && live(thread)),
      terminals: terminals.filter(live),
      codex: codex.filter((task) => listedCodex(task) && live(task)),
      agy: agy.filter(live),
    })
    // A leader also counts as working while its children work, as its row's spinner shows.
    const busy = new Set([
      ...(teams ?? []).filter((team) => teamNeedsUser(team) || childWorking(team)).map((team) => team.leaderId),
      ...(presets ?? []).filter(presetRunActive).map((run) => run.source.id),
    ])
    return recentRows(rows, (row) => busy.has(row.id) || rowWorking(row))
  }, [threads, terminals, codex, agy, hiddenProjects, myPc, teams, presets])

  // Search/archive changes cannot leave hidden tasks selected for deletion.
  const activeId = route.view === 'thread' || route.view === 'terminal' || route.view === 'codex' || route.view === 'agy' ? route.id : null
  const { availableIds, visibleIds } = useMemo(() => {
    const expandedSet = new Set(expandedPaths)
    const collapsedSet = new Set(collapsed)
    const available = new Set<string>()
    const visible: string[] = []
    for (const group of groups) {
      const rows = visibleRows(groupRows(group), expandedSet.has(group.path), Boolean(needle), activeId)
      const isVisible = Boolean(needle) || !collapsedSet.has(group.path)
      for (const row of rows) {
        available.add(row.id)
        if (isVisible) visible.push(row.id)
      }
    }
    return { availableIds: available, visibleIds: visible }
  }, [groups, expandedPaths, collapsed, needle, activeId])
  const selectedIds = useMemo(() => selected.filter((id) => availableIds.has(id)), [selected, availableIds])
  useEffect(() => {
    setSelected((current) => {
      const next = current.filter((id) => availableIds.has(id))
      return next.length === current.length ? current : next
    })
  }, [availableIds])
  const clearSelection = () => {
    if (deleting) return
    setSelecting(false)
    setSelected([])
    anchor.current = null
  }
  const visibleIdsRef = useRef(visibleIds)
  visibleIdsRef.current = visibleIds
  const deletingRef = useRef(deleting)
  deletingRef.current = deleting
  const toggleSelect = useCallback((id: string, range: boolean) => {
    if (deletingRef.current) return
    setSelecting(true)
    const from = anchor.current
    setSelected((current) => selectThreadRange(current, visibleIdsRef.current, from, id, range))
    if (!range || from === null) anchor.current = id
  }, [])
  const groupSelect = useCallback((ids: string[]) => {
    if (deletingRef.current) return
    setSelecting(true)
    setSelected((current) => [...new Set([...current, ...ids])])
    anchor.current = ids[0] ?? null
  }, [])
  // Keep selection identity stable while selection mode is off so memoized rows skip re-renders.
  const activeSelected = selecting ? selectedIds : null
  const selection = useMemo<ThreadSelection>(() => ({
    enabled: selecting,
    selected: activeSelected ? new Set(activeSelected) : EMPTY_SELECTED,
    busy: deleting,
    toggle: toggleSelect,
    group: groupSelect,
  }), [selecting, activeSelected, deleting, toggleSelect, groupSelect])
  const removeSelected = async (ids: string[]) => {
    setDeleting(true)
    const failed: string[] = []
    // Reuse the removal fence, cancellation and durable index commit for each task.
    // No workspace/project removal RPC is called here.
    const terminalIds = new Set(terminals.map((terminal) => terminal.id))
    for (const threadId of ids) {
      try {
        if (codex.some((task) => task.id === threadId)) await request('codex.task.remove', { taskId: threadId })
        else if (agy.some((task) => task.id === threadId)) await request('agy.task.remove', { taskId: threadId })
        else if (terminalIds.has(threadId)) await request('terminal.remove', { terminalId: threadId })
        else await request('thread.remove', { threadId })
      } catch {
        failed.push(threadId)
      }
    }
    setDeleting(false)
    setSelected(failed)
    setSelecting(failed.length > 0)
    anchor.current = null
    if (failed.length) toast(`${ids.length - failed.length}件を削除しました。${failed.length}件の削除に失敗しました。接続や状態を確認して再試行してください。`, 'error')
    else toast(`${ids.length}件のセッションを削除しました。Projectは保持されています。`, 'success')
  }

  const expand = useCallback((path: string) => {
    if (expandedGroups.has(path)) expandedGroups.delete(path)
    else expandedGroups.add(path)
    setExpandedPaths([...expandedGroups])
  }, [])

  const toggle = useCallback((path: string) => {
    setCollapsed((current) => {
      const next = current.includes(path) ? current.filter((entry) => entry !== path) : [...current, path]
      writeCollapsed(next)
      return next
    })
  }, [])

  const connected = [
    accounts?.chatgpt.signedIn && 'ChatGPT',
    accounts?.openai?.configured && 'OpenAI',
    accounts?.claude.configured && 'Claude',
    accounts?.deepseek.configured && 'DeepSeek',
    accounts?.opencodeGo?.configured && 'OpenCode Go',
    accounts?.commandCode?.configured && 'Command Code',
    accounts?.localLlm?.configured && 'ローカル LLM',
  ].filter(Boolean)
  const archivedCount = threads.filter((thread) => thread.archived && !thread.team?.childId).length
    + terminals.filter((terminal) => terminal.archived).length + codex.filter((task) => task.archived && !task.ab && (!task.team || task.team.role === 'leader')).length
    + agy.filter((task) => task.archived).length
  const deletesTeam = useStore((state) => confirming !== null && includesTeamLeader(confirming, state.server?.teams ?? []))

  return (
    <aside className="sidebar" aria-label="タスク">
      <div className="sidebar-top">
        <div className="brand">
          <img className="brand-mark" src="/favicon.png" alt="" />
          <span>Agent Planet</span>
        </div>
        <button type="button" className="icon-button" title="サイドバーを閉じる (Ctrl+B)" aria-label="サイドバーを閉じる" onClick={() => setState({ sidebarOpen: false })}>
          <PanelLeftClose size={16} />
        </button>
      </div>
      {recent.length > 0 && (
        <div className={`recent-tasks ${selecting ? 'selecting' : ''}`} aria-label="最近のタスク">
          {recent.map((row) => {
            const tint = groupTint(projectColor(colors, row.workspace))
            return <ul key={row.id} className={tint ? 'tinted' : undefined} style={tint}><TaskRow row={row} activeId={activeId} selection={selection} /></ul>
          })}
        </div>
      )}
      <div className="search">
        <Search size={14} aria-hidden="true" />
        <input value={query} onChange={(event) => setQuery(event.target.value)} placeholder="タスクを検索" aria-label="タスクを検索" />
        <button type="button" className="icon-button small" aria-label="会話履歴を検索" title="会話履歴を検索" onClick={() => setHistoryOpen(true)}><History size={15} /></button>
      </div>
      {historyOpen && <HistorySearch initial={query} onClose={() => setHistoryOpen(false)} />}

      <div className="tasks-head">
        {archived
          ? (
            <button type="button" className="tasks-back" onClick={() => setArchived(false)}>
              <ArrowLeft size={13} /> アーカイブ
            </button>
          )
          : <span>タスク</span>}
        <span className="tasks-head-actions">
          <button type="button" className={`icon-button small ${selecting ? 'on' : ''}`}
            title="複数選択（Shiftクリックで範囲選択）" aria-label="セッションを複数選択" aria-pressed={selecting}
            disabled={deleting} onClick={() => selecting ? clearSelection() : setSelecting(true)}>
            <CheckSquare size={14} />
          </button>
          {!archived && (
            <button type="button" className="icon-button small" title="プロジェクトを作成" aria-label="プロジェクトを作成" onClick={openProjectDialog}>
              <FolderPlus size={14} />
            </button>
          )}
        <button
          type="button"
          className={`icon-button small ${archived ? 'on' : ''}`}
          title={archived ? 'タスクに戻る' : `アーカイブ済みを表示${archivedCount ? `（${archivedCount}）` : ''}`}
          aria-label="アーカイブ済みのタスク"
          aria-pressed={archived}
          onClick={() => setArchived(!archived)}
        >
          <Archive size={14} />
        </button>
        </span>
      </div>

      {selecting && (
        <div className="thread-selection-bar" aria-label="セッションの一括操作" aria-busy={deleting}>
          <div>
            <strong aria-live="polite">{deleting ? '削除中…' : `${selectedIds.length}件を選択`}</strong>
            <button type="button" className="icon-button small" aria-label="選択モードを終了" disabled={deleting} onClick={clearSelection}><X size={14} /></button>
          </div>
          <p>クリックで選択 · Shiftで範囲選択</p>
          <div>
            <button type="button" className="button" disabled={deleting || visibleIds.length === 0}
              onClick={() => setSelected([...visibleIds])}>表示中を全選択</button>
            <button type="button" className="button danger" disabled={deleting || selectedIds.length === 0}
              onClick={() => setConfirming([...selectedIds])}><Trash2 size={13} /> 削除</button>
          </div>
        </div>
      )}
      {confirming && (
        <ConfirmDialog title={`${confirming.length}件のセッションを削除しますか？`}
          body={<><p>選択したセッションの履歴を削除します。この操作は元に戻せません。実行中のセッションは停止します。</p>{deletesTeam && <p>選択したリーダーの子タスクと報告も削除されます。</p>}<p><strong>Project本体と作業フォルダは削除しません。</strong></p></>}
          confirmLabel={`${confirming.length}件を削除`} danger
          onClose={() => setConfirming(null)} onConfirm={() => void removeSelected(confirming)} />
      )}

      <nav ref={tree} className={`task-tree ${selecting ? 'selecting' : ''}`} onScroll={(event) => { taskTreeScroll = event.currentTarget.scrollTop }}>
        {groups.length === 0 && (
          <p className="empty-note">
            {needle ? '一致するタスクはありません' : archived ? 'アーカイブしたタスクはありません' : 'タスクはまだありません'}
          </p>
        )}
        {groups.map((group) => (
          <TaskGroup
            key={group.path}
            group={group}
            collapsed={collapsed.includes(group.path)}
            onToggle={toggle}
            expanded={expandedPaths.includes(group.path)}
            onExpand={expand}
            draftHere={!archived && !needle && route.view === 'home' && draftWorkspace === group.path}
            activeId={activeId}
            searching={Boolean(needle)}
            selection={selection}
          />
        ))}
      </nav>

      <div className="sidebar-bottom">
        <button
          type="button"
          className="nav-button"
          // On a phone the sidebar would stay open behind the dialog.
          onClick={() => setState({ settingsOpen: updateOffered ? 'about' : 'accounts', ...(isNarrow() ? { sidebarOpen: false } : {}) })}
        >
          <Settings size={15} />
          <span>設定</span>
          {updateOffered && <span className="update-dot" aria-label="更新があります" />}
          <span className="account-summary">{connected.length ? connected.join(' · ') : '未接続'}</span>
        </button>
      </div>
    </aside>
  )
}
