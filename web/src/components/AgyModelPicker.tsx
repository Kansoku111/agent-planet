import { useMemo } from 'react'
import { useStore } from '../store'
import { agyFamilies, agyJoin, agySplit, visibleAgyFamilies } from '../model-selection'
import { CodexModelPicker } from './CodexModelPicker'

/** Model and reasoning level, as the GP and CL pickers show them; null is AGY's own choice. */
export function AgyModelPicker({ value, disabled, onChange }: { value: string | null; disabled: boolean; onChange: (model: string | null) => void }) {
  const list = useStore((state) => state.server?.agyModels)
  const settings = useStore((state) => state.server?.settings)
  const families = useMemo(() => settings ? visibleAgyFamilies({ agyModels: list ?? [], settings }) : [], [list, settings])
  const models = useMemo(() => [{ id: '', name: 'AGY の既定', efforts: [] }, ...families.map((family) => ({ id: family.id, name: family.name, efforts: family.levels.map((level) => level.effort), defaultEffort: 'medium' }))], [families])
  const all = useMemo(() => agyFamilies(list ?? []), [list])
  const chosen = agySplit(all, value)
  return <CodexModelPicker currentModelName={chosen?.family.name} task={{ model: chosen?.family.id ?? (value ? value : ''), effort: chosen?.effort ?? null }} models={models} disabled={disabled}
    onChange={async (choice) => {
      const family = families.find((entry) => entry.id === choice.model)
      onChange(family ? agyJoin(family, choice.effort) : null)
      return true
    }} />
}
