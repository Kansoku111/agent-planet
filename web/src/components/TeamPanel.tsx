import { Fragment, memo, useState } from 'react'
import {
  CheckCircle2, ChevronRight, CircleDot, CircleSlash, Crown, Gauge, Loader2, MessageCircleQuestion, Network, PanelRight, RefreshCw, ShieldAlert, SlidersHorizontal, Square, Trash2, Users, X, XCircle,
} from 'lucide-react'
import { act, navigate, openTeamChild, setTeamPanel, useStore } from '../store'
import type { AgyTaskSummary, AppState, CodexTaskSummary, TeamChild, TeamChildState, TeamSummary, TerminalSummary, ThreadSummary } from '../types'
import { effortLabel, parseModel, relativeTime, resetLabel } from '../util'
import { ChatGptLimits } from './ChatGptUsage'
import { ConfirmDialog, Modal } from './Modal'
import { TeamConfigDialog } from './TeamSettings'
import { claudeModelName } from './TerminalPickers'
import { PtcToggle, ptcUnavailable } from './PtcToggle'

const STATE_LABEL: Record<TeamChildState, string> = {
  running: '作業中',
  approval: '承認待ち',
  idle: '待機中',
  closed: '完了',
  error: 'エラー',
  stopped: '停止中',
  removed: '削除済み',
  resuming: '再開待ち',
}
// openscale: removed; kept so a child of an older team still shows its provider in the panel.
const PROVIDER_LABEL = { gpt: 'GPT', codex: 'Codex', claude: 'Claude', claudeApi: 'Claude API', deepseek: 'DeepSeek', opencodeGo: 'OpenCode Go', openscale: 'OpenScale（廃止）', commandCode: 'Command Code', commandCodeClaude: 'Command Code（Claude）', local: 'ローカル', agy: 'Antigravity', custom: 'カスタム' }

const isActive = (child: TeamChild) => ['running', 'approval'].includes(child.state)
/** What 全停止 stops: work under way, and work about to go on by itself. */
const isStoppable = (child: TeamChild) => isActive(child) || child.state === 'resuming'

/** An idle child whose last turn ended in a report is waiting for the leader's audit. */
export function stateLabel(child: TeamChild) {
  if (child.state === 'running' && child.backgroundWork?.length) return `裏で作業中（${child.backgroundWork.length}）`
  if (child.state === 'idle' && child.lastReport?.kind === 'report') return '報告済み'
  return STATE_LABEL[child.state]
}

export function StateIcon({ state, size = 14 }: { state: TeamChildState; size?: number }) {
  if (state === 'running') return <Loader2 size={size} className="spin" />
  if (state === 'approval') return <ShieldAlert size={size} />
  if (state === 'resuming') return <RefreshCw size={size} />
  if (state === 'closed') return <CheckCircle2 size={size} />
  if (state === 'error') return <XCircle size={size} />
  if (state === 'idle') return <CircleDot size={size} />
  return <CircleSlash size={size} />
}

/** The leader's state in the same words as a child's. */
function leaderState(leader: TerminalSummary | ThreadSummary | CodexTaskSummary | AgyTaskSummary | undefined): TeamChildState {
  if (!leader) return 'stopped'
  if ('activity' in leader) {
    if (leader.state !== 'running') return 'stopped'
    if (leader.activity === 'approval') return 'approval'
    return leader.activity === 'running' ? 'running' : 'idle'
  }
  if (leader.pendingApproval) return 'approval'
  if (leader.status === 'running' || ('state' in leader && leader.state === 'running')) return 'running'
  return leader.status === 'error' ? 'error' : 'idle'
}

/** A team's leader task: Claude Code, an Rpi task, a Codex task or an AGY task. */
function useLeader(team: TeamSummary | undefined) {
  return useStore((state) => (!team ? undefined
    : team.leaderKind === 'thread'
      ? state.server?.threads.find((entry) => entry.id === team.leaderId)
      : team.leaderKind === 'codex'
        ? state.server?.codexTasks?.find((entry) => entry.id === team.leaderId)
        : team.leaderKind === 'agy'
          ? state.server?.agyTasks?.find((entry) => entry.id === team.leaderId)
        : state.server?.terminals.find((entry) => entry.id === team.leaderId)))
}

