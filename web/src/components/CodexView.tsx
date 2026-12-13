import { useEffect, useRef, useState } from 'react'
import { ArrowDown, ArrowUp, Loader2, Paperclip, X } from 'lucide-react'
import { noteImproveSend } from '../improve'
import { act, isImageAttachment, isNarrow, isTouch, loadCodexPermissions, request, toast, uploadAttachment, upsertCodexTask, useStore } from '../store'
import type { Attachment, CodexTaskSummary } from '../types'
import { getDraft, useDraft, useImeField, imeComposing } from '../drafts'
import { TurnView } from './TurnView'
import { CodexModelPicker } from './CodexModelPicker'
import { CodexPermissionPicker } from './CodexPermissionPicker'
import { CodexQuestionCard } from './CodexQuestionCard'
import { SubagentToggle } from './ThreadView'
import { SubagentPanel } from './SubagentPanel'
import { SideChatPanel, SideChatToggle } from './SideChat'
import { TeamPanel, TeamToggle } from './TeamPanel'
import { TaskPresetRuns, TaskPresetToggle } from './TaskPresets'
import { useConversationScroll } from './useConversationScroll'
import { UsageRing } from './UsageRing'
import { SessionDataPanel } from './SessionDataPanel'
import { AgentTaskHeader, StopButton } from './AgentTaskHeader'
import { insertSkill, SkillPicker } from './SkillPicker'
import { PromptPresets } from './PromptPresets'
import { UNUSABLE_CUSTOM_NAME, customModelOf, harnessCustoms } from '../model-selection'

