import { memo, useEffect, useMemo, useState } from 'react'
import {
  AlertTriangle, Bell, Bot, ChevronDown, ChevronRight, FilePen, FilePlus2, FileText, Globe, Image as ImageIcon,
  Info, ListChecks, Loader2, MonitorCog, Search, ShieldQuestion, SquareTerminal, Wrench, X,
} from 'lucide-react'
import { act, attachmentUrl, isImageAttachment, setSubagentPanel, useStore, type State } from '../store'
import type { ImageRef, NoticeItem, PlanItem, SteerItem, SubagentInfo, TextItem, ToolItem, Turn, TurnItem, TurnTiming, TurnUsage, UsageScore } from '../types'
import { UsageCost } from './UsageCost'
import { approvalText, duration, fileChanges, formatTokens, formatTokensExact, formatUsd, summarizeTool, toolArgs, usageModelId, type DiffLine, type ToolIcon } from '../util'
import { CopyButton, Markdown } from './Markdown'
import { FileRef } from './FileRef'
import { SaverImage } from './SaverImage'
import { isHandoffPrompt, turnAnswer } from '../turn-answer'

const ICONS: Record<ToolIcon, typeof Wrench> = {
  terminal: SquareTerminal,
  edit: FilePen,
  create: FilePlus2,
  read: FileText,
  search: Search,
  web: Globe,
  desktop: MonitorCog,
  agent: Bot,
  plan: ListChecks,
  image: ImageIcon,
  tool: Wrench,
}

function DiffView({ lines }: { lines: DiffLine[] }) {
  return (
    <div className="diff">
      {lines.map((line, index) => line.type === 'gap'
        ? <div key={index} className="diff-gap">⋯</div>
        : (
          <div key={index} className={`diff-line diff-${line.type}`}>
            <span className="diff-sign">{line.type === 'add' ? '+' : line.type === 'del' ? '−' : ' '}</span>
            <span className="diff-text">{line.text || ' '}</span>
          </div>
        ))}
    </div>
  )
}

/** One file's diff under its path, as the turn's change list shows it. */
function FileDiff({ path, lines }: { path: string; lines: DiffLine[] }) {
  return (
    <div className="changes-diff">
      <div className="changes-diff-path">{path}</div>
      <DiffView lines={lines} />
    </div>
  )
}

function ApprovalCard({ item, workspace }: { item: ToolItem; workspace: string }) {
  const input = toolArgs(item)
  const justification = typeof input.justification === 'string' ? input.justification : null
  const options = item.permission?.options ?? []
  const [busy, setBusy] = useState(false)
  const respond = async (optionId: string | null) => {
    setBusy(true)
    await act('permission.respond', { requestId: item.permission!.requestId, optionId })
    setBusy(false)
  }
  const label = (kind: string, name: string) => ({
    allow_once: '許可',
    allow_always: '常に許可',
    reject_once: '拒否',
    reject_always: '常に拒否',
  } as Record<string, string>)[kind] ?? name
  return (
    <div className="approval-card" role="alertdialog" aria-label="実行の承認">
      <div className="approval-head">
        <ShieldQuestion size={16} />
        <span>この操作を許可しますか？</span>
      </div>
      {justification && <p className="approval-reason">{justification}</p>}
      <pre className="approval-command">{approvalText(item, workspace)}</pre>
      <div className="approval-actions">
        {options.map((option) => (
          <button
            key={option.optionId}
            type="button"
            disabled={busy}
            className={option.kind.startsWith('allow') ? 'button primary' : 'button'}
            onClick={() => respond(option.optionId)}
          >
            {label(option.kind, option.name)}
          </button>
        ))}
      </div>
    </div>
  )
}

/** The subagent a tool call started, once its log has been read. */
function startedSubagent(state: State, item: ToolItem): SubagentInfo | null {
  if (!item.name.startsWith('subagent')) return null
  for (const list of Object.values(state.subagents)) {
    const found = list.find((entry) => entry.callId === item.id)
    if (found) return found
  }
  return null
}

/** Only mounted for `subagent*` calls so ordinary tool rows do not subscribe to the store. */
const SubagentLink = memo(function SubagentLink({ item }: { item: ToolItem }) {
  const subagent = useStore((state) => startedSubagent(state, item))
  if (!subagent) return null
  return (
    <button
      type="button"
      className="subagent-link"
      title="このサブエージェントの作業を右のパネルで表示"
      onClick={() => setSubagentPanel(true, subagent.id)}
    >
      <Bot size={12} />
      {subagent.modelName ?? subagent.model ?? 'サブエージェント'}
    </button>
  )
})