/** The leader as the diagram shows it: its model and what runs it. */
function leaderModel(server: AppState | null, leader: TerminalSummary | ThreadSummary | CodexTaskSummary | AgyTaskSummary | undefined, kind: TeamSummary['leaderKind']) {
  if (!leader) return ''
  if ('activity' in leader) return claudeModelName(server, leader.model ?? leader.modelInUse) ?? 'Claude Code の既定'
  if (kind === 'agy') return server?.agyModels?.find((model) => model.id === leader.model)?.name ?? leader.model ?? 'AGY の既定'
  // A Codex task stores the bare model id, not a catalog value.
  if (kind === 'codex') return server?.catalog.models.find((model) => model.provider === 'codex' && model.id === leader.model)?.name ?? leader.model ?? 'Codex の既定'
  return server?.catalog.models.find((model) => model.value === leader.model)?.name ?? parseModel(leader.model)?.id ?? 'モデル未設定'
}

/** The view a team's leader opens in. */
const leaderRoute = (team: TeamSummary) => ({ view: team.leaderKind === 'terminal' ? 'terminal' as const : team.leaderKind, id: team.leaderId })

export function useTeam(teamId: string | null | undefined) {
  return useStore((state) => (teamId ? state.server?.teams?.find((team) => team.id === teamId) : undefined))
}

/** The team a Claude Code task leads, if any. */
export function useLedTeam(terminalId: string) {
  return useStore((state) => state.server?.teams?.find((team) => team.leaderId === terminalId))
}

/** Whether a team needs the user: an approval nobody decided yet, or a question from the leader. */
export const teamNeedsUser = (team: TeamSummary | undefined) => Boolean(team && (team.approvals.length || team.asks.length || team.delivery === 'failed' || team.leaderFallbackError))

/** Shows or hides the team panel from either the leader or a child. */
export function TeamToggle({ team }: { team: TeamSummary | undefined }) {
  const open = useStore((state) => state.teamPanel)
  if (!team) return null
  const running = team.children.filter(isActive).length
  return (
    <button
      type="button"
      className={`button ghost subagent-toggle team-toggle ${open ? 'active' : ''}`}
      aria-pressed={open}
      aria-label={open ? 'チームのパネルを閉じる' : 'チームのパネルを開く'}
      title={open ? 'チームのパネルを閉じる' : 'チームのパネルを開く'}
      onClick={() => setTeamPanel(!open)}
    >
      <PanelRight size={16} />
      <span className="team-toggle-label">チーム</span>
      <span className="team-toggle-count">{running > 0 ? `${running} 作業中` : team.children.length}</span>
      {running > 0 && <span className="subagent-dot" aria-hidden="true" />}
      {teamNeedsUser(team) && <span className="team-attention" aria-label="確認が必要です" />}
    </button>
  )
}

function Notices({ team }: { team: TeamSummary }) {
  const nameOf = (childId: string | null) => team.children.find((child) => child.id === childId)?.name
  const waiting = team.queue.length
  return (
    <>
      {team.asks.map((ask) => (
        <div key={ask.id} className="team-notice ask" role="status">
          <MessageCircleQuestion size={15} />
          <div className="team-notice-body">
            <strong>リーダーからの確認{nameOf(ask.childId) ? `（子「${nameOf(ask.childId)}」について）` : ''}</strong>
            <p>{ask.text}</p>
            <p className="muted">この会話でリーダーに答えてください。</p>
          </div>
          <button type="button" className="icon-button small" title="対応済みにする" aria-label="対応済みにする"
            onClick={() => void act('team.dismissAsk', { teamId: team.id, askId: ask.id })}>
            <X size={14} />
          </button>
        </div>
      ))}
      {team.approvals.map((approval) => (
        <div key={approval.id} className="team-notice approval" role="status">
          <ShieldAlert size={15} />
          <div className="team-notice-body">
            <strong>子「{nameOf(approval.childId) ?? '?'}」が承認待ち</strong>
            <p className="team-notice-tool">{approval.tool}</p>
            <p className="muted">リーダーが判断します。ここで代わりに決めることもできます。</p>
            <div className="team-notice-actions">
              <button type="button" className="button primary"
                onClick={() => void act('team.approve', { teamId: team.id, approvalId: approval.id, allow: true })}>許可</button>
              <button type="button" className="button"
                onClick={() => void act('team.approve', { teamId: team.id, approvalId: approval.id, allow: false })}>拒否</button>
            </div>
          </div>
        </div>
      ))}
      {team.delivery === 'failed' && (
        <div className="team-notice error" role="status">
          <XCircle size={15} />
          <div className="team-notice-body">
            <strong>報告をリーダーに渡せませんでした</strong>
            <p className="muted">
              {team.leaderKind === 'terminal' ? '2 分待っても Claude Code が受け付けませんでした。入力欄に残っていれば、Enter で送ると続きの報告も届きます。'
                : 'リーダーのタスクが受け付けませんでした。'}
              {waiting ? `報告 ${waiting} 件が待っています。` : ''}
            </p>
            <div className="team-notice-actions">
              <button type="button" className="button" onClick={() => void act('team.deliver', { teamId: team.id })}><RefreshCw size={13} /> もう一度渡す</button>
            </div>
          </div>
        </div>
      )}
      {team.delivery === 'leader-stopped' && (
        <div className="team-notice" role="status">
          <CircleSlash size={15} />
          <div className="team-notice-body">
            <strong>リーダーが終了しています</strong>
            <p className="muted">会話を再開すると、待っている報告 {waiting} 件を順に届けます。</p>
          </div>
        </div>
      )}
      {(team.delivery === 'waiting' || team.delivery === 'delivering') && waiting > 0 && (
        <p className="team-queue-note">
          {team.delivery === 'delivering' ? '報告をリーダーに渡しています…' : `報告 ${waiting} 件が、リーダーの手が空くのを待っています。`}
        </p>
      )}
    </>
  )
}

