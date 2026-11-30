import { useState } from 'react'
import type { AppState, ToolMode } from '../types'

/** Why PTC cannot be switched on here (no Node.js, no engine), or nothing when it can. */
export function ptcUnavailable(server: AppState | null | undefined): string | undefined {
  const ptc = server?.app.ptc
  return ptc && !ptc.available ? (ptc.reason ?? 'Node.js が見つかりません') : undefined
}

/**
 * Switches a task between the built-in tools and PTC (the js tool). From the old app; here it is
 * also disabled with the reason when PTC cannot run (no Node.js), rather than hidden or quietly
 * falling back to the built-in tools (docs/ptc.md).
 */
export function PtcToggle({ mode = 'native', disabled = false, unavailable, onChange }: {
  mode?: ToolMode; disabled?: boolean; unavailable?: string; onChange: (mode: ToolMode) => unknown
}) {
  const [changing, setChanging] = useState(false)
  // Switching off stays possible, so a task saved as PTC can go back to the built-in tools.
  const blocked = Boolean(unavailable) && mode !== 'ptc'
  const title = blocked
    ? `PTC は使えません: ${unavailable}`
    : `PTC: ${mode === 'ptc' ? 'オン（JavaScript でまとめて作業）' : 'オフ'}（次の送信から適用）`
  return <button type="button" className={`chip ptc-chip ${mode === 'ptc' ? 'on' : ''}`} aria-label="PTC" aria-pressed={mode === 'ptc'}
    title={title} disabled={disabled || changing || blocked} onClick={async () => {
      setChanging(true)
      try { await onChange(mode === 'ptc' ? 'native' : 'ptc') } finally { setChanging(false) }
    }}>PTC {mode === 'ptc' ? 'ON' : 'OFF'}</button>
}