const ToolRow = memo(function ToolRow({ item, workspace }: { item: ToolItem; workspace: string }) {
  const [open, setOpen] = useState(false)
  const summary = summarizeTool(item, workspace)
  const Icon = ICONS[summary.icon]
  const running = item.status === 'in_progress' || item.status === 'pending'
  const failed = item.status === 'failed'
  const pictures = (item.images ?? []).filter((file) => typeof file === 'string')
  const expandable = Boolean(summary.detail || summary.files?.length || pictures.length)
  return (
    <div className={`tool-row ${item.parentCallId ? 'ptc-child' : ''} ${failed ? 'failed' : ''}`} data-parent-call-id={item.parentCallId}>
      <div className="tool-head">
        <button
          type="button"
          className="tool-line"
          onClick={() => expandable && setOpen(!open)}
          aria-expanded={expandable ? open : undefined}
          disabled={!expandable}
        >
          <span className="tool-icon">{running ? <Loader2 size={14} className="spin" /> : <Icon size={14} />}</span>
          <span className="tool-verb">{summary.verb}</span>
          {summary.target && <code className="tool-target">{summary.target}</code>}
          {summary.calls !== undefined && <span className="tool-calls">×{summary.calls}</span>}
          {summary.added !== undefined && (summary.added > 0 || (summary.removed ?? 0) > 0) && (
            <span className="tool-counts">
              <span className="plus">+{summary.added}</span>
              {(summary.removed ?? 0) > 0 && <span className="minus">−{summary.removed}</span>}
            </span>
          )}
          {item.decision === 'rejected' && <span className="badge danger">拒否</span>}
          {failed && item.decision !== 'rejected' && <span className="badge danger">失敗</span>}
          {expandable && <ChevronRight size={14} className={`chev ${open ? 'open' : ''}`} />}
        </button>
        {item.name.startsWith('subagent') && <SubagentLink item={item} />}
      </div>
      {summary.images && summary.images.length > 0 && (
        <div className="tool-images">
          {summary.images.map((file) => (
            <FileRef key={file} refText={summary.savedPath} workspace={workspace}>
              <SaverImage src={attachmentUrl(file)} alt="生成した画像" loading="lazy" />
            </FileRef>
          ))}
        </div>
      )}
      {open && summary.files && summary.files.length > 0 && (
        <div className="tool-detail tool-files">
          {summary.files.map((file, index) => <FileDiff key={index} path={file.path} lines={file.lines} />)}
        </div>
      )}
      {open && summary.detail && (
        <div className="tool-detail">
          {summary.detail.kind === 'diff'
            ? <DiffView lines={summary.detail.lines} />
            : (
              <div className="tool-output">
                <div className="tool-output-bar"><CopyButton text={summary.detail.text} /></div>
                <pre>{summary.detail.text}</pre>
              </div>
            )}
        </div>
      )}
      {open && pictures.length > 0 && (
        <div className="tool-images">
          {pictures.map((file) => (
            <a key={file} href={attachmentUrl(file)} target="_blank" rel="noreferrer">
              <img src={attachmentUrl(file)} alt="ツールの画像" loading="lazy" />
            </a>
          ))}
        </div>
      )}
    </div>
  )
})

function Thought({ item }: { item: TextItem }) {
  const [open, setOpen] = useState(false)
  const first = item.text.replace(/\*\*/g, '').split('\n').find((line) => line.trim()) ?? '考え中'
  return (
    <div className="thought">
      <button type="button" className="thought-line" onClick={() => setOpen(!open)} aria-expanded={open}>
        <span className="thought-title">{first.length > 90 ? `${first.slice(0, 89)}…` : first}</span>
        <ChevronRight size={14} className={`chev ${open ? 'open' : ''}`} />
      </button>
      {open && <div className="thought-body"><Markdown text={item.text} /></div>}
    </div>
  )
}

function Notice({ item }: { item: NoticeItem }) {
  return (
    <div className={`notice notice-${item.level}`}>
      {item.level === 'warning' ? <AlertTriangle size={14} /> : <Info size={14} />}
      <span>{item.text}</span>
    </div>
  )
}

function Plan({ item }: { item: PlanItem }) {
  return (
    <div className="plan">
      <div className="plan-title"><ListChecks size={14} /> 計画</div>
      <ul>
        {item.entries.map((entry, index) => (
          <li key={index} className={`plan-${entry.status}`}>{entry.content}</li>
        ))}
      </ul>
    </div>
  )
}

