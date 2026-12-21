import { memo, useEffect, useState } from 'react'
import { ArrowDown, ArrowUp, MessageCircle, RotateCcw, Square, X } from 'lucide-react'
import { act, isTouch, loadSideChat, onReload, pickSideChatModel, setSideChatPanel, sideChatPickSent, useStore } from '../store'
import type { SideChatChoice, SideChatKind } from '../types'
import { getDraft, useDraft, useImeField, imeComposing } from '../drafts'
import { TurnView } from './TurnView'
import { isProviderFiltered, localUnavailable } from '../model-selection'
import { EffortPicker, ModelPicker } from './Pickers'
import { CodexModelPicker } from './CodexModelPicker'
import { AgyModelPicker } from './AgyModelPicker'
import { ClaudeModelPicker } from './TerminalPickers'
import { ClaudeAuthConsent } from './ClaudeAuthConsent'
import type { AuthConsentState } from '../team-auth-consent'
import { useConversationScroll } from './useConversationScroll'

/** Opens or closes the side chat beside an ordinary task or an agent team. */
export function SideChatToggle({ kind, id }: { kind: SideChatKind; id: string }) {
  const open = useStore((state) => state.sideChatPanel)
  const running = useStore((state) => Boolean(state.sideChats[`${kind}:${id}`]?.chat?.running))
  // A reconnect drops every side chat that was loaded. Read here, not by the panel: this
  // button stays while the panel is closed, and its dot needs the side chat too.
  useEffect(() => onReload(() => void loadSideChat(kind, id)), [kind, id])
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

/** The side chat's model and level, with its task's kind of picker. A pick applies from the next question. */
function SideChatModel({ kind, shown, onPick }: { kind: SideChatKind; shown: SideChatChoice; onPick: (choice: SideChatChoice) => void }) {
  const codexModels = useStore((state) => state.server?.codexModels)
  if (kind === 'codex') {
    return <CodexModelPicker task={shown} models={codexModels ?? []} disabled={false} onChange={async (choice) => { onPick(choice); return true }} />
  }
  if (kind === 'agy') {
    return <AgyModelPicker value={shown.model} disabled={false} onChange={(model) => onPick({ model, effort: null })} />
  }
  if (kind === 'terminal') {
    return <ClaudeModelPicker model={shown.model} effort={shown.effort} portal note="両方を選ぶか、外側を押すと反映します。"
      onChange={(patch) => onPick({ ...shown, ...patch })} />
  }
  return <>
    <ModelPicker portal value={shown.model} onChange={(model) => onPick({ ...shown, model })} />
    {shown.model && <EffortPicker portal model={shown.model} value={shown.effort ?? ''} onChange={(effort) => onPick({ ...shown, effort })} />}
  </>
}

/** A side chat on this app's own agent: an ordinary task's, or a team's (always this agent). */
const rpiSideChat = (kind: SideChatKind) => kind === 'thread' || kind === 'team'

/** A read-only chat about the task or team beside it: it sees what the task or team is doing now. */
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
  useEffect(() => { void loadSideChat(kind, id) }, [kind, id])
  const own = useStore((state) => {
    // A team side chat runs on this app's own agent: its leader's choice when that is an
    // ordinary task, otherwise the default for a new ordinary task. The server uses the same
    // fallback when a question comes without a choice.
    if (kind === 'team') {
      const server = state.server
      if (!server) return undefined
      const team = server.teams?.find((entry) => entry.id === id)
      if (!team) return undefined
      const leader = team.leaderKind === 'thread' ? server.threads.find((entry) => entry.id === team.leaderId) : undefined
      return {
        model: leader?.model ?? server.settings.defaultModel ?? null,
        effort: leader?.effort || server.settings.defaultEffort || null,
      }
    }
    return (kind === 'thread' ? state.server?.threads : kind === 'codex' ? state.server?.codexTasks : kind === 'agy' ? state.server?.agyTasks : state.server?.terminals)
      ?.find((task) => task.id === id)
  })
  const pick = useStore((state) => state.sideChatPicks[key])
  const remembered = useStore((state) => state.server?.settings.sideChatChoices?.[kind])
  // What the next question takes with it: a pick not sent yet, or, with no side chat (before the
  // first question, or after a reset), the last pick on this kind of task, in any task or window.
  // A side chat that exists keeps its own otherwise, which another window may have changed since.
  const fresh = Boolean(entry && !entry.chat)
  const carried = pick?.pending ? pick.choice : fresh ? (remembered ?? pick?.choice) : undefined
  const current: SideChatChoice = carried ?? entry?.chat ?? { model: own?.model ?? null, effort: own && 'effort' in own ? own.effort ?? null : null }
  // A fresh chat should not silently use a provider the user hid, or switch to another one.
  const filtered = useStore((state) => rpiSideChat(kind) && (fresh || pick?.pending) && state.server && isProviderFiltered(state.server, current.model))
  const shown = filtered ? { model: null, effort: null } : current
  const offline = useStore((state) => state.server && localUnavailable(state.server, current.model))
  const ready = !offline && (!claude || auth.ready) && (!rpiSideChat(kind) || Boolean(entry)) && !filtered
  const turns = entry?.turns ?? []
  const { scroller, stick, showJump, onScroll } = useConversationScroll(draftKey, Boolean(entry), turns)
  const running = Boolean(entry?.chat?.running) || turns.at(-1)?.status === 'running'
  const send = async () => {
    const sent = getDraft(draftKey)
    if (busy || running || !ready || !sent.trim()) return
    setBusy(true)
    if (claude && auth.confirmation) {
      const confirmed = await act('claude.confirmAuth', { workspace, confirmation: auth.confirmation })
      // A confirmation answers one inspection: look again either way.
      setAuthRevision((value) => value + 1)
      if (!confirmed) { setBusy(false); return }
    }
    const choice = carried && { model: carried.model, effort: carried.effort }
    const result = await act('sideChat.send', { kind, taskId: id, text: sent.trim(), ...(choice && { choice }) })
    setBusy(false)
    if (!result) {
      // The sign-in may have changed since it was checked.
      if (claude && !auth.confirmation) setAuthRevision((value) => value + 1)
      return
    }
    if (pick?.pending) sideChatPickSent(key, pick)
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
          <textarea {...ime.fieldProps} rows={2} value={text} aria-label="サイドチャットへのメッセージ" placeholder={kind === 'team' ? 'このチームについて質問…' : 'このタスクについて質問…'}
            onChange={(event) => setText(event.target.value)}
            onKeyDown={(event) => {
              if (imeComposing(event)) return
              if (event.key === 'Enter' && !event.shiftKey && !isTouch()) { event.preventDefault(); void send() }
            }} />
          <div className="composer-bar">
            <div className="composer-left">
              {/* Not before it is loaded: it would name the task's model for a side chat on another. */}
              {entry && <SideChatModel key={key} kind={kind} shown={shown} onPick={(choice) => pickSideChatModel(kind, key, choice)} />}
            </div>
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
