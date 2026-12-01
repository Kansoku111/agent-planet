import { useEffect, useMemo, useRef, useState } from 'react'
import { ArrowDown, ArrowUp, ChevronDown, FolderOpen, Loader2, MoreHorizontal, PanelLeftOpen, Paperclip, Pencil, Shield, ShieldAlert, ShieldCheck, ShieldQuestion, Square, Trash2, X } from 'lucide-react'
import { act, isImageAttachment, isTouch, setState, toast, uploadAttachment, upsertAgyTask, useStore } from '../store'
import type { AgyMode, AgyTaskSummary, Attachment } from '../types'
import { getDraft, useDraft, useImeField, imeComposing } from '../drafts'
import { workspaceLabel } from '../util'
import { TurnView } from './TurnView'
import { OpenInMenu } from './ThreadView'
import { TeamPanel, TeamToggle } from './TeamPanel'
import { Dropdown, MenuHeading, MenuItem } from './Popover'
import { ConfirmDialog } from './Modal'
import { RenameInput } from './RenameInput'
import { CodexModelPicker } from './CodexModelPicker'
import { agyFamilies, agyJoin, agySplit } from '../model-selection'
import { useConversationScroll } from './useConversationScroll'

const MODES: Record<AgyMode, { label: string; Icon: typeof Shield }> = {
  default: { label: '確認する', Icon: ShieldQuestion },
  'accept-edits': { label: '編集は自動', Icon: ShieldCheck },
  auto: { label: '自動', Icon: ShieldAlert },
  plan: { label: '計画のみ', Icon: Shield },
}
const LOCKED = '作業中・チームのリーダーはここでは変更できません'

/** Model and reasoning level, as the GP and CL pickers show them; null is AGY's own choice. */
function AgyModelPicker({ value, disabled, onChange }: { value: string | null; disabled: boolean; onChange: (model: string | null) => void }) {
  const list = useStore((state) => state.server?.agyModels)
  const families = useMemo(() => agyFamilies(list ?? []), [list])
  const models = useMemo(() => [{ id: '', name: 'AGY の既定', efforts: [] }, ...families.map((family) => ({ id: family.id, name: family.name, efforts: family.levels.map((level) => level.effort), defaultEffort: 'medium' }))], [families])
  const chosen = agySplit(families, value)
  return <CodexModelPicker task={{ model: chosen?.family.id ?? (value ? value : ''), effort: chosen?.effort ?? null }} models={models} disabled={disabled}
    onChange={async (choice) => {
      const family = families.find((entry) => entry.id === choice.model)
      onChange(family ? agyJoin(family, choice.effort) : null)
      return true
    }} />
}

function AgyModePicker({ value, disabled, onChange }: { value: AgyMode; disabled: boolean; onChange: (mode: AgyMode) => void }) {
  const { label, Icon } = MODES[value] ?? MODES.default
  return <Dropdown width={220} portal trigger={({ open, toggle }) => (
    <button type="button" className={`chip ${open ? 'active' : ''} ${value === 'auto' ? 'warn' : ''}`} aria-label={`モード: ${label}`} aria-haspopup="menu" aria-expanded={open}
      disabled={disabled} title={disabled ? LOCKED : 'モード'} onClick={toggle}>
      <Icon size={13} /><span>{label}</span><ChevronDown size={13} />
    </button>
  )}>{(close) => <>
    <MenuHeading>モード</MenuHeading>
    {(Object.keys(MODES) as AgyMode[]).map((mode) => {
      const { label, Icon } = MODES[mode]
      return <MenuItem key={mode} icon={<Icon size={15} />} label={label} selected={mode === value} danger={mode === 'auto'}
        onSelect={() => { close(); if (mode !== value) onChange(mode) }} />
    })}
  </>}</Dropdown>
}

function statusLabel(task: AgyTaskSummary) {
  if (task.pendingApproval) return '承認待ち'
  if (task.state === 'running') return '作業中'
  if (task.status === 'error') return 'エラー'
  return '待機中'
}