function UserBubble({ text, images, note, plan }: { text: string; images: ImageRef[]; note?: string; plan?: boolean }) {
  const pictures = (images ?? []).filter(isImageAttachment)
  const files = (images ?? []).filter((entry) => !isImageAttachment(entry))
  return (
    <div className="user-row">
      <div className="user-bubble">
        {plan && <div className="user-note">Plan</div>}
        {pictures.length > 0 && (
          <div className="user-images">
            {pictures.map((image) => (
              <SaverImage key={image.file} src={attachmentUrl(image.file)} alt={image.name || '添付画像'} loading="lazy" />
            ))}
          </div>
        )}
        {files.length > 0 && (
          <div className="user-files">
            {files.map((file) => (
              <span key={file.file} className="user-file" title={file.name}><FileText size={13} />{file.name || 'ファイル'}</span>
            ))}
          </div>
        )}
        {text && <div className="user-text">{text}</div>}
        {note && <div className="user-note">{note}</div>}
      </div>
    </div>
  )
}

/** A message the user sent into the running turn. */
function Steer({ item }: { item: SteerItem }) {
  return <UserBubble text={item.text} images={item.images} plan={item.plan} note="作業中に送信" />
}

export const Item = memo(function Item({ item, workspace }: { item: TurnItem; workspace: string }) {
  switch (item.type) {
    case 'agent':
      return <div className="agent-text"><Markdown text={item.text} workspace={workspace} /></div>
    case 'thought':
      return <Thought item={item} />
    case 'tool':
      return <ToolRow item={item} workspace={workspace} />
    case 'notice':
      return <Notice item={item} />
    case 'plan':
      return <Plan item={item} />
    case 'steer':
      return <Steer item={item} />
  }
})

/**
 * The 「作業中」 label with a light running across it. The light is a second copy of the text seen
 * through a moving window, and both only move (transform), so the browser composites it without
 * painting: the earlier background-position animation repainted the whole conversation every
 * frame (30–45% of a CPU core on a long turn, and the GPU a local model was using).
 */
export function Shimmer({ text }: { text: string }) {
  return <span className="shimmer">{text}<span className="shimmer-band" data-text={text} aria-hidden="true" /></span>
}

export function Elapsed({ since }: { since: number }) {
  const [now, setNow] = useState(Date.now())
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(timer)
  }, [])
  return <>{duration(now - since)}</>
}

const CHANGES_PREVIEW = 10

function FileChanges({ turn, workspace }: { turn: Turn; workspace: string }) {
  const changes = useMemo(() => fileChanges(turn, workspace), [turn, workspace])
  const [open, setOpen] = useState(false)
  const [showAll, setShowAll] = useState(false)
  if (!changes.length) return null
  // Keep a long change list from pushing the conversation out of view; a few more than the limit are not worth a toggle.
  const collapsible = changes.length > CHANGES_PREVIEW + 2
  const shown = collapsible && !showAll ? changes.slice(0, CHANGES_PREVIEW) : changes
  const added = changes.reduce((sum, change) => sum + change.added, 0)
  const removed = changes.reduce((sum, change) => sum + change.removed, 0)
  // A js cell that threw after a write still changed the file (fileChanges counts it too).
  const edits = turn.items.filter((item): item is ToolItem => item.type === 'tool' && (item.status === 'completed' || item.status === 'failed' && item.name === 'js'))
  return (
    <div className="changes-card">
      <button type="button" className="changes-head" onClick={() => setOpen(!open)} aria-expanded={open}>
        <span>{changes.length} 個のファイルを変更</span>
        <span className="tool-counts"><span className="plus">+{added}</span>{removed > 0 && <span className="minus">−{removed}</span>}</span>
        <ChevronDown size={14} className={`chev-down ${open ? 'open' : ''}`} />
      </button>
      <ul className="changes-list">
        {shown.map((change) => (
          <li key={change.path}>
            {change.created ? <FilePlus2 size={13} /> : <FilePen size={13} />}
            <FileRef refText={change.path} workspace={workspace}><code>{change.path}</code></FileRef>
            <span className="tool-counts"><span className="plus">+{change.added}</span>{change.removed > 0 && <span className="minus">−{change.removed}</span>}</span>
          </li>
        ))}
      </ul>
      {collapsible && (
        <button type="button" className="changes-more" onClick={() => setShowAll(!showAll)} aria-expanded={showAll}>
          {showAll ? '折りたたむ' : `他 ${changes.length - CHANGES_PREVIEW} 件`}
          <ChevronDown size={13} className={`chev-down ${showAll ? 'open' : ''}`} />
        </button>
      )}
      {open && (
        <div className="changes-diffs">
          {edits.map((item) => {
            const summary = summarizeTool(item, workspace)
            if (summary.files) {
              return summary.files.map((file, index) => <FileDiff key={`${item.id}:${index}`} path={file.path} lines={file.lines} />)
            }
            if ((summary.icon !== 'edit' && summary.icon !== 'create') || summary.detail?.kind !== 'diff') return null
            return <FileDiff key={item.id} path={summary.target} lines={summary.detail.lines} />
          })}
        </div>
      )}
    </div>
  )
}

