import type { CodexModel } from './types'

export interface CodexChoice { model: string; effort: string | null }

/** Apply a preset only when picking the model, never over an explicit level. */
export function codexChoice(models: CodexModel[], modelId: string | null, effort: string | null, selectingModel = false): CodexChoice | null {
  const model = models.find((entry) => entry.id === modelId)
  if (!model) return null
  if (selectingModel && model.presetEffort && model.efforts.includes(model.presetEffort)) effort = model.presetEffort
  const selected = effort && model.efforts.includes(effort) ? effort
    : model.defaultEffort && model.efforts.includes(model.defaultEffort) ? model.defaultEffort
      : model.efforts[0] ?? null
  return { model: model.id, effort: selected }
}