function ChildCard({ child, selected }: { child: TeamChild; selected: boolean }) {
  const quiet = !isActive(child)
  const opens = Boolean(child.taskId) && child.state !== 'removed'
  return (
    <button
      type="button"
      className={`subagent-card team-card state-${child.state} ${quiet ? 'quiet' : ''}`}
      aria-current={selected ? 'page' : undefined}
      onClick={() => openTeamChild(child)}
      disabled={!opens}
      title={opens ? `${child.name} の作業を開く` : undefined}
    >
      <div className="subagent-card-head">
        <span className="team-card-status" title={stateLabel(child)}><StateIcon state={child.state} /></span>
        <span className="team-card-name">{child.name}</span>
        {child.tag && <span className="team-tag">{child.tag}</span>}
        <span className={`team-provider ${child.provider}`}>{PROVIDER_LABEL[child.provider]}</span>
        <span className="subagent-time">{stateLabel(child)}</span>
      </div>
      <div className="subagent-card-title">{child.title}</div>
      <div className="subagent-card-activity">
        {child.modelName}{child.effort ? `・${effortLabel(child.effort)}` : ''}
        {child.pending > 0 && ` · 指示 ${child.pending} 件が待機中`}
      </div>
      {opens && <ChevronRight size={14} className="subagent-card-chev" />}
    </button>
  )
}

/**
 * The Claude subscription's limits as the team's last Claude run reported them.
 * Nothing refreshes them on its own: they update whenever a team's Claude works.
 */
function ClaudeLimitsCard() {
  const limits = useStore((state) => state.server?.claudeLimits ?? null)
  const now = Date.now()
  if (!limits || limits.windows.length === 0) {
    return (
      <div className="limits team-limits">
        <div className="limits-head"><span>Claude サブスクリプションの利用上限</span></div>
        <p className="fine-print">まだ取得していません。Claude Code が上限情報を出力すると表示されます。API・クラウドの料金や残高ではありません。</p>
      </div>
    )
  }
  return (
    <div className="limits team-limits">
      <div className="limits-head"><span>Claude サブスクリプションの利用上限</span></div>
      {limits.windows.map((window) => {
        const reset = window.resetAt !== null && window.resetAt <= now
        const left = Math.max(0, 100 - Math.round(window.usedPercent))
        return (
          <div key={window.seconds} className="limit-row">
            <div className="limit-label">
              <span>{window.label}</span>
              <span className="limit-value">{reset ? 'リセット済み' : `残り ${left}%`}</span>
            </div>
            {!reset && (
              <div className="limit-bar" role="meter" aria-valuemin={0} aria-valuemax={100} aria-valuenow={left} aria-label={`${window.label}の残り`}>
                <span className={left <= 20 ? 'low' : ''} style={{ width: `${left}%` }} />
              </div>
            )}
            {window.resetAt !== null && !reset && <span className="limit-reset">{resetLabel(window.resetAt)}にリセット</span>}
          </div>
        )
      })}
      <span className="limit-reset">{relativeTime(limits.fetchedAt)}に取得 · Claude Code が上限情報を出力したときに更新</span>
      <p className="fine-print">直近に取得したサブスクリプションの情報です。現在のチームの課金方式や API・クラウドの料金・残高を示すものではありません。</p>
    </div>
  )
}