/** The same compact readout while streaming and in the finished usage footer. */
function OutputSpeed({ speed }: { speed: Turn['outputSpeed'] }) {
  if (!speed || speed.state === 'paused' || !Number.isFinite(speed.tokensPerSecond) || speed.tokensPerSecond <= 0) return null
  const state = speed.state
  const measured = speed.estimated === false
  const detail = speed.basis === 'usage'
    ? 'この応答の生成速度（課金された出力トークン数 ÷ 最初の受信から完了までの時間）'
    : '現在の思考または本文ブロックの平均出力速度（受信した文字数から推定）'
  return (
    <span
      className={`output-speed ${state}`}
      title={measured ? '推論サーバーが計測した生成速度' : `${detail}。通信のまとめ送りやモデルのトークン分割により誤差があります。`}
      aria-label={`${measured ? '実測生成速度' : '推定出力速度'} 毎秒${speed.tokensPerSecond}トークン`}
    >
      {!measured && '≈ '}{speed.tokensPerSecond.toLocaleString('en-US', { maximumFractionDigits: 1 })} t/s
    </span>
  )
}

/** Older Codex turns stored a fixed 1, not an observed model-response count. */
export function usageRequestDetail(usage: TurnUsage) {
  const interrupted = usage.interruptedRequests ? `（中断 ${usage.interruptedRequests} 回）` : ''
  if (usage.requestsExact === false) return (usage.requests > 0 ? `リクエスト ${usage.requests} 回以上` : 'リクエスト数 不明') + interrupted
  if (usage.requestsExact === undefined && usage.models.some((model) => model.startsWith('codex/'))) return 'リクエスト数 不明'
  return `リクエスト ${usage.requests} 回` + interrupted
}

/** Old Codex totals were priced as a single response; their context tier is unknown. */
export function legacyCodexEstimate(usage: TurnUsage, previous = false) {
  return previous || (usage.requestsExact === undefined && usage.models.some((model) => model.startsWith('codex/')))
}

/** Per-turn tokens with cumulative API-equivalent USD; metered estimates stay in the detail. */
function UsageLine({ usage, taskCost, speed, score, previousLegacyEstimate }: { usage: TurnUsage; taskCost: number | null; speed: Turn['outputSpeed']; score?: UsageScore | null; previousLegacyEstimate?: boolean }) {
  const inputTotal = usage.input + usage.cacheRead + usage.cacheWrite
  const lowerBound = usage.usageIncomplete ? '≥ ' : ''
  const detail = [
    usageRequestDetail(usage),
    `入力 ${lowerBound}${formatTokensExact(usage.input)}`,
    usage.cacheRead ? `キャッシュ読み込み ${formatTokensExact(usage.cacheRead)}` : null,
    usage.cacheWrite ? `キャッシュ書き込み ${formatTokensExact(usage.cacheWrite)}` : null,
    `出力 ${lowerBound}${formatTokensExact(usage.output)}`,
    usage.reasoning ? `うち推論 ${usage.reasoningIncomplete ? '≥ ' : ''}${formatTokensExact(usage.reasoning)}` : null,
    usage.usageIncomplete ? '使用量を取得できなかったリクエストは未算定です。' : null,
    usage.models.length ? `モデル: ${usage.models.map(usageModelId).join(', ')}` : null,
    usage.cost !== null ? `このターンの従量課金概算 ${lowerBound}${formatUsd(usage.cost)}` : null,
    usage.cost !== null && taskCost !== null && taskCost > usage.cost ? `このセッションの従量課金概算累計 ${formatUsd(taskCost)}` : null,
    usage.cost !== null ? 'モデルの単価に基づく概算です。正確な請求額は各社の管理画面で確認してください。' : null,
    usage.cost !== null && usage.models.some((model) => model.startsWith('deepseek/'))
      ? 'DeepSeek は公式料金表と応答記録の時刻でピーク／オフピーク料金を適用します。' : null,
  ].filter(Boolean).join('\n')
  return (
    <div className="usage-line" title={detail}>
      <UsageCost score={score} detail={detail} unreliable={legacyCodexEstimate(usage, previousLegacyEstimate)} />
      <span>· 入力 {lowerBound}{formatTokens(inputTotal)}</span>
      {usage.cacheRead > 0 && <span className="usage-sub">（キャッシュ {formatTokens(usage.cacheRead)}）</span>}
      <span>· 出力 {lowerBound}{formatTokens(usage.output)}</span>
      <OutputSpeed speed={speed} />
    </div>
  )
}

