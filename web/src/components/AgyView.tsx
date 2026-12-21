import { PreviousSession, NextSessions } from './Handoff'
import { useRef, useState } from 'react'
import { ArrowDown, ArrowUp, ChevronDown, Loader2, Paperclip, Shield, ShieldAlert, ShieldCheck, ShieldHalf, ShieldQuestion, X } from 'lucide-react'
import { noteImproveSend } from '../improve'
import { act, isImageAttachment, isNarrow, isTouch, toast, uploadAttachment, upsertAgyTask, useStore } from '../store'
import type { AgyMode, AgyTaskSummary, Attachment } from '../types'
import { getDraft, useDraft, useImeField, imeComposing } from '../drafts'
import { TurnView } from './TurnView'
import { TeamPanel, TeamToggle } from './TeamPanel'
import { Dropdown, MenuHeading, MenuItem } from './Popover'
import { AgentTaskHeader, StopButton } from './AgentTaskHeader'
import { AgyModelPicker } from './AgyModelPicker'
import { SideChatPanel, SideChatToggle } from './SideChat'
import { TaskPresetRuns, TaskPresetToggle } from './TaskPresets'
import { useConversationScroll } from './useConversationScroll'
import { UsageRing } from './UsageRing'
import { SessionDataPanel } from './SessionDataPanel'
import { insertSkill, SkillPicker } from './SkillPicker'
import { PromptPresets } from './PromptPresets'
import { SubagentToggle } from './ThreadView'
import { SubagentPanel } from './SubagentPanel'

const MODES: Record<AgyMode, { label: string; Icon: typeof Shield }> = {
  default: { label: '確認する', Icon: ShieldQuestion },
  'accept-edits': { label: '編集は自動', Icon: ShieldCheck },
  auto: { label: '自動', Icon: ShieldHalf },
  'full-access': { label: 'フルアクセス', Icon: ShieldAlert },
  plan: { label: '計画のみ', Icon: Shield },
}
const LOCKED = '作業中・チームのリーダーはここでは変更できません'

function AgyModePicker({ value, disabled, onChange }: { value: AgyMode; disabled: boolean; onChange: (mode: AgyMode) => void }) {
  const { label, Icon } = MODES[value] ?? MODES.default
  return <Dropdown width={220} portal trigger={({ open, toggle }) => (
    <button type="button" className={`chip ${open ? 'active' : ''} ${value === 'full-access' ? 'warn' : ''}`} aria-label={`モード: ${label}`} aria-haspopup="menu" aria-expanded={open}
      disabled={disabled} title={disabled ? LOCKED : 'モード'} onClick={toggle}>
      <Icon size={13} /><span>{label}</span><ChevronDown size={13} />
    </button>
  )}>{(close) => <>
    <MenuHeading>モード</MenuHeading>
    {(Object.keys(MODES) as AgyMode[]).map((mode) => {
      const { label, Icon } = MODES[mode]
      return <MenuItem key={mode} icon={<Icon size={15} />} label={label} selected={mode === value} danger={mode === 'full-access'}
        onSelect={() => { close(); if (mode !== value) onChange(mode) }} />
    })}
  </>}</Dropdown>
}