/** Both subscriptions' limits, opened from the team panel's usage button. */
function UsageDialog({ onClose }: { onClose: () => void }) {
  return (
    <Modal title="使用量" onClose={onClose} width={440}>
      <ClaudeLimitsCard />
      <ChatGptLimits />
    </Modal>
  )
}

/** The right-hand panel beside a leader or child: all children, live, and what needs the user. */
export const TeamPanel = memo(function TeamPanel({ team }: { team: TeamSummary }) {
  const leader = useLeader(team)
  const server = useStore((state) => state.server)
  const route = useStore((state) => state.route)
  const target = leaderRoute(team)
  const status = leaderState(leader)
  const [diagram, setDiagram] = useState(false)
  const [editing, setEditing] = useState(false)
  const [usage, setUsage] = useState(false)
  const [stopping, setStopping] = useState(false)
  const [removing, setRemoving] = useState<TeamChild | null>(null)
  const [removingId, setRemovingId] = useState<string | null>(null)
  const running = team.children.filter(isActive).length
  const stoppable = team.children.filter(isStoppable).length
  const children = [...team.children].sort((a, b) => Number(isActive(b)) - Number(isActive(a)) || a.createdAt - b.createdAt)
  return (
    <>
      <div className="subagent-backdrop" aria-hidden="true" onClick={() => setTeamPanel(false)} />
      <aside className="subagent-panel team-panel" aria-label="チーム">
        <div className="subagent-panel-head">
          <Users size={15} />
          <span className="subagent-panel-title">{team.retiredEco ? 'エコモード（廃止）' : 'チーム'}</span>
          <span className="subagent-panel-count">{running > 0 ? `作業中 ${running} / ${children.length}` : `${children.length} 人`}</span>
          <button type="button" className="icon-button small" aria-label="パネルを閉じる" title="パネルを閉じる" onClick={() => setTeamPanel(false)}>
            <X size={15} />
          </button>
        </div>
        <div className="subagent-list">
          <div className="team-panel-actions">
            <button type="button" className="button team-diagram-button" onClick={() => setDiagram(true)}>
              <Network size={14} /> 図を開く
            </button>
            {!team.retiredEco && <button type="button" className="button team-diagram-button" onClick={() => setEditing(true)} title="子のモデルと、同時に動かせる子の数を変える">
              <SlidersHorizontal size={14} /> このチームの設定
            </button>}
          </div>
          <div className="team-panel-actions">
            <button type="button" className="button team-diagram-button" onClick={() => setUsage(true)} title="Claude と GPT（Codex）の利用上限を見る">
              <Gauge size={14} /> 使用量
            </button>
            <button type="button" className="button team-diagram-button" onClick={() => setStopping(true)} disabled={stoppable === 0}
              title={stoppable === 0 ? '作業中の子はいません' : '作業中の子をすべて止める'}>
              <Square size={13} /> 全停止
            </button>
          </div>
          {!team.retiredEco && <>
            <PtcToggle mode={team.config?.toolMode} disabled={team.toolModeBusy} unavailable={ptcUnavailable(server)}
              onChange={(toolMode) => act('team.update', { teamId: team.id, patch: { toolMode } })} />
            <Notices team={team} />
          </>}
          {team.leaderFallbackUsed && <p role="status" className="muted">利用上限のためリーダーを切り替えました{leader ? `（${leaderModel(server, leader, team.leaderKind)}）` : ''}。</p>}
          {team.leaderFallbackError && <p role="alert" className="error-text">切り替えできませんでした: {team.leaderFallbackError}</p>}
          <button
            type="button"
            className={`subagent-card team-card state-${status}`}
            aria-current={route.view === target.view && route.id === target.id ? 'page' : undefined}
            onClick={() => navigate(target)}
            title="リーダーの会話を開く"
          >
            <div className="subagent-card-head">
              <span className="team-card-status"><Crown size={14} /></span>
              <span className="team-card-name">リーダー</span>
              {teamNeedsUser(team) && <span className="team-attention" aria-label="確認が必要です" />}
              <span className="subagent-time"><StateIcon state={status} size={12} /> {STATE_LABEL[status]}</span>
            </div>
            <div className="subagent-card-title">{leader?.title ?? 'リーダー'}</div>
            <div className="subagent-card-activity">{leaderModel(server, leader, team.leaderKind)}</div>
            <ChevronRight size={14} className="subagent-card-chev" />
          </button>
          {children.map((child) => (
            <div className="team-child-row" key={child.id}>
              <ChildCard child={child} selected={route.view === child.kind && route.id === child.taskId} />
              <button type="button" className="icon-button small team-child-remove"
                aria-label={`${child.name}を削除`} title={`${child.name}を削除`} disabled={removingId !== null}
                onClick={() => setRemoving(child)}><Trash2 size={14} /></button>
            </div>
          ))}
        </div>
      </aside>
      {diagram && <TeamDiagram team={team} onClose={() => setDiagram(false)} />}
      {editing && <TeamConfigDialog team={team} onClose={() => setEditing(false)} />}
      {usage && <UsageDialog onClose={() => setUsage(false)} />}
      {removing && (
        <ConfirmDialog title={`「${removing.name}」を削除しますか？`} confirmLabel="削除" danger
          body="作業中なら停止し、会話を削除します。変更したファイルは残ります。配送中の報告は届く場合があります。"
          onClose={() => setRemoving(null)} onConfirm={() => {
            setRemovingId(removing.id)
            void act('team.removeChild', { teamId: team.id, childId: removing.id }).finally(() => setRemovingId(null))
          }} />
      )}
      {stopping && (
        <ConfirmDialog title="作業中の子をすべて止めますか？" confirmLabel={`${running} 人を止める`} danger
          body={`作業中の子 ${running} 人の作業を止めます。会話は残り、リーダーには止められたことが伝わります。あとから send で続きを頼めます。`}
          onConfirm={() => void act('team.stopAll', { teamId: team.id })} onClose={() => setStopping(false)} />
      )}
    </>
  )
})