/** Laid out as a CL task's header: name (double-click to rename), folder, state, then the task's actions. */
function Header({ task, working }: { task: AgyTaskSummary; working: boolean }) {
  const sidebarOpen = useStore((state) => state.sidebarOpen)
  const myPc = useStore((state) => state.server?.app.myPc)
  const names = useStore((state) => state.server?.settings.projectNames)
  const team = useStore((state) => state.server?.teams?.find((entry) => entry.leaderId === task.id))
  const [renaming, setRenaming] = useState(false)
  const [removing, setRemoving] = useState(false)
  const [title, setTitle] = useState(task.title)
  useEffect(() => setTitle(task.title), [task.title])
  const save = async () => {
    setRenaming(false)
    if (title.trim() && title.trim() !== task.title) await act('agy.task.update', { taskId: task.id, title: title.trim() })
  }
  const leads = task.team?.role === 'leader' || Boolean(team)
  const state = task.pendingApproval ? 'approval' : working ? 'running' : 'idle'
  return <header className="main-header">
    <div className="header-left">
      {!sidebarOpen && <button type="button" className="icon-button" aria-label="サイドバーを開く" title="サイドバーを開く (Ctrl+B)" onClick={() => setState({ sidebarOpen: true })}><PanelLeftOpen size={16} /></button>}
      {leads ? <span className="cl-mark tm-mark" title="エージェントチームのリーダー（Antigravity）">TM</span> : <span className="cl-mark ag-mark" aria-hidden="true">AG</span>}
      {renaming
        ? <RenameInput className="title-input" label="タスク名" value={title} saved={task.title} onChange={setTitle} onSave={save} onCancel={() => setRenaming(false)} />
        : <h1 className="thread-heading" onDoubleClick={() => setRenaming(true)} title={task.title}>{task.title || '新しいタスク'}</h1>}
      <span className="header-chip" title={task.workspace}><FolderOpen size={13} />{workspaceLabel(task.workspace, myPc, names)}</span>
      <span className={`header-chip terminal-status ${state}`}>{working && <Loader2 size={12} className="spin" />}{statusLabel(task)}</span>
    </div>
    <div className="header-right">
      {team && <TeamToggle team={team} />}
      <OpenInMenu workspace={task.workspace} />
      <Dropdown placement="bottom" align="right" width={200} trigger={({ toggle }) => (
        <button type="button" className="icon-button" aria-label="その他の操作" onClick={toggle}><MoreHorizontal size={16} /></button>
      )}>{(close) => <>
        <MenuItem icon={<Pencil size={14} />} label="名前を変更" onSelect={() => { close(); setRenaming(true) }} />
        {working && <MenuItem icon={<Square size={14} />} label="停止" onSelect={() => { close(); void act('agy.task.stop', { taskId: task.id }) }} />}
        <MenuItem icon={<Trash2 size={14} />} label={leads ? 'チームを削除' : '削除'} description={leads ? 'リーダーと子のタスクをすべて削除します' : undefined} danger
          onSelect={() => { close(); if (leads) setRemoving(true); else void act('agy.task.remove', { taskId: task.id }) }} />
      </>}</Dropdown>
    </div>
    {removing && <ConfirmDialog title="チームを削除しますか？"
      body={<p>リーダーと子 {team?.children.length ?? 0} 人のタスクと、報告の記録を削除します。この操作は元に戻せません。実行中の作業は停止します。</p>}
      confirmLabel="チームを削除" danger onClose={() => setRemoving(false)} onConfirm={() => void act('agy.task.remove', { taskId: task.id })} />}
  </header>
}

