import { useMemo, useRef, useState } from 'react'
import { ArrowDown, ArrowUp, ChevronDown, FolderOpen, Loader2, PanelLeftOpen, Paperclip, Shield, ShieldAlert, ShieldCheck, ShieldQuestion, Square, X } from 'lucide-react'
import { act, isImageAttachment, isTouch, setState, toast, uploadAttachment, upsertAgyTask, useStore } from '../store'
import type { AgyMode, AgyTaskSummary, Attachment } from '../types'
import { getDraft, useDraft, useImeField, imeComposing } from '../drafts'
import { workspaceLabel } from '../util'
import { TurnView } from './TurnView'
import { OpenInMenu } from './ThreadView'
import { TeamPanel, TeamToggle } from './TeamPanel'
import { Dropdown, MenuHeading, MenuItem } from './Popover'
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

/** A task on the user's Antigravity (`agy acp`), or a team's AGY leader. */
export function AgyView({ taskId }: { taskId: string }) {
  const task = useStore((state) => state.server?.agyTasks?.find((entry) => entry.id === taskId))
  const turns = useStore((state) => state.agyTurns[taskId])
  const sidebarOpen = useStore((state) => state.sidebarOpen)
  const team = useStore((state) => state.server?.teams?.find((entry) => entry.leaderId === taskId))
  const teamPanel = useStore((state) => state.teamPanel)
  const myPc = useStore((state) => state.server?.app.myPc)
  const names = useStore((state) => state.server?.settings.projectNames)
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
  return <div className="thread-view terminal-view agent-view">
    <header className="main-header"><div className="header-left">
      {!sidebarOpen && <button type="button" className="icon-button" aria-label="サイドバーを開く" onClick={() => setState({ sidebarOpen: true })}><PanelLeftOpen size={16} /></button>}
      <span className="cl-mark ag-mark">AG</span><h1 className="thread-heading" title={task.title}>{task.title || '新しいタスク'}</h1>
      <span className="header-chip" title={task.workspace}><FolderOpen size={13} />{workspaceLabel(task.workspace, myPc, names)}</span>
    </div><div className="header-right">
      {team && <TeamToggle team={team} />}
      {working && <button type="button" className="button ghost" onClick={() => void act('agy.task.stop', { taskId })}><Square size={13} /> 停止</button>}
      <OpenInMenu workspace={task.workspace} />
    </div></header>
    <div className="thread-body"><div className="thread-main"><div className="terminal-chat">
      <div className="scroller" ref={scroller} onScroll={onScroll}><div className="column">
        {!turns && <div className="loading-turns"><Loader2 size={14} className="spin" /> 読み込み中…</div>}
        {turns?.map((turn) => <TurnView key={turn.id} turn={turn} workspace={task.workspace} />)}
      </div></div>
      {showJump && <button type="button" className="jump terminal-chat-jump" aria-label="最新へ移動" onClick={() => scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' })}><ArrowDown size={15} /></button>}
    </div><div className="dock terminal-dock"><div className="column"><div className="composer">
      {images.length > 0 && <div className="attachments">{images.map((image) => <div className="attachment" key={image.file}><img src={image.previewUrl} alt={image.name} /><button type="button" className="attachment-remove" aria-label="添付を外す" onClick={() => setImages((current) => current.filter((entry) => entry.file !== image.file))}><X size={12} /></button></div>)}</div>}
      <textarea {...ime.fieldProps} rows={2} value={text} aria-label="メッセージ" placeholder={working ? '作業が終わってから送信できます' : 'メッセージを入力…'} onChange={(event) => setText(event.target.value)} onPaste={(event) => { if (event.clipboardData.files.length) { event.preventDefault(); void addFiles([...event.clipboardData.files]) } }} onKeyDown={(event) => { if (event.key === 'Enter' && !event.shiftKey && !imeComposing(event) && !isTouch()) { event.preventDefault(); void send() } }} />
      <div className="composer-bar"><div className="composer-left">
        <button type="button" className="icon-button" aria-label="画像を添付" onClick={() => input.current?.click()}><Paperclip size={16} /></button><input ref={input} type="file" accept="image/png,image/jpeg,image/gif,image/webp" multiple hidden onChange={(event) => { void addFiles([...event.target.files ?? []]); event.target.value = '' }} />
        <AgyModelPicker value={task.model} disabled={working || owned} onChange={(model) => void update({ model: model ?? '' })} />
        <AgyModePicker value={task.mode} disabled={working || owned} onChange={(mode) => void update({ mode })} />
      </div><div className="composer-right"><button type="button" className="send-button" title="送信" aria-label="送信" disabled={busy || uploading || working || (!text.trim() && !images.length)} onPointerDown={(event) => { event.preventDefault(); ime.confirm() }} onClick={() => void send()}><ArrowUp size={17} /></button></div></div>
    </div></div></div></div>{team && teamPanel && <TeamPanel team={team} />}</div>
  </div>
}