// ---------------------------------------------------------------- the diagram

const BOX_W = 184
const BOX_H = 100
const GAP_X = 20
const GAP_Y = 56
const LEADER_W = 248
const LEADER_H = 76
const PAD = 20
/** Children per row. Even, so the trunk down to later rows runs in the gap between the middle boxes. */
const COLUMNS = 4

/**
 * A live line: dashes that run from (x1, y1) to (x2, y2), one straight piece. They are a
 * repeating background moved by transform inside a clipping box, so the browser only composites
 * them: the SVG stroke-dashoffset they replace kept the page painting every frame (about a fifth
 * of a core while the diagram was open, with the leader's whole conversation behind it).
 */
function Flow({ x1, y1, x2, y2, state }: { x1: number; y1: number; x2: number; y2: number; state: string }) {
  if (x1 === x2 && y1 === y2) return null
  const across = y1 === y2
  const way = across ? (x2 > x1 ? 'right' : 'left') : (y2 > y1 ? 'down' : 'up')
  const style = across
    ? { left: Math.min(x1, x2), top: y1 - 1, width: Math.abs(x2 - x1), height: 2 }
    : { left: x1 - 1, top: Math.min(y1, y2), width: 2, height: Math.abs(y2 - y1) }
  return <div className={`team-flow ${state}`} style={style} aria-hidden="true"><div className={`team-flow-dashes ${way}`} /></div>
}

/** Where each box goes: the leader centered on top, its children in rows below, each row centered. */
function layout(count: number) {
  const cols = Math.max(1, Math.min(COLUMNS, count))
  const rows = Math.ceil(count / cols)
  const width = Math.max(cols * BOX_W + (cols - 1) * GAP_X, LEADER_W) + PAD * 2
  const cx = width / 2
  const rowY = (row: number) => PAD + LEADER_H + GAP_Y + row * (BOX_H + GAP_Y)
  const boxes = Array.from({ length: count }, (_, index) => {
    const row = Math.floor(index / cols)
    const inRow = row < rows - 1 ? cols : count - cols * (rows - 1)
    const start = cx - (inRow * BOX_W + (inRow - 1) * GAP_X) / 2
    const x = start + (index % cols) * (BOX_W + GAP_X)
    return { x, y: rowY(row), row, center: x + BOX_W / 2 }
  })
  const height = count ? rowY(rows - 1) + BOX_H + PAD : PAD * 2 + LEADER_H
  const busY = (row: number) => rowY(row) - GAP_Y / 2
  return { width, height, cx, boxes, rows, busY }
}