/** Sub-minute parts keep one decimal so a short wait is not shown as 0秒. */
function timingSeconds(ms: number) {
  const seconds = ms / 1000
  if (seconds < 0.1) return '0.1秒未満'
  if (seconds < 10) return `${(Math.round(seconds * 10) / 10).toFixed(1).replace(/\.0$/, '')}秒`
  return `${Math.round(seconds)}秒`
}

/** One short line under the worked row, shown only when its steps are open. */
function TurnTimingLine({ timing }: { timing: TurnTiming }) {
  const parts = [
    timing.ttftMs > 0 ? `応答待ち ${timingSeconds(timing.ttftMs)}` : null,
    timing.generationMs > 0 ? `生成 ${timingSeconds(timing.generationMs)}` : null,
    timing.toolsMs > 0 ? `ツール ${timingSeconds(timing.toolsMs)}` : null,
    timing.retryMs > 0 ? `再試行 ${timingSeconds(timing.retryMs)}` : null,
  ].filter(Boolean)
  if (!parts.length) return null
  // Some engines cannot count requests; zero means unknown, so leave it out.
  const detail = timing.requests > 0
    ? `リクエスト ${timing.requests} 回${timing.retries > 0 ? `（再試行 ${timing.retries} 回）` : ''}`
    : undefined
  return <div className="turn-timing" title={detail}>{parts.join(' · ')}</div>
}

const CLAUDE_LOGIN_MESSAGE = 'Claude Code のログインが切れました。ターミナルで /login を実行してください。'

