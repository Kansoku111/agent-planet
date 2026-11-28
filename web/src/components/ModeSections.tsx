import { useState, type ReactNode } from 'react'
import { ChevronRight } from 'lucide-react'

/** 設定 → エージェントチーム: one card per launch mode (TM), closed until opened. */
export function ModeSection({ mark, name, children }: { mark: string; name: string; children: ReactNode }) {
  const [open, setOpen] = useState(false)
  return (
    <section className="account-card mode-section">
      <button type="button" className={`mode-section-head ${open ? 'open' : ''}`} aria-expanded={open} onClick={() => setOpen(!open)}>
        <ChevronRight size={14} />
        <span className="cl-mark tm-mark">{mark}</span>
        <h3>{name}</h3>
      </button>
      {open && <div className="mode-section-body">{children}</div>}
    </section>
  )
}
