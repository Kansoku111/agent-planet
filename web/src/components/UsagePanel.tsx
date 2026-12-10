import { useEffect, useState } from 'react'
import { ExternalLink, KeyRound, Loader2, RefreshCw } from 'lucide-react'
import { act, openExternal, request, toast, useStore } from '../store'
import type { ClaudeCostState, LocalUsage, UsageState, UsageTotals } from '../types'
import { formatTokensExact, formatUsd, relativeTime } from '../util'
import { LimitRow } from './ChatGptUsage'

const ADMIN_KEYS_URL = 'https://platform.claude.com/settings/admin-keys'
const COST_URL = 'https://platform.claude.com/cost'

const money = (value: number | null | undefined) => (value ? formatUsd(value) : '$0')
/** A metered cost: '≥' when some billed usage has no known price, '—' when none is priced. */
const priced = (cost: number | null, unpriced: number) => (unpriced > 0 ? (cost ? `≥ ${money(cost)}` : '単価不明') : cost === null ? '—' : money(cost))
/** An estimate: '約' for a known amount (zero when no billed usage), otherwise as priced. */
const estimate = (cost: number | null, unpriced: number) => (unpriced > 0 ? priced(cost, unpriced) : `約 ${money(cost)}`)
const modelName = (model: string) => model === 'unknown' ? '不明' : model.split('/').slice(1).join('/') || model
const shortDay = (day: string) => `${Number(day.slice(5, 7))}/${Number(day.slice(8, 10))}`
const fetchedLabel = (at: number) => new Date(at).toLocaleString('ja-JP', { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit' })

type Scope = 'month' | 'all'
type ModelUsage = LocalUsage['models'][number]

/** Reads the totals and the ChatGPT allowance whenever the tab opens. The Claude limits are never asked for. */
function useUsageRefresh() {
  const [loading, setLoading] = useState(false)
  const refresh = async (fresh: boolean) => {
    setLoading(true)
    await Promise.all([
      act('usage.get', fresh ? { maxAgeMs: 0 } : {}),
      act('chatgpt.usage', { maxAgeMs: fresh ? 0 : 60_000 }),
    ])
    setLoading(false)
  }
  useEffect(() => {
    void refresh(false)
  }, [])
  return { loading, refresh }
}

function Tile({ label, value, sub }: { label: string; value: string; sub?: string }) {
  return (
    <div className="usage-tile">
      <span className="usage-tile-label">{label}</span>
      <span className="usage-tile-value">{value}</span>
      {sub && <span className="usage-tile-sub">{sub}</span>}
    </div>
  )
}

function Bars({ points, label }: { points: { key: string; label: string; value: number; title: string }[]; label: string }) {
  const max = Math.max(...points.map((point) => point.value), 0)
  return (
    <div className="usage-chart" role="img" aria-label={label}>
      <div className="usage-bars">
        {points.map((point) => (
          <span key={point.key} className="usage-bar" title={point.title}>
            <span style={{ height: max > 0 ? `${Math.max(point.value > 0 ? 3 : 0, (point.value / max) * 100)}%` : '0%' }} />
          </span>
        ))}
      </div>
      <div className="usage-axis">
        <span>{points[0]?.label}</span>
        <span>{points.at(-1)?.label}</span>
      </div>
    </div>
  )
}

/** Saving or removing the Admin API key that reads the organization's cost. */
function AdminKeyForm({ configured, masked }: { configured: boolean; masked: string | null }) {
  const [key, setKey] = useState('')
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const save = async () => {
    setSaving(true)
    setError(null)
    try {
      const result = await request<{ check: string }>('usage.setAdminKey', { key })
      setKey('')
      toast(result.check === 'ok' ? 'Admin API キーを保存しました' : 'キーを保存しましたが、確認のための接続ができませんでした', result.check === 'ok' ? 'success' : 'info')
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    }
    setSaving(false)
  }
  return (
    <>
      {configured && (
        <div className="account-row">
          <span>Admin API キー <code className="masked">{masked}</code></span>
          <button type="button" className="button" onClick={() => void act('usage.removeAdminKey')}>削除</button>
        </div>
      )}
      <form
        className="inline-form"
        onSubmit={(event) => {
          event.preventDefault()
          void save()
        }}
      >
        <input
          type="password"
          autoComplete="off"
          value={key}
          onChange={(event) => setKey(event.target.value)}
          placeholder={configured ? '新しいキーで置き換える' : 'sk-ant-admin…'}
          aria-label="Claude の Admin API キー"
        />
        <button type="submit" className="button primary" disabled={!key.trim() || saving}>
          {saving ? <Loader2 size={14} className="spin" /> : <KeyRound size={14} />} 保存
        </button>
      </form>
      {error && <p className="form-error">{error}</p>}
      <button type="button" className="link-button" onClick={() => openExternal(ADMIN_KEYS_URL)}>
        <ExternalLink size={12} /> Claude Console で Admin API キーを作成
      </button>
    </>
  )
}

const COST_PROBLEM: Partial<Record<ClaudeCostState['status'], string>> = {
  invalid: 'Admin API キーの認証に失敗しました。キーを確認してください。',
  forbidden: 'このキーでは組織の使用量を読めません。',
  error: '請求額を取得できませんでした。',
}

/** The models of one way of paying, as bars of their share: of the bill, or of the requests where nothing is billed. */
function ModelRows({ models, scope, byCost }: { models: ModelUsage[]; scope: Scope; byCost?: boolean }) {
  const amount = (totals: UsageTotals) => (byCost ? totals.cost ?? 0 : totals.requests)
  const rows = models
    .filter((entry) => entry[scope].requests > 0)
    .sort((a, b) => amount(b[scope]) - amount(a[scope]) || b[scope].requests - a[scope].requests)
  if (rows.length === 0) return <p className="fine-print">利用なし</p>
  const max = Math.max(...rows.map((entry) => amount(entry[scope])))
  return (
    <ul className="usage-rows">
      {rows.map((entry) => {
        const totals = entry[scope]
        const requests = `${totals.requests.toLocaleString('en-US')} 回`
        const detail = [
          entry.model,
          `${requests}${totals.interruptedRequests ? `（中断 ${totals.interruptedRequests} 回）` : ''}`,
          `入力 ${totals.usageIncomplete ? '≥ ' : ''}${formatTokensExact(totals.input + totals.cacheRead + totals.cacheWrite)}（キャッシュ読み込み ${formatTokensExact(totals.cacheRead)}）· 出力 ${formatTokensExact(totals.output)} トークン`,
        ].join('\n')
        return (
          <li key={entry.model} title={detail}>
            <span className="usage-row-name">{modelName(entry.model)}</span>
            <span className="usage-row-bar"><span style={{ width: max > 0 ? `${(amount(totals) / max) * 100}%` : '0%' }} /></span>
            <span className="usage-row-value">{byCost ? priced(totals.cost, totals.unpriced) : requests}</span>
          </li>
        )
      })}
    </ul>
  )
}

/** What is left of the Claude and ChatGPT plans. Claude's is as fresh as the last CL turn. */
function PlanLimits() {
  const claude = useStore((state) => state.server?.claudeLimits ?? null)
  const chatgpt = useStore((state) => state.server?.chatgptUsage ?? null)
  const now = Date.now()
  return (
    <div className="usage-limits">
      <div className="usage-limit-group">
        <div className="limits-head">
          <span>Claude</span>
          {claude && <span className="limit-reset">{relativeTime(claude.fetchedAt, now)}</span>}
        </div>
        {claude && claude.windows.length > 0
          ? claude.windows.map((window) => <LimitRow key={window.seconds} window={window} now={now} />)
          : <p className="fine-print">CL のタスクを動かすと表示されます。</p>}
      </div>
      <div className="usage-limit-group">
        <div className="limits-head"><span>ChatGPT</span></div>
        {!chatgpt && <p className="fine-print">確認しています…</p>}
        {chatgpt?.status === 'signed-out' && <p className="fine-print">Codex にサインインすると表示されます。</p>}
        {chatgpt?.status === 'expired' && <p className="fine-print">ログインの有効期限が切れています。次のタスクで更新されます。</p>}
        {chatgpt?.status === 'error' && <p className="fine-print">取得できませんでした（{chatgpt.message}）。</p>}
        {chatgpt?.status === 'ok' && (
          <>
            {chatgpt.limitReached && <p className="form-warning">上限に達しています。</p>}
            {chatgpt.windows.length === 0 && !chatgpt.limitReached && <p className="fine-print">残量の情報がありません。</p>}
            {chatgpt.windows.map((window) => <LimitRow key={window.seconds} window={window} now={now} />)}
          </>
        )}
      </div>
    </div>
  )
}

/** The organization's billed cost from the Usage & Cost Admin API: the real amount, other apps included. */
function ClaudeBilled({ claude }: { claude: ClaudeCostState }) {
  const admin = useStore((state) => state.server?.accounts.claudeAdmin) ?? { configured: false, masked: null }
  const summary = claude.summary
  return (
    <div className="usage-billed">
      {summary && (
        <>
          <div className="usage-table-head">
            <h4>Claude の実請求額</h4>
            <button type="button" className="link-button" onClick={() => openExternal(COST_URL)}>
              <ExternalLink size={12} /> Claude Console
            </button>
          </div>
          <div className="usage-tiles">
            <Tile label="今日" value={money(summary.today)} />
            <Tile label="今月" value={money(summary.month)} />
            <Tile label="過去 30 日" value={money(summary.last30)} />
            <Tile label="過去 1 年" value={money(summary.all)} sub={summary.since ? `${summary.since} から` : undefined} />
          </div>
        </>
      )}
      {COST_PROBLEM[claude.status] && (
        <p className={summary ? 'form-warning' : 'form-error'}>
          {COST_PROBLEM[claude.status]}{claude.message ? `（${claude.message}）` : ''}
          {summary && claude.fetchedAt ? ` ${fetchedLabel(claude.fetchedAt)} 時点の金額を表示しています。` : ''}
        </p>
      )}
      <details className="usage-admin">
        <summary>{summary ? 'Admin API キー' : 'Claude の実請求額を表示する'}</summary>
        {!summary && <p className="muted">Admin API キー（sk-ant-admin…）で、Agent Planet 以外の利用も含む実際の請求額を読みます。</p>}
        <AdminKeyForm configured={admin.configured} masked={admin.masked} />
      </details>
      {summary && (
        <p className="fine-print">
          Agent Planet 以外の利用も含みます。UTC 基準。
          {claude.fetchedAt ? ` 最終取得: ${fetchedLabel(claude.fetchedAt)}。` : ''}
        </p>
      )}
    </div>
  )
}

/** The settings tab with every usage total, by how the usage is paid for. */
export function UsagePanel() {
  const usage = useStore((state) => state.server?.usage) as UsageState | undefined
  const { loading, refresh } = useUsageRefresh()
  const [scope, setScope] = useState<Scope>('month')
  if (!usage) return null
  const local = usage.local
  const models = (billing: ModelUsage['billing']) => (local?.models ?? []).filter((entry) => entry.billing === billing)
  const own = models('local')
  return (
    <div className="settings-section">
      <div className="usage-toolbar">
        <div className="segmented" role="tablist" aria-label="集計期間">
          <button type="button" role="tab" aria-selected={scope === 'month'} className={scope === 'month' ? 'on' : ''} onClick={() => setScope('month')}>今月</button>
          <button type="button" role="tab" aria-selected={scope === 'all'} className={scope === 'all' ? 'on' : ''} onClick={() => setScope('all')}>全期間</button>
        </div>
        <button type="button" className="icon-button small" title="最新の状態に更新" aria-label="使用量を更新" onClick={() => void refresh(true)} disabled={loading}>
          <RefreshCw size={13} className={loading ? 'spin' : ''} />
        </button>
      </div>

      <section className="account-card">
        <div className="account-head"><h3>定額プラン</h3></div>
        <PlanLimits />
        {local && models('subscription').some((entry) => entry.all.requests > 0) && <ModelRows models={models('subscription')} scope={scope} />}
      </section>

      <section className="account-card">
        <div className="account-head"><h3>従量課金</h3></div>
        {local
          ? (
            <>
              <div className="usage-tiles">
                <Tile label="今日" value={estimate(local.today.cost, local.today.unpriced)} />
                <Tile label="今月" value={estimate(local.month.cost, local.month.unpriced)} />
                <Tile label="全期間" value={estimate(local.all.cost, local.all.unpriced)} sub={local.since ? `${local.since} から` : undefined} />
              </div>
              <Bars
                label="過去 30 日の API 概算料金"
                points={local.daily.map((point) => ({
                  key: point.day,
                  label: shortDay(point.day),
                  value: point.cost,
                  title: `${point.day}: ${estimate(point.cost, point.unpriced)}`,
                }))}
              />
              <ModelRows models={models('perToken')} scope={scope} byCost />
            </>
          )
          : <p className="fine-print"><Loader2 size={12} className="spin" /> 集計しています…</p>}
        <ClaudeBilled claude={usage.claude} />
      </section>

      {own.some((entry) => entry.all.requests > 0) && (
        <section className="account-card">
          <div className="account-head">
            <h3>ローカル</h3>
            <span className="usage-free">$0</span>
          </div>
          <ModelRows models={own} scope={scope} />
        </section>
      )}

      <p className="fine-print">モデルごとの数字は通常のタスクの分で、GP・CL のタスクは含みません。金額はカタログの単価からの概算です。</p>
    </div>
  )
}