export const TurnView = memo(function TurnView({ turn, workspace, taskCost = null, taskScore, hideUser = false, onClaudeLogin }: {
  turn: Turn
  /** Leave out the request bubble, when the request is shown elsewhere. */
  hideUser?: boolean
  /** Open this live Claude Code task's terminal for /login. */
  onClaudeLogin?: () => void
  workspace: string
  taskCost?: number | null
  taskScore?: UsageScore | null
}) {
  const running = turn.status === 'running'
  const [expanded, setExpanded] = useState(false)
  // When the turn ends with an answer, earlier steps fold into "worked for…".
  const answer = running ? [] : turnAnswer(turn.items)
  const finalAnswer = answer.length > 0
  const steps = finalAnswer ? turn.items.filter((item) => !answer.includes(item as TextItem)) : turn.items
  const notices = steps.filter((item) => item.type === 'notice')
  // Notices have their own slot above the steps, including while the turn is running.
  const work = steps.filter((item) => item.type !== 'notice')
  const steers = steps.filter((item): item is SteerItem => item.type === 'steer')
  const pending = turn.items.filter((item): item is ToolItem => item.type === 'tool' && Boolean(item.permission))
  // A PTC cell's commands are part of its js call, not calls of their own.
  const toolCount = turn.items.filter((item) => item.type === 'tool' && !item.parentCallId).length
  const showSteps = running || !finalAnswer || expanded
  const foldable = finalAnswer && work.length > 0
  const showTiming = !running && turn.timing && (!foldable || expanded)
  // Every finished turn shows how long it took, even with nothing to fold.
  const workedLabel = !running && turn.endedAt ? (
    <>
      <span>{duration(turn.endedAt - turn.startedAt)} 作業しました</span>
      {toolCount > 0 && <span className="worked-meta">· ツール {toolCount} 回</span>}
    </>
  ) : null

  return (
    <section className="turn" data-turn-id={turn.id}>
      {!hideUser && (turn.user.notification
        ? <div className="turn-notification" title={turn.user.text}><Bell size={13} /><span>{turn.user.text.split('\n')[0]}</span></div>
        : isHandoffPrompt(turn.user.text)
          ? <div className="turn-notification" title={turn.user.text}>新しいセッションへの引き継ぎ</div>
          : <UserBubble text={turn.user.text} images={turn.user.images} plan={turn.user.plan} />)}

      {notices.map((item) => <Notice key={item.id} item={item as NoticeItem} />)}
      {/* Folded steps still show what the user added during the turn. */}
      {!showSteps && steers.map((item) => <Steer key={item.id} item={item} />)}

      {workedLabel && (foldable ? (
        <button type="button" className="worked" onClick={() => setExpanded(!expanded)} aria-expanded={expanded}>
          {workedLabel}
          <ChevronRight size={14} className={`chev ${expanded ? 'open' : ''}`} />
        </button>
      ) : (
        <div className="worked static">{workedLabel}</div>
      ))}

      {showTiming && turn.timing && <TurnTimingLine timing={turn.timing} />}

      {showSteps && work.length > 0 && (
        <div className={`steps ${finalAnswer ? 'folded' : ''}`}>
          {work.map((item) => <Item key={`${item.type}-${item.id}`} item={item} workspace={workspace} />)}
        </div>
      )}

      {pending.map((item) => <ApprovalCard key={item.permission!.requestId} item={item} workspace={workspace} />)}

      {running && (
        <div className="working">
          <Shimmer text={pending.length ? '承認を待っています' : turn.background?.length ? `裏で作業中（${turn.background.length}）` : '作業中'} />
          <span className="working-time"><Elapsed since={turn.background?.length ? Math.min(...turn.background.map((work) => work.since)) : turn.startedAt} /></span>
          <OutputSpeed speed={turn.outputSpeed} />
        </div>
      )}

      {finalAnswer && (
        <div className="answer">
          {answer.map((item) => item.claudeLoginRequired ? (
            <div key={item.id} className="turn-error claude-login-error" role="alert">
              <div className="turn-error-head"><AlertTriangle size={15} /><span>{CLAUDE_LOGIN_MESSAGE}</span></div>
              {onClaudeLogin && answer.at(-1) === item && <button type="button" className="button" onClick={onClaudeLogin}><SquareTerminal size={13} /> ターミナルを開く</button>}
            </div>
          ) : (
            <div key={item.id} className="agent-text"><Markdown text={item.text} workspace={workspace} /></div>
          ))}
          <div className="answer-actions"><CopyButton text={answer.map((item) => item.claudeLoginRequired ? CLAUDE_LOGIN_MESSAGE : item.text).join('\n\n')} label="回答をコピー" /></div>
        </div>
      )}

      {!running && <FileChanges turn={turn} workspace={workspace} />}

      {turn.status === 'cancelled' && (
        <div className="turn-status"><X size={13} /> 停止しました</div>
      )}
      {turn.status === 'error' && turn.error && <TurnError error={turn.error} />}
      {!running && turn.usage && <UsageLine usage={turn.usage} taskCost={taskCost} speed={turn.outputSpeed} score={taskScore ?? turn.totalScore ?? turn.usage.score} previousLegacyEstimate={turn.previousLegacyEstimate} />}
      {!running && !turn.usage && <div className="usage-line"><UsageCost score={taskScore ?? turn.totalScore} unreliable={turn.previousLegacyEstimate} /><OutputSpeed speed={turn.outputSpeed} /></div>}
    </section>
  )
})

function TurnError({ error }: { error: NonNullable<Turn['error']> }) {
  const [open, setOpen] = useState(false)
  const chatgptPlanLimit = /subscription_sharing_usage_limit_exceeded/i.test(
    `${error.message}\n${error.detail ?? ''}`,
  )
  return (
    <div className="turn-error" role="alert">
      <div className="turn-error-head">
        <AlertTriangle size={15} />
        <span>{error.message}</span>
        {error.detail && error.detail !== error.message && (
          <button type="button" className="link-button" onClick={() => setOpen(!open)}>{open ? '詳細を隠す' : '詳細'}</button>
        )}
      </div>
      {chatgptPlanLimit && (
        <a href="https://chatgpt.com/settings/usage" target="_blank" rel="noreferrer">
          ChatGPT Settings → Usage
        </a>
      )}
      {open && error.detail && <pre className="turn-error-detail">{error.detail}</pre>}
    </div>
  )
}
