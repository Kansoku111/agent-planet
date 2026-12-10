import { useEffect, useState } from 'react'
import { Gauge, RefreshCw } from 'lucide-react'
import { act, setState, useStore } from '../store'
import type { ChatGptUsageWindow } from '../types'
import { resetLabel } from '../util'

function remaining(window: ChatGptUsageWindow) {
  return Math.max(0, 100 - Math.round(window.usedPercent))
}

function windowLine(window: ChatGptUsageWindow) {
  const reset = resetLabel(window.resetAt)
  return `${window.label}の上限: 残り ${remaining(window)}%${reset ? ` · ${reset}にリセット` : ''}`
}

/** One limit window as a bar of what is left. A window whose reset time has passed has no known amount. */
export function LimitRow({ window, now = Date.now() }: { window: ChatGptUsageWindow; now?: number }) {
  const passed = window.resetAt !== null && window.resetAt <= now
  const left = remaining(window)
  return (
    <div className="limit-row">
      <div className="limit-label">
        <span>{window.label}</span>
        <span className="limit-value">{passed ? 'リセット済み' : `残り ${left}%`}</span>
      </div>
      {!passed && (
        <div className="limit-bar" role="meter" aria-valuemin={0} aria-valuemax={100} aria-valuenow={left} aria-label={`${window.label}の残り`}>
          <span className={left <= 20 ? 'low' : ''} style={{ width: `${left}%` }} />
        </div>
      )}
      {window.resetAt !== null && !passed && <span className="limit-reset">{resetLabel(window.resetAt)}にリセット</span>}
    </div>
  )
}

/** The subscription's limit windows as bars, for the ChatGPT account card. */
export function ChatGptLimits() {
  const usage = useStore((state) => state.server?.chatgptUsage ?? null)
  const [loading, setLoading] = useState(false)
  const refresh = async (maxAgeMs: number) => {
    setLoading(true)
    await act('chatgpt.usage', { maxAgeMs })
    setLoading(false)
  }
  useEffect(() => {
    void refresh(60_000)
  }, [])

  return (
    <div className="limits">
      <div className="limits-head">
        <span>Codex の利用上限（SIWC の利用可否を保証しません）</span>
        <button type="button" className="icon-button small" title="最新の状態に更新" aria-label="利用上限を更新" onClick={() => void refresh(0)} disabled={loading}>
          <RefreshCw size={13} className={loading ? 'spin' : ''} />
        </button>
      </div>
      {!usage && <p className="fine-print">確認しています…</p>}
      {usage?.status === 'signed-out' && <p className="fine-print">Codex（GP・画像生成）にサインインしてください。</p>}
      <a href="https://chatgpt.com/settings/usage" target="_blank" rel="noreferrer">ChatGPT Settings → Usage</a>
      {usage?.status === 'expired' && <p className="fine-print">ログインの有効期限が切れています。次にタスクを実行すると更新されます。</p>}
      {usage?.status === 'error' && <p className="fine-print">取得できませんでした（{usage.message}）。</p>}
      {usage?.status === 'ok' && (
        <>
          {usage.limitReached && <p className="form-warning">Codex の上限に達しています。</p>}
          {usage.windows.length === 0 && <p className="fine-print">残量の情報がありません。</p>}
          {usage.windows.map((window) => <LimitRow key={window.seconds} window={window} />)}
        </>
      )}
    </div>
  )
}

/** A compact "remaining" chip for the composer while a GPT model is selected. */
export function ChatGptLimitChip() {
  const usage = useStore((state) => state.server?.chatgptUsage ?? null)
  if (usage?.status !== 'ok') return null
  const reached = usage.limitReached
  const tightest = usage.windows.length ? usage.windows.reduce((low, window) => (remaining(window) < remaining(low) ? window : low)) : null
  if (!tightest && !reached) return null
  // The limit may be reached without an exhausted or known window.
  const left = tightest ? remaining(tightest) : null
  return (
    <button
      type="button"
      className={`limit-chip ${reached || (left !== null && left <= 20) ? 'low' : ''}`}
      title={[...usage.windows.map(windowLine), 'クリックで詳細'].join('\n')}
      onClick={() => setState({ settingsOpen: 'accounts' })}
    >
      <Gauge size={13} />
      <span>Codex{reached ? ' 上限到達' : ''}{tightest && `${reached ? ' ·' : ''} ${tightest.label} 残り ${left}%`}</span>
    </button>
  )
}
