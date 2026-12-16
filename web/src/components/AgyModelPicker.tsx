import { useMemo } from 'react'
import { useStore } from '../store'
import { UNUSABLE_CUSTOM_NAME, agyFamilies, agyJoin, agySplit, customModelOf, harnessCustoms, visibleAgyFamilies } from '../model-selection'
import { CodexModelPicker } from './CodexModelPicker'

/** Model and reasoning level, as the GP and CL pickers show them; null is AGY's own choice. */
export function AgyModelPicker({ value, disabled, onChange, custom, onCustom }: {
  value: string | null; disabled: boolean; onChange: (model: string | null) => void
  /** The custom model the task runs as; `onCustom` offers those AGY leads. */
  custom?: string | null
  onCustom?: (value: string) => void
}) {
  const server = useStore((state) => state.server)
  const list = useStore((state) => state.server?.agyModels)
  const settings = useStore((state) => state.server?.settings)
  const families = useMemo(() => settings ? visibleAgyFamilies({ agyModels: list ?? [], settings }) : [], [list, settings])
  const models = useMemo(() => [{ id: '', name: 'AGY の既定', efforts: [] }, ...families.map((family) => ({ id: family.id, name: family.name, efforts: family.levels.map((level) => level.effort), defaultEffort: 'medium' }))], [families])
  const all = useMemo(() => agyFamilies(list ?? []), [list])
  const chosen = agySplit(all, value)
  // A custom model's level is part of its orchestrator's ID, so it offers that one.
  const customs = server && onCustom ? harnessCustoms(server, 'agy').filter((entry) => entry.ready || entry.value === custom).map((entry) => {
    const level = agySplit(all, entry.orchestrator)?.effort
    return { id: entry.value, name: entry.name, efforts: level ? [level] : [] }
  }) : []
  // One that is gone stays selected, so that any model can be picked to leave it.
  const task = custom ? { model: custom, effort: customs.find((entry) => entry.id === custom)?.efforts[0] ?? null }
    : { model: chosen?.family.id ?? (value ? value : ''), effort: chosen?.effort ?? null }
  return <CodexModelPicker currentModelName={custom ? customModelOf(settings, custom)?.name ?? UNUSABLE_CUSTOM_NAME : chosen?.family.name} task={task} models={[...customs, ...models]} disabled={disabled}
    onChange={async (choice) => {
      if (choice.model.startsWith('custom:')) {
        onCustom?.(choice.model)
        return true
      }
      const family = families.find((entry) => entry.id === choice.model)
      onChange(family ? agyJoin(family, choice.effort) : null)
      return true
    }} />
}
