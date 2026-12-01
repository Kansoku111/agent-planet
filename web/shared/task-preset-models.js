// Existing review settings remain usable only for their original harness.
export function reviewModelChoice(settings, harness) {
  const presets = settings?.taskPresets ?? {}
  const key = harness === 'claude' ? 'reviewClaude' : harness === 'agy' ? 'reviewAgy' : 'reviewDsh'
  if (presets[key] !== undefined) return presets[key]
  const legacy = presets.review
  const harnessOf = (model) => model.startsWith('claude:') ? 'claude' : model.startsWith('agy:') ? 'agy' : 'dsh'
  if (legacy?.model && harnessOf(legacy.model) === harness) return legacy
  return { model: null, effort: null }
}
