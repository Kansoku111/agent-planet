import { formatTokens } from '../util'

type ContextUsage = { used?: number | null; size?: number | null }

/** How full the conversation's context is, from its last response. */
export function UsageRing({ usage }: { usage?: ContextUsage | null }) {
  const used = usage?.used
  const size = usage?.size
  // GP and AGY pass on what their CLI reports, which can lack either number.
  if (typeof used !== 'number' || typeof size !== 'number' || size <= 0) return null
  const ratio = Math.min(1, used / size)
  const radius = 7
  const circumference = 2 * Math.PI * radius
  return (
    <span className="usage" title={`コンテキスト ${used.toLocaleString()} / ${size.toLocaleString()} トークン`}>
      <svg width="18" height="18" viewBox="0 0 18 18" aria-hidden="true">
        <circle cx="9" cy="9" r={radius} className="usage-track" />
        <circle
          cx="9"
          cy="9"
          r={radius}
          className={`usage-fill ${ratio > 0.85 ? 'high' : ''}`}
          strokeDasharray={circumference}
          strokeDashoffset={circumference * (1 - ratio)}
        />
      </svg>
      <span className="usage-text">{formatTokens(used)}</span>
    </span>
  )
}