export function CodexView({ taskId }: { taskId: string }) {
  const task = useStore((state) => state.server?.codexTasks?.find((entry) => entry.id === taskId))
  const turns = useStore((state) => state.codexTurns[taskId])
  const permissions = useStore((state) => state.codexPermissions[taskId])
  const initialModels = useStore((state) => state.server?.codexModels)
  const server = useStore((state) => state.server)
  const team = useStore((state) => state.server?.teams?.find((entry) => entry.leaderId === taskId || entry.children.some((child) => child.kind === 'codex' && child.taskId === taskId)))
  const teamPanel = useStore((state) => state.teamPanel)
  const subagentPanel = useStore((state) => state.subagentPanel)
  const sideOpen = useStore((state) => state.sideChatPanel)
  const dataOpen = useStore((state) => state.sessionDataPanel)
  const draftKey = `codex:${taskId}`
  const [text, setText] = useDraft(draftKey)
  const ime = useImeField()
  const [images, setImages] = useState<Attachment[]>([])
  const [busy, setBusy] = useState(false)
  const [presetOpen, setPresetOpen] = useState(() => !isNarrow())
  const [uploading, setUploading] = useState(0)
  const input = useRef<HTMLInputElement>(null)
  const { scroller, stick, showJump, onScroll } = useConversationScroll(taskId, Boolean(task), turns)
  useEffect(() => { void request('codex.models').catch(() => {}) }, [])
  const models = initialModels ?? []
  // Custom models Codex leads are chosen like a model, with their orchestrator's levels.
  const choices = [
    ...(server ? harnessCustoms(server, 'codex') : []).flatMap((entry) => {
      const lead = models.find((model) => model.id === entry.orchestrator)
      return (entry.ready || entry.value === task?.custom) && lead ? [{ ...lead, id: entry.value, name: entry.name, isDefault: false }] : []
    }),
    ...models,
  ]
  if (!task) return <div className="main-empty">タスクが見つかりません</div>
  const working = task.status === 'running'
  const teamChild = team?.children.find((entry) => entry.kind === 'codex' && entry.taskId === taskId)
  const owned = Boolean(task.team || team || task.ab)
  const stop = () => void (teamChild ? act('team.stopChild', { teamId: team!.id, childId: teamChild.id }) : act('codex.task.stop', { taskId }))
  // Nothing said yet: the field sits mid-screen, as in a new CL task.
  const fresh = Boolean(turns) && turns!.length === 0 && !working && !permissions?.length
  const update = async (patch: Partial<CodexTaskSummary>) => {
    const result = await act<{ task: CodexTaskSummary }>('codex.task.update', { taskId, ...patch })
    if (result) upsertCodexTask(result.task)
    return Boolean(result)
  }
  const send = async () => {
    const sentText = getDraft(draftKey), sentImages = images
    if (busy || uploading > 0 || (!sentText.trim() && !sentImages.length)) return
    noteImproveSend(taskId)
    setBusy(true)
    const child = team?.children.find((entry) => entry.kind === 'codex' && entry.taskId === taskId)
    const result = child
      ? await act('team.message', { teamId: team!.id, childId: child.id, text: sentText.trim(), images: sentImages.map(({ file, mimeType, name }) => ({ file, mimeType, name })) })
      : await act('codex.task.send', { taskId, text: sentText.trim(), images: sentImages.map(({ file, mimeType, name }) => ({ file, mimeType, name })) })
    setBusy(false)
    if (result) { if (getDraft(draftKey) === sentText) setText(''); setImages((current) => current === sentImages ? [] : current); stick.current = true }
  }
  const addFiles = async (files: File[]) => {
    if (teamChild) return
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
  return <div className={`thread-view terminal-view agent-view${fresh ? ' fresh' : ''}`}>
    <AgentTaskHeader mark="GP" title={task.title} workspace={task.workspace} team={team} leads={team?.leaderId === taskId}
      state={task.pendingApproval || permissions?.length ? 'approval' : working ? 'running' : task.status === 'error' ? 'error' : 'idle'}
      tools={<>
        {team && <TeamToggle team={team} />}
        <SubagentToggle threadId={taskId} />
        {!owned && <SideChatToggle kind="codex" id={taskId} />}
        <TaskPresetToggle source={{ kind: 'codex', id: taskId }} open={presetOpen} onToggle={() => setPresetOpen((open) => !open)} />
      </>}
      openTask={!task.team && !team && !task.ab ? { kind: 'codex', id: taskId } : undefined}
      onRename={teamChild || task.ab ? undefined : (title) => act('codex.task.update', { taskId, title })}
      onStop={working ? stop : undefined}
      onRemove={teamChild || task.ab ? undefined : () => void act('codex.task.remove', { taskId })} />
    <div className="thread-body"><div className="thread-main"><div className="terminal-chat">
      <div className="scroller" ref={scroller} onScroll={onScroll}><div className="column">
        {!turns && <div className="loading-turns"><Loader2 size={14} className="spin" /> 読み込み中…</div>}
        {turns?.map((turn) => <TurnView key={turn.id} turn={turn} workspace={task.workspace} />)}
        {permissions?.map((permission) => permission.kind === 'user-input'
          ? <CodexQuestionCard key={permission.requestId} taskId={taskId} permission={permission} />
          : <div className="approval-card" key={permission.requestId} role="alertdialog" aria-label="実行の承認">
          <div className="approval-head">{permission.title}</div>{permission.details && <pre className="approval-command">{permission.details}</pre>}
          <div className="approval-actions">{(['accept', 'decline', 'cancel'] as const).map((decision) => <button type="button" className={decision === 'accept' ? 'button primary' : 'button'} key={decision} onClick={async () => {
            const result = await act('codex.task.respond', { taskId, requestId: permission.requestId, decision })
            if (result) void loadCodexPermissions(taskId)
          }}>{decision === 'accept' ? '許可' : decision === 'decline' ? '拒否' : 'キャンセル'}</button>)}</div>
        </div>)}
      </div></div>
      {showJump && <button type="button" className="jump terminal-chat-jump" aria-label="最新へ移動" onClick={() => scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' })}><ArrowDown size={15} /></button>}
    </div><div className="dock terminal-dock"><div className="column"><div className="composer">
      {images.length > 0 && <div className="attachments">{images.map((image) => <div className="attachment" key={image.file}><img src={image.previewUrl} alt={image.name} /><button type="button" className="attachment-remove" aria-label="添付を外す" onClick={() => setImages((current) => current.filter((entry) => entry.file !== image.file))}><X size={12} /></button></div>)}</div>}
      <textarea {...ime.fieldProps} rows={2} value={text} aria-label="メッセージ" placeholder={working ? '追加指示を入力…' : 'Codex に送るメッセージ'} onChange={(event) => setText(event.target.value)} onPaste={(event) => { if (event.clipboardData.files.length) { event.preventDefault(); void addFiles([...event.clipboardData.files]) } }} onKeyDown={(event) => { if (event.key === 'Enter' && !event.shiftKey && !imeComposing(event) && !isTouch()) { event.preventDefault(); void send() } }} />
      <div className="composer-bar"><div className="composer-left">
        <button type="button" className="icon-button" aria-label="画像を添付" disabled={Boolean(teamChild)} onClick={() => input.current?.click()}><Paperclip size={16} /></button><input ref={input} type="file" accept="image/png,image/jpeg,image/gif,image/webp" multiple hidden onChange={(event) => { void addFiles([...event.target.files ?? []]); event.target.value = '' }} />
        <PromptPresets workspace={task.workspace} draftKey={draftKey} input={ime.fieldProps.ref} />
        {!task.ab && !teamChild && <SkillPicker source={{ kind: 'codex', taskId }} onSelect={(name) => {
          const element = ime.fieldProps.ref.current, current = getDraft(draftKey)
          const start = element?.selectionStart ?? current.length
          const next = insertSkill('codex', current, start, element?.selectionEnd ?? start, name)
          setText(next.text)
          requestAnimationFrame(() => { element?.focus(); element?.setSelectionRange(next.caret, next.caret) })
        }} />}
        <CodexModelPicker task={{ model: task.custom ?? task.model, effort: task.effort }} models={choices} disabled={working || owned}
          currentModelName={task.custom ? customModelOf(server?.settings, task.custom)?.name ?? UNUSABLE_CUSTOM_NAME : undefined}
          onChange={({ model, effort }) => update(model.startsWith('custom:') ? { custom: model, effort } : { model, effort })} />
        <CodexPermissionPicker value={task.permissionMode} disabled={working || owned} onChange={(permissionMode) => void update({ permissionMode })} />
      </div><div className="composer-right"><UsageRing usage={task.usage} />{working && !text && !images.length && uploading === 0
        ? <StopButton onStop={stop} />
        : <button type="button" className="send-button" title={working ? '追加指示を送信' : '送信'} aria-label={working ? '追加指示を送信' : '送信'} disabled={busy || uploading > 0 || (!text.trim() && !images.length)} onPointerDown={(event) => { event.preventDefault(); ime.confirm() }} onClick={() => void send()}><ArrowUp size={17} /></button>}</div></div>
    </div></div></div></div>{dataOpen ? <SessionDataPanel kind="codex" id={taskId} working={working} model={task.model} effort={task.effort} usage={task.usage} score={task.score} turns={turns} />
      : sideOpen && !owned ? <SideChatPanel kind="codex" id={taskId} workspace={task.workspace} /> : team && teamPanel ? <TeamPanel team={team} /> : subagentPanel && <SubagentPanel taskId={taskId} workspace={task.workspace} />}{presetOpen && <TaskPresetRuns source={{ kind: 'codex', id: taskId }} onClose={() => setPresetOpen(false)} />}</div>
  </div>
}