/** A task on the user's Antigravity (`agy acp`), or a team's AGY leader. */
export function AgyView({ taskId }: { taskId: string }) {
  const task = useStore((state) => state.server?.agyTasks?.find((entry) => entry.id === taskId))
  const turns = useStore((state) => state.agyTurns[taskId])
  const team = useStore((state) => state.server?.teams?.find((entry) => entry.leaderId === taskId))
  const teamPanel = useStore((state) => state.teamPanel)
  const sideOpen = useStore((state) => state.sideChatPanel)
  const subagentPanel = useStore((state) => state.subagentPanel)
  const dataOpen = useStore((state) => state.sessionDataPanel)
  const [presetOpen, setPresetOpen] = useState(() => !isNarrow())
  const draftKey = `agy:${taskId}`
  const [text, setText] = useDraft(draftKey)
  const ime = useImeField()
  const [images, setImages] = useState<Attachment[]>([])
  const [busy, setBusy] = useState(false)
  const [uploading, setUploading] = useState(0)
  const input = useRef<HTMLInputElement>(null)
  const { scroller, stick, showJump, onScroll } = useConversationScroll(taskId, Boolean(task), turns)
  if (!task) return <div className="main-empty">タスクが見つかりません</div>
  // AGY takes one prompt at a time: a new message waits for the turn to end.
  const working = task.state === 'running'
  const owned = Boolean(task.team || team)
  const source = { kind: 'agy', id: taskId } as const
  const stop = () => void act('agy.task.stop', { taskId })
  const update = async (patch: Partial<AgyTaskSummary>) => {
    const result = await act<{ task: AgyTaskSummary }>('agy.task.update', { taskId, ...patch })
    if (result) upsertAgyTask(result.task)
  }
  const send = async () => {
    const sentText = getDraft(draftKey), sentImages = images
    if (busy || uploading > 0 || working || (!sentText.trim() && !sentImages.length)) return
    noteImproveSend(taskId)
    setBusy(true)
    const result = await act('agy.task.send', { taskId, text: sentText.trim(), images: sentImages.map(({ file, mimeType, name }) => ({ file, mimeType, name })) })
    setBusy(false)
    if (result) { if (getDraft(draftKey) === sentText) setText(''); setImages((current) => current === sentImages ? [] : current); stick.current = true }
  }
  const addFiles = async (files: File[]) => {
    // Counted, as in Composer: with two drops at once, the first to finish must not let the
    // message go without the other's images.
    setUploading((count) => count + 1)
    try {
      for (const file of files) {
        if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(file.type)) { toast('画像を選択してください', 'error'); continue }
        const saved = await uploadAttachment(file)
        if (saved && isImageAttachment(saved)) setImages((current) => [...current, saved])
      }
    } finally {
      setUploading((count) => count - 1)
    }
  }
  // Nothing said yet: the field sits mid-screen, as in a new CL task.
  const fresh = !task.handoffFrom && Boolean(turns) && turns!.length === 0 && !working
  const sideChat = team ? { kind: 'team' as const, id: team.id, workspace: team.workspace } : !owned ? { kind: 'agy' as const, id: taskId, workspace: task.workspace } : null
  return <div className={`thread-view terminal-view agent-view${fresh ? ' fresh' : ''}`}>
    <AgentTaskHeader mark="AG" markClass="ag-mark" title={task.title} workspace={task.workspace} team={team} leads={task.team?.role === 'leader' || Boolean(team)}
      state={task.pendingApproval ? 'approval' : working ? 'running' : task.status === 'error' ? 'error' : 'idle'}
      tools={<>
        {team && <TeamToggle team={team} />}
        {team ? <SideChatToggle kind="team" id={team.id} /> : !owned && <>
          <SubagentToggle threadId={taskId} />
          <SideChatToggle kind="agy" id={taskId} />
          <TaskPresetToggle source={source} open={presetOpen} onToggle={() => setPresetOpen((open) => !open)} />
        </>}
      </>}
      openTask={!owned ? source : undefined}
      onRename={(title) => act('agy.task.update', { taskId, title })}
      onStop={working ? stop : undefined}
      onRemove={() => void act('agy.task.remove', { taskId })} />
    <div className="thread-body"><div className="thread-main"><div className="terminal-chat">
      <div className="scroller" ref={scroller} onScroll={onScroll}><div className="column">
        <PreviousSession key={task.id} kind="agy" task={task} />
        {!turns && <div className="loading-turns"><Loader2 size={14} className="spin" /> 読み込み中…</div>}
        {turns?.map((turn) => <TurnView key={turn.id} turn={turn} workspace={task.workspace} />)}
        <NextSessions kind="agy" task={task} />
      </div></div>
      {showJump && <button type="button" className="jump terminal-chat-jump" aria-label="最新へ移動" onClick={() => scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' })}><ArrowDown size={15} /></button>}
    </div><div className="dock terminal-dock"><div className="column"><div className="composer">
      {images.length > 0 && <div className="attachments">{images.map((image) => <div className="attachment" key={image.file}><img src={image.previewUrl} alt={image.name} /><button type="button" className="attachment-remove" aria-label="添付を外す" onClick={() => setImages((current) => current.filter((entry) => entry.file !== image.file))}><X size={12} /></button></div>)}</div>}
      <textarea {...ime.fieldProps} rows={1} value={text} aria-label="Antigravity に送るメッセージ" placeholder={working ? '作業が終わってから送信できます' : 'Antigravity に送るメッセージ'} onChange={(event) => setText(event.target.value)} onPaste={(event) => { if (event.clipboardData.files.length) { event.preventDefault(); void addFiles([...event.clipboardData.files]) } }} onKeyDown={(event) => { if (event.key === 'Enter' && !event.shiftKey && !imeComposing(event) && !isTouch()) { event.preventDefault(); void send() } }} />
      <div className="composer-bar"><div className="composer-left">
        <button type="button" className="icon-button" aria-label="画像を添付" onClick={() => input.current?.click()}><Paperclip size={16} /></button><input ref={input} type="file" accept="image/png,image/jpeg,image/gif,image/webp" multiple hidden onChange={(event) => { void addFiles([...event.target.files ?? []]); event.target.value = '' }} />
        <PromptPresets workspace={task.workspace} draftKey={draftKey} input={ime.fieldProps.ref} />
        <SkillPicker source={{ kind: 'agy', taskId }} onSelect={(name, known) => {
          const element = ime.fieldProps.ref.current
          const next = insertSkill('agy', getDraft(draftKey), 0, 0, name, known)
          setText(next.text)
          requestAnimationFrame(() => { element?.focus(); element?.setSelectionRange(next.caret, next.caret) })
        }} />
        <AgyModelPicker value={task.model} disabled={working || owned} onChange={(model) => void update({ model: model ?? '' })}
          custom={task.custom} onCustom={(custom) => void update({ custom })} />
        <AgyModePicker value={task.mode} disabled={working || owned} onChange={(mode) => void update({ mode })} />
      </div><div className="composer-right"><UsageRing usage={task.usage} />{working
        ? <StopButton onStop={stop} />
        : <button type="button" className="send-button" title="送信" aria-label="送信" disabled={busy || uploading > 0 || (!text.trim() && !images.length)} onPointerDown={(event) => { event.preventDefault(); ime.confirm() }} onClick={() => void send()}><ArrowUp size={17} /></button>}</div></div>
    </div></div></div></div>{dataOpen ? <SessionDataPanel kind="agy" id={taskId} working={working} model={task.model} usage={task.usage} turns={turns} />
      : sideOpen && sideChat ? <SideChatPanel key={`${sideChat.kind}:${sideChat.id}`} kind={sideChat.kind} id={sideChat.id} workspace={sideChat.workspace} />
      : team ? teamPanel && <TeamPanel team={team} /> : subagentPanel && <SubagentPanel taskId={taskId} workspace={task.workspace} />}
    {!owned && presetOpen && <TaskPresetRuns source={source} onClose={() => setPresetOpen(false)} />}</div>
  </div>
}
