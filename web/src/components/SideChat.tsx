import { memo, useEffect, useState } from 'react'
import { ArrowDown, ArrowUp, MessageCircle, RotateCcw, Square, X } from 'lucide-react'
import { act, isTouch, loadSideChat, setSideChatPanel, useStore } from '../store'
import type { SideChatKind } from '../types'
import { getDraft, useDraft, useImeField } from '../drafts'
import { TurnView } from './TurnView'
import { ClaudeAuthConsent } from './ClaudeAuthConsent'
import type { AuthConsentState } from '../team-auth-consent'
import { useConversationScroll } from './useConversationScroll'

/** Opens or closes the side chat beside an ordinary task. */
export function SideChatToggle({ kind, id }: { kind: SideChatKind; id: string }) {
  const open = useStore((state) => state.sideChatPanel)
  const running = useStore((state) => Boolean(state.sideChats[`${kind}:${id}`]?.chat?.running))
  return (
    <button
      type="button"
      className={`button ghost subagent-toggle ${open ? 'active' : ''}`}
      aria-pressed={open}
      aria-label="サイドチャット"
      title="サイドチャット"
      onClick={() => setSideChatPanel(!open)}
    >
      <MessageCircle size={14} />
      {running && <span className="subagent-dot" aria-hidden="true" />}
    </button>
  )
}

/** A read-only chat about the task beside it: it sees the task's conversation and what it is doing now. */
export const SideChatPanel = memo(function SideChatPanel({ kind, id, workspace }: { kind: SideChatKind; id: string; workspace: string }) {
  const key = `${kind}:${id}`
  const entry = useStore((state) => state.sideChats[key])
  const draftKey = `side:${key}`
  const [text, setText] = useDraft(draftKey)
  const ime = useImeField()
  const [busy, setBusy] = useState(false)
  // A CL side chat runs Claude Code without its terminal: the user agrees to how that is paid first.
  const claude = kind === 'terminal'
  const [auth, setAuth] = useState<AuthConsentState>({ ready: false })
  const [authRevision, setAuthRevision] = useState(0)
  const ready = !claude || auth.ready
  useEffect(() => { void loadSideChat(kind, id) }, [kind, id])
  const turns = entry?.turns ?? []
  const { scroller, stick, showJump, onScroll } = useConversationScroll(draftKey, Boolean(entry), turns)
  const running = Boolean(entry?.chat?.running) || turns.at(-1)?.status === 'running'
  const send = async () => {
    const sent = getDraft(draftKey)
    if (busy || running || !ready || !sent.trim()) return
    setBusy(true)
    if (claude && auth.confirmation) {
      const confirmed = await act('fallback.confirmClaude', { workspace, confirmation: auth.confirmation })
      // A confirmation answers one inspection: look again either way.
      setAuthRevision((value) => value + 1)
      if (!confirmed) { setBusy(false); return }
    }
    const result = await act('sideChat.send', { kind, taskId: id, text: sent.trim() })
    setBusy(false)
    if (!result) {
      // The sign-in may have changed since it was checked.
      if (claude && !auth.confirmation) setAuthRevision((value) => value + 1)
      return
    }
    if (getDraft(draftKey) === sent) setText('')
    stick.current = true
    // The first question creates the side chat; its turns arrive as events from then on.
    if (!entry?.chat) void loadSideChat(kind, id)
  }
  return (
    <>
      <div className="subagent-backdrop" aria-hidden="true" onClick={() => setSideChatPanel(false)} />
      <aside className="subagent-panel side-chat-panel" aria-label="サイドチャット">
        <div className="subagent-panel-head">
          <MessageCircle size={15} />
          <span className="subagent-panel-title">サイドチャット</span>
          {entry?.chat && (
            <button type="button" className="icon-button small" aria-label="新しく始める" title="新しく始める" disabled={running || busy}
              onClick={() => void act('sideChat.reset', { kind, taskId: id })}>
              <RotateCcw size={14} />
            </button>
          )}
          <button type="button" className="icon-button small" aria-label="パネルを閉じる" title="パネルを閉じる" onClick={() => setSideChatPanel(false)}>
            <X size={15} />
          </button>
        </div>
        {claude && (
          <div className="side-chat-consent">
            <ClaudeAuthConsent key={authRevision} workspace={workspace} sideChat onChange={setAuth} />
          </div>
        )}
        <div className="side-chat-turns" ref={scroller} onScroll={onScroll}>
          <div>
            {turns.map((turn) => (
              <TurnView key={turn.id} turn={turn} workspace={workspace} />
            ))}
          </div>
        </div>
        {showJump && (
          <button type="button" className="jump side-chat-jump" aria-label="最新へ移動"
            onClick={() => scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' })}>
            <ArrowDown size={15} />
          </button>
        )}
        <div className="composer side-chat-composer">
          <textarea {...ime.fieldProps} rows={2} value={text} aria-label="サイドチャットへのメッセージ" placeholder="このタスクについて質問…"
            onChange={(event) => setText(event.target.value)}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing || event.keyCode === 229) return
              if (event.key === 'Enter' && !event.shiftKey && !isTouch()) { event.preventDefault(); void send() }
            }} />
          <div className="composer-bar">
            <div className="composer-left" />
            <div className="composer-right">
              {running
                ? <button type="button" className="send-button stop" aria-label="停止" title="停止" onClick={() => void act('sideChat.stop', { kind, taskId: id })}><Square size={13} fill="currentColor" /></button>
                : <button type="button" className="send-button" aria-label="送信" title="送信" disabled={busy || !ready || !text.trim()}
                  onPointerDown={(event) => { event.preventDefault(); ime.confirm() }} onClick={() => void send()}><ArrowUp size={17} /></button>}
            </div>
          </div>
        </div>
      </aside>
    </>
  )
})
