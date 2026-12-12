import { useEffect, useRef, useState } from 'react'
import { Loader2, X } from 'lucide-react'
import { isNarrow, request, setSessionDataPanel } from '../store'
import type { Turn, UsageScore } from '../types'
import { formatTokens, ptcOps } from '../util'
import { UsageCost } from './UsageCost'

export type SessionKind = 'thread' | 'terminal' | 'codex' | 'agy'

/** A turn by its number from 1, and its ID where the view can show it. */
type TurnRef = { n: number; id: string | null }

/** `session.data` (crates/ad-server/src/session_data.rs). `compactions` is null where the agent does not report them (AG). */
interface SessionData {
  turns: number
  skills: { name: string; read: boolean; turns: TurnRef[] }[]
  compactions: { count: number; turns: TurnRef[] } | null
  /** PTC's js calls and the helper calls in the `counted` ones; null when none was counted. */
  ptc: { calls: number; counted: number; total: number; max: number; ops: Record<string, number> } | null
}

/** Beyond this many, a row shows its first and last turns. */
const TURNS_SHOWN = 8

function showTurn(id: string) {
  // On a phone the panel covers the conversation.
  if (isNarrow()) setSessionDataPanel(false)
  requestAnimationFrame(() => {
    document.querySelector(`.thread-main [data-turn-id="${CSS.escape(id)}"]`)?.scrollIntoView({ block: 'start', behavior: 'smooth' })
  })
}

function TurnLinks({ refs, shown }: { refs: TurnRef[]; shown: Set<string> }) {
  const kept = refs.length > TURNS_SHOWN ? [...refs.slice(0, TURNS_SHOWN - 2), null, ...refs.slice(-2)] : refs
  return <span className="session-data-turns">
    ターン
    {kept.map((ref, index) => ref
      ? <button key={ref.n} type="button" className="link-button" disabled={!ref.id || !shown.has(ref.id)} onClick={() => ref.id && showTurn(ref.id)}>{ref.n}</button>
      : <span key={`gap-${index}`}>…</span>)}
  </span>
}

function PtcRow({ ptc }: { ptc: NonNullable<SessionData['ptc']> }) {
  const average = ptc.total / ptc.counted
  const unknown = ptc.calls - ptc.counted
  const title = [ptcOps(ptc.ops)?.text, unknown > 0 && `記録なし ${unknown}回`].filter(Boolean).join('\n')
  return <section>
    <div className="session-data-head">
      <span>PTC</span>
      <span title={title}>{ptc.calls}回 · 平均 {average.toFixed(1)} · 最大 {ptc.max}</span>
    </div>
  </section>
}

/**
 * The panel the 「開く」 menu opens beside a task: the skills it loaded, its context and
 * compactions, how much PTC put in each call, model and cost. The server reads the saved conversation, so it is asked again
 * when the task starts or stops working.
 */
export function SessionDataPanel({ kind, id, working, model, effort, usage, score, turns }: {
  kind: SessionKind
  id: string
  working: boolean
  model: string | null
  effort?: string | null
  usage?: { used?: number | null; size?: number | null } | null
  score?: UsageScore | null
  /** The turns the view shows, to move to one. */
  turns?: readonly Turn[]
}) {
  const [data, setData] = useState<{ key: string; value: SessionData } | null>(null)
  const [failed, setFailed] = useState<string | null>(null)
  const key = `${kind}:${id}`
  const wasWorking = useRef(working)
  useEffect(() => {
    let alive = true
    const load = () => request<SessionData>('session.data', { kind, taskId: id }).then(
      (value) => { if (alive) { setData({ key, value }); setFailed(null) } },
      (error: unknown) => { if (alive) setFailed(error instanceof Error ? error.message : String(error)) },
    )
    void load()
    // The conversation is saved a moment after a turn ends.
    const ended = wasWorking.current && !working
    wasWorking.current = working
    const again = ended ? window.setTimeout(() => void load(), 2000) : undefined
    return () => {
      alive = false
      window.clearTimeout(again)
    }
  }, [kind, id, key, working])
  const value = data?.key === key ? data.value : null
  const shown = new Set(turns?.map((turn) => turn.id))
  const used = usage?.used, size = usage?.size
  const context = typeof used === 'number' && typeof size === 'number' && size > 0 ? used / size : null
  return <>
    <div className="subagent-backdrop" aria-hidden="true" onClick={() => setSessionDataPanel(false)} />
    <aside className="subagent-panel session-data-panel" aria-label="セッションのデータ">
      <div className="subagent-panel-head">
        <span className="subagent-panel-title">セッションのデータ</span>
        <button type="button" className="icon-button" aria-label="閉じる" onClick={() => setSessionDataPanel(false)}><X size={15} /></button>
      </div>
      <div className="session-data">
        {failed && <p className="session-data-error" role="alert">{failed}</p>}
        {!value && !failed && <Loader2 size={14} className="spin" />}
        {value && <>
          <section>
            <div className="session-data-head"><span>スキル</span><span>{value.skills.length}</span></div>
            {value.skills.map((skill) => <div key={skill.name} className="session-data-row">
              <span className="session-data-name">{skill.name}{skill.read && <span className="session-data-note">読んだ</span>}</span>
              <TurnLinks refs={skill.turns} shown={shown} />
            </div>)}
          </section>
          {(context !== null || value.compactions) && <section>
            <div className="session-data-head">
              <span>コンテキスト</span>
              {context !== null && <span title={`${used!.toLocaleString()} / ${size!.toLocaleString()} トークン`}>{Math.round(context * 100)}% · {formatTokens(used!)}</span>}
            </div>
            {value.compactions && <div className="session-data-row">
              <span>圧縮 {value.compactions.count}回</span>
              {value.compactions.turns.length > 0 && <TurnLinks refs={value.compactions.turns} shown={shown} />}
            </div>}
          </section>}
          {value.ptc && <PtcRow ptc={value.ptc} />}
          {model && <section>
            <div className="session-data-head"><span>モデル</span><span className="session-data-value">{effort ? `${model} / ${effort}` : model}</span></div>
          </section>}
          {score && <section>
            <div className="session-data-head"><span>費用</span><UsageCost score={score} /></div>
          </section>}
          <section>
            <div className="session-data-head"><span>ターン</span><span>{value.turns}</span></div>
          </section>
        </>}
      </div>
    </aside>
  </>
}
