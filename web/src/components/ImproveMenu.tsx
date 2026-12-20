import { RotateCcw } from 'lucide-react'
import { IMPROVE_KINDS, type ImproveKind } from '../improve'
import { useStore } from '../store'
import { MenuItem } from './Popover'

/** The kinds of task an improvement can open in, as the project row starts them; AG only where agy is installed. */
export function ImproveKindItems({ kinds, restorable, onPick, onRestore }: {
  /** Only these; all by default. */
  kinds?: ImproveKind[]
  restorable?: boolean
  onPick: (kind: ImproveKind) => void
  onRestore?: () => void
}) {
  const agy = useStore((state) => state.server?.agyStatus === 'ready' || state.server?.agyStatus === 'failed')
  return (
    <>
      {IMPROVE_KINDS.filter(({ id }) => (id !== 'ag' || agy) && (!kinds || kinds.includes(id))).map(({ id, label }) => (
        <MenuItem key={id} label={label} onSelect={() => onPick(id)} />
      ))}
      {restorable && onRestore && <MenuItem icon={<RotateCcw size={14} />} label="元に戻す" danger onSelect={onRestore} />}
    </>
  )
}