/** A task on the user's Antigravity (`agy acp`), or a team's AGY leader. */
export function AgyView({ taskId }: { taskId: string }) {
  const task = useStore((state) => state.server?.agyTasks?.find((entry) => entry.id === taskId))
  const turns = useStore((state) => state.agyTurns[taskId])
  const team = useStore((state) => state.server?.teams?.find((entry) => entry.leaderId === taskId))
  const teamPanel = useStore((state) => state.teamPanel)
  const draftKey = `agy:${taskId}`
  const [text, setText] = useDraft(draftKey)
  const ime = useImeField()
  const [images, setImages] = useState<Attachment[]>([])
  const [busy, setBusy] = useState(false)
  const [uploading, setUploading] = useState(false)
  const input = useRef<HTMLInputElement>(null)
  const { scroller, stick, showJump, onScroll } = useConversationScroll(taskId, Boolean(task), turns)
  if (!task) return <div className="main-empty">タスクが見つかりません</div>
  // AGY takes one prompt at a time: a new message waits for the turn to end.
  const working = task.state === 'running'
  const owned = Boolean(task.team || team)
  const update = async (patch: Partial<AgyTaskSummary>) => {
    const result = await act<{ task: AgyTaskSummary }>('agy.task.update', { taskId, ...patch })
    if (result) upsertAgyTask(result.task)
  }
  const send = async () => {
    const sentText = getDraft(draftKey), sentImages = images
    if (busy || uploading || working || (!sentText.trim() && !sentImages.length)) return
    setBusy(true)
    const result = await act('agy.task.send', { taskId, text: sentText.trim(), images: sentImages.map(({ file, mimeType, name }) => ({ file, mimeType, name })) })
    setBusy(false)
    if (result) { if (getDraft(draftKey) === sentText) setText(''); setImages((current) => current === sentImages ? [] : current); stick.current = true }
  }
  const addFiles = async (files: File[]) => {
    setUploading(true)
    for (const file of files) {
      if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(file.type)) { toast('画像を選択してください', 'error'); continue }
      const saved = await uploadAttachment(file)
      if (saved && isImageAttachment(saved)) setImages((current) => [...current, saved])
    }
    setUploading(false)
  }
  // Nothing said yet: the field sits mid-screen, as in a new CL task.
  const fresh = Boolean(turns) && turns!.length === 0 && !working
  return <div className={`thread-view terminal-view agent-view${fresh ? ' fresh' : ''}`}>
    <Header task={task} working={working} />
    <div className="thread-body"><div className="thread-main"><div className="terminal-chat">
      <div className="scroller" ref={scroller} onScroll={onScroll}><div className="column">
        {!turns && <div className="loading-turns"><Loader2 size={14} className="spin" /> 読み込み中…</div>}
        {turns?.map((turn) => <TurnView key={turn.id} turn={turn} workspace={task.workspace} />)}
      </div></div>
      {showJump && <button type="button" className="jump terminal-chat-jump" aria-label="最新へ移動" onClick={() => scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' })}><ArrowDown size={15} /></button>}
    </div><div className="dock terminal-dock"><div className="column"><div className="composer">
      {images.length > 0 && <div className="attachments">{images.map((image) => <div className="attachment" key={image.file}><img src={image.previewUrl} alt={image.name} /><button type="button" className="attachment-remove" aria-label="添付を外す" onClick={() => setImages((current) => current.filter((entry) => entry.file !== image.file))}><X size={12} /></button></div>)}</div>}
      <textarea {...ime.fieldProps} rows={1} value={text} aria-label="Antigravity に送るメッセージ" placeholder={working ? '作業が終わってから送信できます' : 'Antigravity に送るメッセージ'} onChange={(event) => setText(event.target.value)} onPaste={(event) => { if (event.clipboardData.files.length) { event.preventDefault(); void addFiles([...event.clipboardData.files]) } }} onKeyDown={(event) => { if (event.key === 'Enter' && !event.shiftKey && !imeComposing(event) && !isTouch()) { event.preventDefault(); void send() } }} />
      <div className="composer-bar"><div className="composer-left">
        <button type="button" className="icon-button" aria-label="画像を添付" onClick={() => input.current?.click()}><Paperclip size={16} /></button><input ref={input} type="file" accept="image/png,image/jpeg,image/gif,image/webp" multiple hidden onChange={(event) => { void addFiles([...event.target.files ?? []]); event.target.value = '' }} />
        <AgyModelPicker value={task.model} disabled={working || owned} onChange={(model) => void update({ model: model ?? '' })} />
        <AgyModePicker value={task.mode} disabled={working || owned} onChange={(mode) => void update({ mode })} />
      </div><div className="composer-right">{working
        // As in a CL task: while it works, the send button stops it.
        ? <button type="button" className="send-button stop" title="停止" aria-label="停止" onPointerDown={(event) => event.preventDefault()} onClick={() => void act('agy.task.stop', { taskId })}><Square size={12} fill="currentColor" /></button>
        : <button type="button" className="send-button" title="送信" aria-label="送信" disabled={busy || uploading || (!text.trim() && !images.length)} onPointerDown={(event) => { event.preventDefault(); ime.confirm() }} onClick={() => void send()}><ArrowUp size={17} /></button>}</div></div>
    </div></div></div></div>{team && teamPanel && <TeamPanel team={team} />}</div>
  </div>
}
