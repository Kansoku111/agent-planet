import type { ReactNode } from 'react'
import type { BackgroundWork } from '../types'
import { Dropdown } from './Popover'
import { Elapsed } from './TurnView'

/** A task's state chip; while background work goes on, it opens a list of what runs and for how long. */
export function WorkChip({ className, work, children }: { className: string; work: BackgroundWork[]; children: ReactNode }) {
  if (!work.length) return <span className={className}>{children}</span>
  return (
    <Dropdown
      placement="bottom"
      width={320}
      className="background-work"
      trigger={({ toggle, open }) => (
        <button type="button" className={`${className} ${open ? 'active' : ''}`} aria-expanded={open} onClick={toggle}>{children}</button>
      )}
    >
      {() => (
        <ul className="background-work-list">
          {[...work].sort((a, b) => a.since - b.since).map((entry, index) => (
            <li key={index}>
              <span className="background-work-label" title={entry.label}>{entry.label}</span>
              <span className="background-work-time"><Elapsed since={entry.since} /></span>
            </li>
          ))}
        </ul>
      )}
    </Dropdown>
  )
}
