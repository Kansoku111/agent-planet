import { useState } from 'react'
import { ArrowDown, Clock3, CornerDownRight, FolderOpen, Loader2, PanelLeftOpen, Send, Square, X } from 'lucide-react'
import { act, isTouch, setState, teamChildOf, useStore } from '../store'
import { getDraft, useDraft, useImeField, imeComposing } from '../drafts'
import { workspaceLabel } from '../util'
import { StateIcon, stateLabel, TeamPanel, TeamToggle } from './TeamPanel'
import { SideChatPanel, SideChatToggle } from './SideChat'
import { OpenInMenu } from './ThreadView'
import { TurnView } from './TurnView'
import { useConversationScroll } from './useConversationScroll'
import { WorkChip } from './WorkChip'

/**
 * A team's Claude child: Claude Code run headless (server/claude-runner.js),
 * shown as its turns. The user can watch it, write to it (the reply also goes
 * to the leader) and stop its turn. A message written while it works waits for
 * the turn to end, or is given to the turn at once ("割り込む"), as in a task.
 */
export function AgentView({ taskId }: { taskId: string }) {
  // The team itself, not a new { team, child } each time: useStore compares by identity.
  const team = useStore((state) => (state.server ? teamChildOf(state.server, taskId)?.team : undefined))
  const child = team?.children.find((entry) => entry.kind === 'agent' && entry.taskId === taskId)
  const turns = useStore((state) => state.agentTurns[taskId])
  const sidebarOpen = useStore((state) => state.sidebarOpen)
  const teamPanel = useStore((state) => state.teamPanel)
  const sideOpen = useStore((state) => state.sideChatPanel)
  const myPc = useStore((state) => state.server?.app.myPc)
  const names = useStore((state) => state.server?.settings.projectNames)
  const { scroller, stick, showJump, onScroll } = useConversationScroll(taskId, !!team && !!child, turns)
  const [text, setText] = useDraft(`agent:${taskId}`)
  const ime = useImeField()
  const [sending, setSending] = useState(false)

  if (!team || !child) return <div className="main-empty">この子は見つかりません</div>
  const working = child.state === 'running'
  // It has answered and only what it started in the background goes on: a message goes at once.
  const behind = working ? child.backgroundWork ?? [] : []
  const busy = working && !behind.length
  // Antigravity takes a message only as a turn of its own.
  const steerable = child.provider !== 'agy'
  const followups = child.followups ?? []
  const submit = async () => {
    // Read from the store: the IME's last text settles into it as the button is pressed.
    const body = getDraft(`agent:${taskId}`).trim()
    if (!body || sending) return
    setSending(true)
    const result = await act('team.message', { teamId: team.id, childId: child.id, text: body })
    setSending(false)
    if (result) {
      // What was typed while the message was on its way is the next one.
      if (getDraft(`agent:${taskId}`).trim() === body) setText('')
      stick.current = true
    }
  }

  return (
    <div className="thread-view terminal-view agent-view">
      <header className="main-header">
        <div className="header-left">
          {!sidebarOpen && (
            <button type="button" className="icon-button" aria-label="サイドバーを開く" title="サイドバーを開く (Ctrl+B)" onClick={() => setState({ sidebarOpen: true })}>
              <PanelLeftOpen size={16} />
            </button>
          )}
          <span className={`cl-mark${steerable ? '' : ' ag-mark'}`} aria-hidden="true">{steerable ? 'CL' : 'AG'}</span>
          <h1 className="thread-heading" title={child.title}>{child.name === child.title ? child.title : `${child.name}: ${child.title}`}</h1>
          <span className="header-chip" title={team.workspace}><FolderOpen size={13} />{workspaceLabel(team.workspace, myPc, names)}</span>
          <span className="header-chip" title={`${child.modelName}${child.effort ? ` · ${child.effort}` : ''}`}>{child.modelName}</span>
          <WorkChip className={`header-chip terminal-status ${busy ? 'running' : 'idle'}`} work={behind}>
            <StateIcon state={child.state} size={12} />
            {behind.length ? <><span className="wide-label">{stateLabel(child)}</span><span className="narrow-label">裏作業</span></> : stateLabel(child)}
          </WorkChip>
        </div>
        <div className="header-right">
          <TeamToggle team={team} />
          <SideChatToggle kind="team" id={team.id} />
          {working && (
            <button type="button" className="button ghost" title="この子の作業を止める（リーダーに伝わります）"
              onClick={() => void act('team.stopChild', { teamId: team.id, childId: child.id })}>
              <Square size={13} /> 止める
            </button>
          )}
          <OpenInMenu workspace={team.workspace} />
        </div>
      </header>
      <div className="thread-body">
        <div className="thread-main">
          <div className="terminal-chat">
            <div
              className="scroller"
              ref={scroller}
              onScroll={onScroll}
            >
              <div className="column">
                {!turns && <div className="loading-turns"><Loader2 size={14} className="spin" /> 読み込み中…</div>}
                {turns && turns.length === 0 && <div className="loading-turns">まだ作業の記録がありません</div>}
                {turns?.map((turn) => (
                  <TurnView key={turn.id} turn={turn} workspace={team.workspace} />
                ))}
              </div>
            </div>
            {showJump && (
              <button
                type="button"
                className="jump terminal-chat-jump"
                aria-label="最新へ移動"
                onClick={() => scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' })}
              >
                <ArrowDown size={15} />
              </button>
            )}
          </div>
          <div className="terminal-touch">
            {followups.length > 0 && (
              <div className="queued">
                {followups.map((followup) => (
                  <div key={followup.id} className="queued-item">
                    <Clock3 size={13} />
                    <span className="queued-text">{followup.text}</span>
                    <span className={followup.error ? 'queued-note form-error' : 'queued-note'}>{followup.error ?? (working ? '作業が終わったら送信' : '送信待ち')}</span>
                    {working && steerable && (
                      <button
                        type="button"
                        className="steer-button"
                        title="作業中のこの子に今すぐ送ります（次のステップで読みます）"
                        onClick={() => void act('team.steerFollowup', { teamId: team.id, childId: child.id, followupId: followup.id })}
                      >
                        <CornerDownRight size={13} />
                        割り込む
                      </button>
                    )}
                    <button type="button" className="icon-button small" aria-label="送信待ちを取り消す"
                      onClick={() => void act('team.dropFollowup', { teamId: team.id, childId: child.id, followupId: followup.id })}>
                      <X size={13} />
                    </button>
                  </div>
                ))}
              </div>
            )}
            <div className="terminal-input">
              <textarea
                {...ime.fieldProps}
                value={text}
                rows={1}
                placeholder={busy ? 'フォローアップを入力（作業が終わったら送信します）' : `子「${child.name}」に送るメッセージ（返事はリーダーにも届きます）`}
                aria-label={`子「${child.name}」に送るメッセージ`}
                onChange={(event) => setText(event.target.value)}
                onKeyDown={(event) => {
                  if (imeComposing(event)) return
                  if (event.key === 'Escape' && working) {
                    event.preventDefault()
                    void act('team.stopChild', { teamId: team.id, childId: child.id })
                    return
                  }
                  if (event.key !== 'Enter' || event.shiftKey || isTouch()) return
                  event.preventDefault()
                  void submit()
                }}
              />
              <button type="button" className="terminal-send" aria-label="送信" title={busy ? '送信待ちに追加' : '送信'} disabled={sending || !text.trim()}
                onPointerDown={(event) => {
                  event.preventDefault()
                  ime.confirm()
                }}
                onClick={() => void submit()}>
                <Send size={16} />
              </button>
            </div>
          </div>
        </div>
        {sideOpen ? <SideChatPanel key={`team:${team.id}`} kind="team" id={team.id} workspace={team.workspace} />
          : teamPanel && <TeamPanel team={team} />}
      </div>
    </div>
  )
}
