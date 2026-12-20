import { memo, useEffect, useLayoutEffect, useRef, useState, type ClipboardEvent, type DragEvent, type KeyboardEvent, type RefObject } from 'react'
import { ArrowUp, Clock3, CornerDownRight, Loader2, Paperclip, Square, X } from 'lucide-react'
import { act, isTouch, removeQueued, removeServerQueued, retryQueued, retryServerQueued, sendMessage, setState, startCustomTask, startThread, steerQueued, steerServerQueued, uploadAttachment, useStore } from '../store'
import type { Attachment, PermissionMode, ThreadSummary } from '../types'
import { UsageRing } from './UsageRing'
import { customModelOf, effortModel, isProviderFiltered, isRetiredModel, localUnavailable } from '../model-selection'
import { EffortPicker, ModelPicker, PermissionPicker } from './Pickers'
import { PtcToggle } from './PtcToggle'
import { AttachmentStrip } from './AttachmentStrip'
import { ChatGptLimitChip } from './ChatGptUsage'
import { insertSkill, SkillPicker } from './SkillPicker'
import { PromptPresets } from './PromptPresets'
import { composerDraftKey, getDraft, holdNewComposer, imeComposing, useDraft } from '../drafts'

export const Composer = memo(function Composer({ thread, autoFocus, inputRef }: {
  thread?: ThreadSummary
  autoFocus?: boolean
  inputRef?: RefObject<HTMLTextAreaElement | null>
}) {
  const key = composerDraftKey(thread?.id)
  const draft = useStore((state) => state.draft)
  const queued = useStore((state) => (thread ? state.queued[thread.id] : undefined)) ?? []
  // Follow-ups already handed to the server for this task (they outlive this window).
  const serverQueued = thread?.queued ?? []
  // Unsent text survives switching between threads.
  const [text, updateText] = useDraft(key)
  const [attachments, setAttachments] = useState<Attachment[]>([])
  const [uploading, setUploading] = useState(0)
  const [sending, setSending] = useState(false)
  const [dragging, setDragging] = useState(false)
  const ownInput = useRef<HTMLTextAreaElement>(null)
  const input = inputRef ?? ownInput
  const fileInput = useRef<HTMLInputElement>(null)

  // Keep the field reserved across the render that replaces an upload with its file.
  const inUse = attachments.length > 0 || uploading > 0 || sending
  useLayoutEffect(() => {
    if (inUse) return holdNewComposer(key)
  }, [key, inUse])

  useEffect(() => {
    setAttachments([])
    // On a phone, focusing would pop the keyboard over the page.
    if (autoFocus && !isTouch()) input.current?.focus()
  }, [key, autoFocus])

  useEffect(() => {
    const element = input.current
    if (!element) return
    element.style.height = 'auto'
    element.style.height = `${Math.min(element.scrollHeight, window.innerHeight * 0.4)}px`
  }, [text])

  const running = thread?.status === 'running'
  const settings = useStore((state) => state.server?.settings)
  const model = thread ? thread.model : settings && isProviderFiltered({ settings }, draft.model) ? null : draft.model
  const effort = thread ? thread.effort : draft.effort
  const permissionMode = thread ? thread.permissionMode : draft.permissionMode
  const toolMode = (thread ? thread.toolMode : draft.toolMode) ?? 'native'
  const ptc = useStore((state) => state.server?.app.ptc)
  // A custom model runs its turns on its orchestrator, whose limits apply.
  const routed = effortModel(settings, model)
  // A team's tasks run as the team decides, and a preset's worker as its start screen chose.
  const ptcSwitchable = !thread?.team && !thread?.preset
  // A retired model (OpenScale) is never sent: the user picks a model first.
  const offline = useStore((state) => state.server && localUnavailable(state.server, model))
  const canSend = !offline && (text.trim().length > 0 || attachments.length > 0) && uploading === 0 && !sending && Boolean(model) && !isRetiredModel(model)

  const addFiles = async (files: File[]) => {
    for (const file of files) {
      const finishUpload = holdNewComposer(key)
      setUploading((count) => count + 1)
      try {
        const saved = await uploadAttachment(file)
        if (saved) setAttachments((list) => [...list, saved])
      } finally {
        setUploading((count) => count - 1)
        finishUpload?.()
      }
    }
  }

  const submit = async () => {
    if (!canSend) return
    const sentText = text
    const sentAttachments = attachments
    const finishSend = holdNewComposer(key)
    setSending(true)
    try {
      const ok = thread
        ? await sendMessage(thread.id, text.trim(), attachments)
        : await startThread(text.trim(), attachments)
      if (!ok) return
      // What was typed or attached while the message was on its way is the next one.
      if (getDraft(key) === sentText) updateText('')
      setAttachments((list) => (list === sentAttachments ? [] : list))
      // A phone puts the keyboard away so the answer has the screen.
      if (isTouch()) input.current?.blur()
      else input.current?.focus()
    } finally {
      setSending(false)
      finishSend?.()
    }
  }

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    // Never send while an IME is composing (Japanese input confirms with Enter).
    if (imeComposing(event)) return
    // A touch keyboard's Enter makes a new line; the send button sends.
    if (event.key === 'Enter' && !event.shiftKey && !isTouch()) {
      event.preventDefault()
      void submit()
    } else if (event.key === 'Escape' && running && thread) {
      event.preventDefault()
      void act('thread.cancel', { threadId: thread.id })
    }
  }

  const onPaste = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    const files = [...event.clipboardData.files]
    if (files.length) {
      event.preventDefault()
      void addFiles(files)
    }
  }

  const onDrop = (event: DragEvent) => {
    event.preventDefault()
    setDragging(false)
    void addFiles([...event.dataTransfer.files])
  }

  const setModel = (value: string) => thread
    ? void act('thread.update', { threadId: thread.id, model: value })
    : setState((state) => ({ draft: { ...state.draft, model: value, effort: customModelOf(state.server?.settings, value)?.orchestratorEffort || state.draft.effort } }))
  const setEffort = (value: string) => thread
    ? void act('thread.update', { threadId: thread.id, effort: value })
    : setState((state) => ({ draft: { ...state.draft, effort: value } }))
  const setMode = (value: PermissionMode) => thread
    ? void act('thread.update', { threadId: thread.id, permissionMode: value })
    : setState((state) => ({ draft: { ...state.draft, permissionMode: value } }))

  return (
    <div
      className={`composer ${dragging ? 'dragging' : ''}`}
      onDragOver={(event) => {
        if ([...event.dataTransfer.types].includes('Files')) {
          event.preventDefault()
          setDragging(true)
        }
      }}
      onDragLeave={() => setDragging(false)}
      onDrop={onDrop}
    >
      {(serverQueued.length > 0 || queued.length > 0) && (
        <div className="queued">
          {serverQueued.map((message) => (
            <div key={message.id} className="queued-item">
              <Clock3 size={13} />
              <span className="queued-text">{message.text || `添付 ${message.images.length} 件`}</span>
              <span className="queued-note" title={message.error}>
                {message.error ? '送信できませんでした' : '作業が終わったら送信'}
              </span>
              {message.error && (
                <button type="button" className="steer-button" title={message.error} onClick={() => void retryServerQueued(thread!.id, message.id)}>
                  再試行
                </button>
              )}
              {thread?.status === 'running' && !message.error && (
                <button
                  type="button"
                  className="steer-button"
                  title="作業中のエージェントに今すぐ送ります（次のステップで読みます）"
                  onClick={() => void steerServerQueued(thread.id, message.id)}
                >
                  <CornerDownRight size={13} />
                  割り込む
                </button>
              )}
              <button type="button" className="icon-button small" aria-label="送信待ちを取り消す" onClick={() => void removeServerQueued(thread!.id, message.id)}>
                <X size={13} />
              </button>
            </div>
          ))}
          {queued.map((message, index) => (
            <div key={message.id} className="queued-item">
              <Clock3 size={13} />
              {message.plan && <span className="badge">Plan</span>}
              <span className="queued-text">{message.text || `添付 ${message.images.length} 件`}</span>
              <span className="queued-note" title={message.error}>
                {message.phase === 'sending' ? '受領確認待ち' : message.phase === 'uncertain' ? '送信結果不明・自動再送しません' : message.phase === 'failed' ? '送信を保留中' : thread?.status === 'error' ? 'エラーで保留中' : '作業が終わったら送信'}
              </span>
              {message.phase !== 'queued' && (
                <button type="button" className="steer-button" onClick={() => void retryQueued(thread!.id, index)}>
                  {message.phase === 'failed' ? '再試行' : '受領を確認'}
                </button>
              )}
              {thread?.status === 'error' && index === 0 && message.phase === 'queued' && (
                <button type="button" className="steer-button" onClick={() => void retryQueued(thread.id, index)}>今すぐ送信</button>
              )}
              {thread?.status === 'running' && message.phase === 'queued' && (
                <button
                  type="button"
                  className="steer-button"
                  title="作業中のエージェントに今すぐ送ります（次のステップで読みます）"
                  onClick={() => void steerQueued(thread.id, index)}
                >
                  <CornerDownRight size={13} />
                  割り込む
                </button>
              )}
              <button type="button" className="icon-button small" disabled={message.phase === 'sending'} aria-label={message.phase === 'uncertain' ? '一覧から外す（送信は取り消せません）' : '送信待ちを取り消す'} onClick={() => removeQueued(thread!.id, index)}>
                <X size={13} />
              </button>
            </div>
          ))}
        </div>
      )}
      <AttachmentStrip attachments={attachments} uploading={uploading} onRemove={(file) => setAttachments((list) => list.filter((entry) => entry.file !== file))} />
      <textarea
        ref={input}
        rows={1}
        value={text}
        placeholder={running ? 'フォローアップを入力（作業が終わったら送信します）' : thread ? '返信を入力…' : 'エージェントに依頼する内容を入力…'}
        onChange={(event) => updateText(event.target.value)}
        onKeyDown={onKeyDown}
        onPaste={onPaste}
        aria-label="メッセージ"
      />
      <div className="composer-bar">
        <div className="composer-left">
          <button type="button" className="icon-button" title="ファイルを添付" aria-label="ファイルを添付" onClick={() => fileInput.current?.click()}>
            <Paperclip size={16} />
          </button>
          <input
            ref={fileInput}
            type="file"
            multiple
            hidden
            onChange={(event) => {
              void addFiles([...(event.target.files ?? [])])
              event.target.value = ''
            }}
          />
          {thread && <PromptPresets workspace={thread.workspace} draftKey={key} input={input} />}
          {(thread?.workspace ?? draft.workspace) && !thread?.ab && (
            <SkillPicker source={{ kind: 'rpi', workspace: (thread?.workspace ?? draft.workspace)!, threadId: thread?.id }} onSelect={(name) => {
              const element = input.current
              const start = element?.selectionStart ?? text.length
              const next = insertSkill('rpi', text, start, element?.selectionEnd ?? start, name)
              updateText(next.text)
              requestAnimationFrame(() => {
                element?.focus()
                element?.setSelectionRange(next.caret, next.caret)
              })
            }} />
          )}
          <ModelPicker custom value={model} onChange={setModel} onHarness={thread ? undefined : startCustomTask} />
          <EffortPicker model={model} value={effort} onChange={setEffort} />
          <PermissionPicker value={permissionMode} onChange={setMode} existing={Boolean(thread?.sessionId)} disabled={running} />
          {ptcSwitchable && (
            <PtcToggle
              mode={toolMode}
              disabled={running || sending}
              unavailable={ptc && !ptc.available ? (ptc.reason ?? 'Node.js が見つかりません') : undefined}
              onChange={async (value) => {
                // Saved at the switch itself, so it holds even if nothing is sent. The next new
                // task starts with the latest choice, whichever composer made it.
                const saved = thread
                  ? await act('thread.update', { threadId: thread.id, toolMode: value })
                  : await act('settings.update', { patch: { defaultToolMode: value } })
                if (!thread || saved) setState((state) => ({ draft: { ...state.draft, toolMode: value } }))
              }}
            />
          )}
        </div>
        <div className="composer-right">
          {routed?.includes('"openai-codex"') && <ChatGptLimitChip />}
          <UsageRing usage={thread?.usage} />
          {running && !canSend
            ? (
              <button type="button" className="send-button stop" title="停止 (Esc)" aria-label="停止" onClick={() => void act('thread.cancel', { threadId: thread!.id })}>
                <Square size={12} fill="currentColor" />
              </button>
            )
            : (
              <button type="button" className="send-button" title={running ? '送信待ちに追加' : '送信 (Enter)'} aria-label="送信" disabled={!canSend} onClick={() => void submit()}>
                {sending ? <Loader2 size={16} className="spin" /> : <ArrowUp size={17} />}
              </button>
            )}
        </div>
      </div>
      {dragging && <div className="drop-hint">ドロップしてファイルを添付</div>}
    </div>
  )
})