/** The team as a tree: the leader on top and a box per child with its model, job and state. */
function TeamDiagram({ team, onClose }: { team: TeamSummary; onClose: () => void }) {
  const server = useStore((state) => state.server)
  const leader = useLeader(team)
  const children = [...team.children].sort((a, b) => a.createdAt - b.createdAt)
  const { width, height, cx, boxes, rows, busY } = layout(children.length)
  const lead = leaderState(leader)
  const model = leaderModel(server, leader, team.leaderKind)
  const provider = leader && !('activity' in leader) && team.leaderKind !== 'agy' ? parseModel(leader.model)?.provider : null
  const providerName = provider ? server?.catalog.providers[provider] ?? provider : team.leaderKind === 'thread' ? 'Rpi' : team.leaderKind === 'codex' ? 'Codex' : team.leaderKind === 'agy' ? 'Antigravity' : 'Claude Code'
  const trunkEnd = children.length ? busY(rows - 1) : PAD + LEADER_H
  const trunkLive = lead === 'running' || children.some((child) => isActive(child))
  // Lines to working children (Flow) come after the SVG, over the quiet ones they share a bus with.
  const order = children.map((child, index) => ({ child, box: boxes[index] }))
  return (
    <Modal title="チームの構成" onClose={onClose} width={Math.max(440, Math.min(width + 60, 980))} className="team-diagram-modal">
      <div className="team-diagram-scroll">
        <div className="team-diagram" style={{ width, height }}>
          <svg className="team-lines" width={width} height={height} aria-hidden="true">
            {children.length > 0 && !trunkLive && <path className="team-line" d={`M ${cx} ${PAD + LEADER_H} V ${trunkEnd}`} />}
            {order.filter(({ child }) => !isActive(child)).map(({ child, box }) => (
              <path key={child.id} className={`team-line state-${child.state}`}
                d={`M ${cx} ${busY(box.row)} H ${box.center} V ${box.y}`} />
            ))}
          </svg>
          {children.length > 0 && trunkLive && <Flow x1={cx} y1={PAD + LEADER_H} x2={cx} y2={trunkEnd} state="" />}
          {order.filter(({ child }) => isActive(child)).map(({ child, box }) => (
            <Fragment key={child.id}>
              <Flow x1={cx} y1={busY(box.row)} x2={box.center} y2={busY(box.row)} state={`state-${child.state}`} />
              <Flow x1={box.center} y1={busY(box.row)} x2={box.center} y2={box.y} state={`state-${child.state}`} />
            </Fragment>
          ))}
          <div className={`team-node leader state-${lead}`}
            style={{ left: cx - LEADER_W / 2, top: PAD, width: LEADER_W, height: LEADER_H }}>
            <div className="team-node-head">
              <Crown size={14} />
              <span className="team-node-model">リーダー · {model}</span>
            </div>
            <div className="team-node-title">{leader?.title}</div>
            <div className="team-node-foot"><span>{providerName}</span><span>{lead === 'stopped' ? '終了' : STATE_LABEL[lead]}</span></div>
          </div>
          {children.map((child, index) => {
            const box = boxes[index]
            const opens = Boolean(child.taskId) && child.state !== 'removed'
            return (
              <button
                key={child.id}
                type="button"
                className={`team-node provider-${child.provider} state-${child.state} ${isActive(child) ? 'live' : 'quiet'}`}
                style={{ left: box.x, top: box.y, width: BOX_W, height: BOX_H }}
                disabled={!opens}
                title={`${child.name}: ${child.title}`}
                onClick={() => {
                  onClose()
                  openTeamChild(child)
                }}
              >
                <div className="team-node-head">
                  <StateIcon state={child.state} size={13} />
                  <span className="team-node-model">{child.modelName}</span>
                </div>
                <div className="team-node-title">{child.title}</div>
                <div className="team-node-foot">
                  <span>{child.tag ? `${child.name}・${child.tag}` : child.name}</span>
                  <span>{stateLabel(child)}</span>
                </div>
              </button>
            )
          })}
        </div>
      </div>
      <div className="team-legend">
        <span className="state-running"><Loader2 size={12} />作業中</span>
        <span className="state-approval"><ShieldAlert size={12} />承認待ち</span>
        <span className="state-idle"><CircleDot size={12} />待機中・報告済み</span>
        <span className="state-closed"><CheckCircle2 size={12} />完了</span>
        <span className="state-error"><XCircle size={12} />エラー</span>
      </div>
    </Modal>
  )
}
